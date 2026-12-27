//! Agentic retrieval owns the exact review manifest for the lifetime of the run.
//! Query vectors and excerpts are scoped to one review, never stored in Qdrant.
use super::*;
use crate::config::RetrievalConfig;
use crate::retrieval::{qdrant::Qdrant, Embedder, Retrieved, Schema};
use std::cmp::Reverse;
use std::collections::BTreeMap;

// Proximity is a ranking hint, never permission to read or cite a path.
#[derive(Default)]
pub(crate) struct SourceOrder<'a> {
    code: bool,
    directories: HashSet<&'a str>,
}

impl<'a> SourceOrder<'a> {
    pub(crate) fn new(paths: impl Iterator<Item = &'a str>) -> Self {
        let mut order = Self::default();
        for path in paths.filter(|path| implementation(path)) {
            order.code = true;
            order
                .directories
                .extend(path.match_indices('/').map(|(i, _)| &path[..i]));
        }
        order
    }

    pub(crate) fn rank(&self, path: &str) -> (bool, Reverse<usize>) {
        if !self.code {
            return (false, Reverse(0));
        }
        let shared = path
            .match_indices('/')
            .take_while(|(i, _)| self.directories.contains(&path[..*i]))
            .count();
        (
            !implementation(path) || super::super::review::is_test(path),
            Reverse(shared),
        )
    }
}

pub(crate) struct Index {
    manifest: Option<Manifest>,
    namespace: Namespace,
    schema: Schema,
    route: String,
    fragments: BTreeMap<String, Part>,
    db: Qdrant,
    provider: Bedrock,
    candidates: usize,
    prefer_implementation: bool,
}

#[derive(Clone)]
pub(crate) struct Hit {
    pub source: Retrieved,
    pub diff: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare(
    job: &ReviewJob,
    files: &[ChangedFile],
    cfg: &RetrievalConfig,
    limit: usize,
    schema: Schema,
    manifest: Option<Manifest>,
    db: Qdrant,
    provider: Bedrock,
) -> Result<Context> {
    let namespace = Namespace::for_revision(&job.target_revision());
    let mut context = Context::new(cfg);
    let mut parts = collect(files, "semantic", &mut context, job, limit, manifest.as_ref())?;
    let prefer_implementation = parts.iter().any(|part| implementation(&part.file.path));
    if !prefer_implementation {
        // The pipeline removes contextual documents from the primary diff.
        // A documentation-only review needs both that diff and the index.
        context.documents.clear();
        if !parts.iter().any(|part| {
            let path = &part.file.path;
            documentation(path)
                || path.to_ascii_lowercase().ends_with(".mdx")
                || path.rsplit('/').next().is_some_and(|s| s.eq_ignore_ascii_case("README"))
        }) {
            return Ok(context);
        }
    }
    let route = format!("/collections/{}_review", schema.collection());
    db.ensure_at(&schema, &route).await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| err(Code::Internal, "invalid system time"))?
        .as_secs();
    completed(
        db.post(
            &format!("{route}/points/delete?wait=true"),
            &json!({"filter":{"must":[{"key":"expires","range":{"lt":now}}]}}),
        )
        .await?,
    )?;
    let mut totals = cache::Totals::default();
    for batch in parts.chunks_mut(16) {
        let page = cache::page(
            &db,
            &namespace,
            &schema,
            &cfg.embed_model,
            &provider,
            &route,
            batch,
            now,
            false,
        )
        .await?;
        totals.add(&page);
        for (part, id) in batch.iter_mut().zip(page.ids) {
            part.id = id;
            part.input = String::new();
        }
    }
    totals.record()?;
    // Never use a previous review's file list. Rebuilding this map also handles
    // rebases, changed exclusions, deletions and a different review scope.
    let fragments = parts.into_iter().map(|p| (p.id.clone(), p)).collect();
    context.index = Some(Index {
        manifest,
        namespace,
        schema,
        route,
        fragments,
        db,
        provider,
        candidates: cfg.candidates.min(8),
        prefer_implementation,
    });
    Ok(context)
}

fn invalid() -> crate::error::EngineError {
    err(Code::Retrieval, "invalid semantic index response")
}

async fn search_diff(
    db: &Qdrant,
    route: &str,
    fragments: &BTreeMap<String, Part>,
    v: &[f32],
    limit: usize,
) -> Result<Vec<Hit>> {
    let ids: Vec<_> = fragments.keys().collect();
    let mut hits = Vec::new();
    for page in ids.chunks(8192) {
        let response=db.post(&format!("{route}/points/query"),&json!({"query":v,"limit":limit,
            "filter":{"must":[{"has_id":page},{"key":"kind","match":{"value":"review_document_v1"}}]},
            "with_payload":false,"with_vector":false})).await?;
        let rows = response["points"].as_array().ok_or_else(invalid)?;
        if rows.len() > limit {
            return Err(invalid());
        }
        for row in rows {
            let id = row["id"].as_str().ok_or_else(invalid)?;
            let part = fragments.get(id).ok_or_else(invalid)?;
            let e = &part.file.edits[0];
            if e.target_start == 0 || e.target_lines == 0 {
                continue;
            }
            let hit = Hit {
                source: Retrieved {
                    path: part.file.path.clone(),
                    start_line: e.target_start,
                    end_line: e
                        .target_start
                        .checked_add(e.target_lines - 1)
                        .ok_or_else(invalid)?,
                    content: part.file.hunk_text.clone(),
                },
                diff: true,
            };
            hits.push((row["score"].as_f64().ok_or_else(invalid)?, hit));
        }
    }
    hits.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(hits.into_iter().take(limit).map(|(_, h)| h).collect())
}

fn prioritize_sources(
    hits: &[Hit],
    ranked: &mut [(usize, f64)],
    order: &SourceOrder<'_>,
    evidence: bool,
) {
    if evidence {
        ranked.sort_by_key(|&(i, _)| order.rank(&hits[i].source.path));
    } else {
        // Reserve one slot for repository code. Keep the provider's
        // relative ranking for the rest, including the diff.
        let best = ranked
            .iter()
            .enumerate()
            .filter(|&(_, &(i, score))| score >= 0.05 && !hits[i].diff)
            .min_by_key(|&(_, &(i, _))| order.rank(&hits[i].source.path));
        if let Some((pos, &(i, _))) = best {
            if !order.rank(&hits[i].source.path).0 {
                ranked[..=pos].rotate_right(1);
            }
        }
    }
}

impl Index {
    pub fn has_repository(&self) -> bool {
        self.manifest.is_some()
    }

    // A reused chunk need not have a local blob. Ask for point IDs only:
    // the manifest supplies paths, and the caller must read the pinned tree
    // and match the literal again before issuing any source IDs.
    pub(crate) async fn literal_paths(
        &self,
        job: &ReviewJob,
        query: &str,
        limit: usize,
        order: &SourceOrder<'_>,
        include: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>> {
        let Some(files) = self
            .manifest
            .as_ref()
            .filter(|m| m.revision.as_ref() == Some(&job.target_revision()))
            .and_then(|m| m.files.as_ref())
        else {
            return Ok(Vec::new());
        };
        let mut candidates: Vec<_> = files
            .iter()
            .filter(|(path, file)| !file.points.is_empty() && include(path))
            .map(|(path, file)| (order.rank(path), path, file))
            .collect();
        candidates.sort_by_key(|(rank, _, _)| *rank);
        // A full page of metadata can hide all implementation matches.
        let mut points = candidates
            .into_iter()
            .flat_map(|(rank, path, file)| {
                file.points
                    .values()
                    .map(move |id| (rank.0, id.as_str(), path))
            })
            .peekable();
        let mut paths = std::collections::BTreeSet::new();
        let route = format!("/collections/{}/points/scroll", self.schema.collection());
        // Bound both the filter size and total work for common terms in
        // large repositories. A partial lookup never proves absence.
        for _ in 0..4 {
            let Some(&(secondary, _, _)) = points.peek() else {
                break;
            };
            let mut batch = HashMap::new();
            for _ in 0..8192 {
                let Some((_, id, path)) = points.next_if(|item| item.0 == secondary) else {
                    break;
                };
                batch.insert(id, path);
            }
            let body = json!({
                "limit": 24, "with_payload": false, "with_vector": false,
                "filter": {"must": [
                    {"has_id": batch.keys().collect::<Vec<_>>()},
                    {"key":"kind","match":{"value":"chunk"}},
                    {"key":"namespace.tenant","match":{"value":self.namespace.tenant}},
                    {"key":"namespace.repository","match":{"value":self.namespace.repository}},
                    {"key":"embedding_schema.model","match":{"value":self.schema.model}},
                    {"key":"embedding_schema.version","match":{"value":self.schema.version}},
                    {"key":"embedding_schema.dimensions","match":{"value":self.schema.dimensions}},
                    {"key":"content","match":{"text":query}}
                ]}
            });
            let result = self.db.post(&route, &body).await?;
            let rows = result["points"]
                .as_array()
                .filter(|v| v.len() <= 24)
                .ok_or_else(invalid)?;
            for row in rows {
                let id = row["id"].as_str().ok_or_else(invalid)?;
                paths.insert(*batch.get(id).ok_or_else(invalid)?);
            }
            if paths.len() >= limit {
                break;
            }
        }
        let mut paths: Vec<_> = paths.into_iter().collect();
        paths.sort_by_key(|path| order.rank(path));
        Ok(paths.into_iter().take(limit).cloned().collect())
    }

    pub async fn search(
        &self,
        query: &str,
        dir: &std::path::Path,
        token: &str,
        job: &ReviewJob,
        policy: Option<&crate::ignore::IgnorePolicy>,
    ) -> Result<Vec<Hit>> {
        self.search_inner(query, dir, token, job, policy, None)
            .await
    }

    // Verification needs the missing side of a contract. Raw diff hunks
    // cannot serve as numbered source lines, and the caller already has them.
    pub(crate) async fn evidence(
        &self,
        query: &str,
        head: &crate::review_batches::priority::PinnedHead<'_>,
        job: &ReviewJob,
        seen: &[Retrieved],
    ) -> Result<Vec<Retrieved>> {
        let hits = self
            .search_inner(query, head.dir, head.token, job, head.policy, Some(seen))
            .await?;
        Ok(hits.into_iter().map(|h| h.source).collect())
    }

    async fn search_inner(
        &self,
        query: &str,
        dir: &std::path::Path,
        token: &str,
        job: &ReviewJob,
        policy: Option<&crate::ignore::IgnorePolicy>,
        seen: Option<&[Retrieved]>,
    ) -> Result<Vec<Hit>> {
        if self.candidates == 0 {
            return Ok(vec![]);
        }
        let vector = self.provider.embed_query(query)?;
        let mut hits = if seen.is_some() {
            Vec::new()
        } else {
            search_diff(
                &self.db,
                &self.route,
                &self.fragments,
                &vector,
                self.candidates,
            )
            .await?
        };
        let diff_count = hits.len();
        if let Some(main) = &self.manifest {
            for (c, _) in self.db.query_inner(
                &self.namespace,
                &self.schema,
                main,
                &vector,
                self.candidates,
                true,
            )? {
                if c.computed_key() != c.key {
                    return Err(invalid());
                }
                if !indexer::candidate(&c.path)
                    || seen.is_some_and(|sources| {
                        sources.iter().any(|s| {
                            s.path == c.path
                                && s.start_line <= c.start_line
                                && s.end_line >= c.end_line
                        })
                    })
                    || policy.is_some_and(|p| p.excluded(&c.path))
                    || c.content.len() > 8192
                    || indexer::contains_secret(&c.content)
                {
                    continue;
                }
                if crate::git::read_range(
                    dir,
                    &job.head_sha,
                    &c.path,
                    c.start_line,
                    c.end_line,
                    token,
                )
                .await?
                .as_ref()
                    != Some(&c.content)
                {
                    continue;
                }
                hits.push(Hit {
                    source: Retrieved {
                        path: c.path,
                        start_line: c.start_line,
                        end_line: c.end_line,
                        content: c.content,
                    },
                    diff: false,
                });
            }
        }
        let mut selected = Vec::new();
        if !hits.is_empty() {
            let texts = hits
                .iter()
                .map(|h| {
                    super::super::bounded(
                        &format!("File: {}\n{}", h.source.path, h.source.content),
                        6000,
                    )
                })
                .collect::<Vec<_>>();
            let ranked = self
                .provider
                .rerank_scored_async(query, &texts, texts.len())
                .await?;
            super::super::review::validate_ranking(&ranked, texts.len())?;
            let mut ranked = ranked;
            if self.prefer_implementation {
                let order = SourceOrder::new(self.fragments.values().map(|p| p.file.path.as_str()));
                prioritize_sources(&hits, &mut ranked, &order, seen.is_some());
            }
            let mut seen = HashSet::new();
            for (i, score) in ranked {
                let h = &hits[i];
                if score < 0.05
                    || !seen.insert((&h.source.path, h.source.start_line, h.source.end_line))
                {
                    continue;
                }
                selected.push(h.clone());
                if selected.len() == 5 {
                    break;
                }
            }
        }
        crate::telemetry::record(
            json!({"kind":"review.semantic_search","pr_candidates":diff_count,
            "head_candidates":hits.len()-diff_count,"selected":selected.len(),"selected_diff":selected.iter().filter(|h|h.diff).count()}),
        )?;
        Ok(selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_search_reserves_a_slot_for_nearby_source_without_changing_scores() {
        let hits: Vec<_> = [
            "pkg/reader/metadata.json",
            "docs/manual.md",
            "pkg/reader/consume.rs",
            "pkg/reader/tests/sample.rs",
            "pkg/other/producer.rs",
            "pkg/reader/producer.rs",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, path)| Hit {
            diff: i == 2,
            source: Retrieved {
                path: path.into(),
                start_line: 1,
                end_line: 1,
                content: "sample".into(),
            },
        })
        .collect();
        let order = SourceOrder::new(["pkg/reader/consume.rs"].into_iter());
        let original = [(0, 0.9), (1, 0.8), (2, 0.7), (3, 0.6), (4, 0.5), (5, 0.4)];
        let mut ranked = original;
        prioritize_sources(&hits, &mut ranked, &order, false);
        assert_eq!(ranked[0], (5, 0.4));
        assert_eq!(ranked[1..], original[..5]);
        ranked[0].1 = 0.01;
        prioritize_sources(&hits, &mut ranked, &order, false);
        assert_eq!(ranked[0], (4, 0.5));
        let mut ranked = original;
        prioritize_sources(
            &hits,
            &mut ranked,
            &SourceOrder::new(["guide.md"].into_iter()),
            true,
        );
        assert_eq!(ranked, original);
    }

    struct Fake;
    impl Index {
        pub(crate) async fn literal_fixture(
            dir: &std::path::Path,
            job: &ReviewJob,
            stub: Option<std::net::SocketAddr>,
        ) -> Self {
            let schema = Schema::cohere(3);
            let revision = job.target_revision();
            let (db, snapshot) = if let Some(address) = stub {
                let mut files = BTreeMap::new();
                for (path, blob) in indexer::list_blobs(dir, &job.head_sha, "").await.unwrap() {
                    let mut file = crate::retrieval::qdrant::IndexedFile {
                        blob,
                        text: true,
                        ..Default::default()
                    };
                    file.points.insert("key".into(), path.clone());
                    files.insert(path, file);
                }
                (
                    Qdrant::test_server(format!("http://{address}")),
                    Manifest {
                        files: Some(files),
                        revision: Some(revision.clone()),
                        ..Default::default()
                    },
                )
            } else {
                let db = Qdrant::disposable();
                let snapshot = indexer::review_snapshot(
                    dir,
                    &revision,
                    &schema,
                    &Fake,
                    &db,
                    "",
                    None,
                    &mut crate::index_progress::IndexProgress::default(),
                    0,
                    None,
                    "",
                )
                .await
                .unwrap();
                (db, snapshot)
            };
            Self {
                manifest: Some(snapshot),
                namespace: Namespace::for_revision(&revision),
                schema,
                route: String::new(),
                fragments: BTreeMap::new(),
                db,
                provider: Bedrock::new("us-east-1", "mock", "us-east-1", "mock", 3, false)
                    .await
                    .unwrap(),
                candidates: 0,
                prefer_implementation: true,
            }
        }
    }
    impl DocumentVectors for Fake {
        async fn documents(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(vec![vec![1.0, 0., 0.]; inputs.len()])
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a disposable Qdrant server"]
    async fn semantic_membership_excludes_removed_paths_and_reuses_cached_documents() {
        let db = Qdrant::disposable();
        let schema = Schema::cohere(3);
        let route = format!("/collections/{}_review", schema.collection());
        db.ensure_at(&schema, &route).await.unwrap();
        let mut job: ReviewJob =
            serde_json::from_str(include_str!("../../../examples/job.example.json")).unwrap();
        job.repository_id = rand::random::<u64>().to_string();
        let ns = Namespace::for_revision(&job.target_revision());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let files = ["src/current.rs", "src/removed.rs"].map(|path| ChangedFile {
            path: path.into(),
            base_path: String::new(),
            kind: "added".into(),
            unknown: false,
            edits: vec![LineEdit {
                base_start: 0,
                base_lines: 0,
                target_start: 1,
                target_lines: 1,
            }],
            excerpt: "test".into(),
            hunk_text: "@@ -0,0 +1 @@\n+fn verify() {}\n".into(),
        });
        let parts = collect(&files, "a", &mut Context::default(), &job, 0, None).unwrap();
        let first = cache::page(&db, &ns, &schema, "mock", &Fake, &route, &parts, now, false)
            .await
            .unwrap();
        let next = collect(&files[..1], "b", &mut Context::default(), &job, 0, None).unwrap();
        let second = cache::page(&db, &ns, &schema, "mock", &Fake, &route, &next, now, true)
            .await
            .unwrap();
        assert_eq!(second.ids[0], first.ids[0]);
        assert_eq!(second.vectors, vec![vec![1., 0., 0.]]);
        let fragments = second.ids.into_iter().zip(next).collect();
        let matches = search_diff(&db, &route, &fragments, &[1., 0., 0.], 5)
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].source.path, "src/current.rs");
        assert_eq!(matches[0].source.content, parts[0].file.hunk_text);
    }
}
