//! Agentic retrieval owns the exact review manifest for the lifetime of the run.
//! Query vectors and excerpts are scoped to one review, never stored in Qdrant.
use super::*;
use crate::config::RetrievalConfig;
use crate::retrieval::{qdrant::Qdrant, Embedder, Retrieved, Schema};
use std::collections::BTreeMap;

pub(crate) struct Index {
    manifest: Option<Manifest>,
    namespace: Namespace,
    schema: Schema,
    route: String,
    fragments: BTreeMap<String, Part>,
    db: Qdrant,
    provider: Bedrock,
    candidates: usize,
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
    let mut parts = collect(files, "semantic", &mut context, job, limit)?;
    if !parts
        .iter()
        .any(|part| chat::implementation(&part.file.path))
    {
        context.documents.clear();
        return Ok(context);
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

impl Index {
    pub fn has_repository(&self) -> bool {
        self.manifest.is_some()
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
                if !indexer::eligible(&c.path)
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
            if seen.is_some() {
                ranked.sort_by_key(|&(i, _)| !chat::implementation(&hits[i].source.path));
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
    struct Fake;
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
        let parts = collect(&files, "a", &mut Context::default(), &job, 0).unwrap();
        let first = cache::page(&db, &ns, &schema, "mock", &Fake, &route, &parts, now, false)
            .await
            .unwrap();
        let next = collect(&files[..1], "b", &mut Context::default(), &job, 0).unwrap();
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
