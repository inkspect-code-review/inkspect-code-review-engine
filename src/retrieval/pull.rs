//! Review-local vector search. Qdrant stores vectors and opaque identifiers.
//! Excerpts always come from the pinned local diff or verified repository head.
mod cache;
pub(crate) mod semantic;
use super::{
    chat,
    cohere::Bedrock,
    hash::{point_id, GoJson},
    indexer,
    qdrant::Manifest,
    Namespace, Pipeline,
};
use crate::{
    config::ReviewJob,
    error::{err, Code, Result},
    git::{ChangedFile, LineEdit},
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const FRAGMENT_BYTES: usize = 4800;
const RERANK_DOCUMENT_LIMIT: usize = 50;

fn documentation(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.ends_with(".md")
        || path.ends_with(".rst")
        || path.ends_with(".txt") && path.starts_with("docs/")
        || path.ends_with(".json") && path.starts_with("docs/validation/")
}

struct Match {
    path: String,
    edit: LineEdit,
    evidence: Vec<String>,
}

// Only use on admitted diff fragments or verified index hits. Unknown
// formats reach these sets only after content-based classification.
fn implementation(path: &str) -> bool {
    chat::implementation(path) || (!indexer::eligible(path) && indexer::candidate(path))
}

fn verified_implementation(value: &Value) -> bool {
    value["source"] == "repository_head" && value["path"].as_str().is_some_and(implementation)
}

impl Match {
    fn prioritize_implementation(&mut self, sources: &HashMap<String, Value>) {
        if let Some(i) = self.evidence.iter().position(|key| verified_implementation(&sources[key])) {
            self.evidence[..=i].rotate_right(1);
        }
    }
}

#[derive(Default)]
pub struct Context {
    pub(crate) index: Option<semantic::Index>,
    pub documents: HashSet<String>,
    evidence: HashMap<String, Value>,
    matches: Vec<Match>,
    bytes: usize,
    limit: usize,
}

impl Context {
    fn new(config: &crate::config::RetrievalConfig) -> Self {
        Self { bytes: config.content_bytes, limit: config.max_files, ..Default::default() }
    }

    pub fn supported_paths(&self, seen: &HashMap<String, HashSet<String>>) -> HashSet<&str> {
        self.matches.iter()
            .filter(|m| self.limit > 0 && m.evidence.iter().any(|key| {
                let source = &self.evidence[key];
                !seen.get(&m.path).is_some_and(|keys| keys.contains(key))
                    && verified_implementation(source) && 2 + serde_json::to_vec(source).unwrap().len() <= self.bytes
            }))
            .map(|m| m.path.as_str())
            .collect()
    }

    /// Reuse only excerpts already compared byte-for-byte with this job's pinned head.
    pub(crate) fn verified_head(&self) -> impl Iterator<Item = super::Retrieved> + '_ {
        self.evidence.values().filter(|v| v["source"] == "repository_head").filter_map(|v| {
            Some(super::Retrieved { path: v["path"].as_str()?.into(), start_line: v["start_line"].as_u64()?.try_into().ok()?,
                end_line: v["end_line"].as_u64()?.try_into().ok()?, content: v["content"].as_str()?.into() })
        })
    }

    pub fn source_ranges(&self) -> Vec<Value> {
        let mut ranges: Vec<_> = self.evidence.iter().collect();
        ranges.sort_by_key(|(id, _)| *id);
        ranges.into_iter().map(|(_,v)| json!({"path":v["path"],"start_line":v["start_line"],"end_line":v["end_line"],"source":v["source"]})).collect()
    }

    fn matching(&self, files: &[ChangedFile]) -> Vec<&Match> {
        let mut ranges = HashMap::<&str, Vec<&LineEdit>>::new();
        for f in files {
            ranges.entry(&f.path).or_default().extend(&f.edits);
        }
        self
            .matches
            .iter()
            .filter(|m| {
                ranges
                    .get(m.path.as_str())
                    .is_some_and(|edits| edits.iter().any(|e| overlaps(e, &m.edit)))
            })
            .collect()
    }

    // Only debit excerpts the provider actually saw. Another file may
    // need the same implementation for a different question.
    pub(crate) fn mark_sent(
        &self, files: &[ChangedFile], count: usize, seen: &mut HashMap<String, HashSet<String>>,
    ) {
        if count == 0 { return; }
        let sent: HashSet<_> = self.select_keys(files).into_iter().take(count).collect();
        for m in self.matching(files) {
            seen.entry(m.path.clone()).or_default().extend(
                m.evidence.iter().filter(|key| sent.contains(key.as_str())).cloned());
        }
    }

    /// Round robin over code fragments so one long implementation cannot fill
    /// the whole batch with its first hit list.
    pub fn select(&self, files: &[ChangedFile]) -> Vec<&Value> {
        self.select_keys(files)
            .into_iter()
            .map(|key| &self.evidence[key])
            .collect()
    }

    /// Optional focus passes already have the primary changes. Prefer one
    /// ranked excerpt per related path before more excerpts from the same
    /// file. Do not send target text that is fully present in the prompt.
    pub(crate) fn focus_keys(&self, files: &[ChangedFile]) -> Vec<&str> {
        let keys = self.select_keys(files);
        let mut paths = HashSet::new();
        let mut first = Vec::new();
        let mut extra = Vec::new();
        for key in keys {
            let v = &self.evidence[key];
            let path = v["path"].as_str().unwrap_or_default();
            if files.iter().filter(|f| f.path == path).any(|f| {
                if let Some(hunk) = v["hunk"].as_str() {
                    return f.hunk_text.contains(hunk);
                }
                let line = |key: &str| v[key].as_u64().and_then(|n| u32::try_from(n).ok());
                if let (Some(start), Some(end), Some(text)) =
                    (line("start_line"), line("end_line"), v["content"].as_str())
                {
                    return crate::git::selected_lines(&f.hunk_text, start, end)
                        .is_some_and(|lines| lines.into_iter().eq(text.lines()));
                }
                false
            }) {
                continue;
            }
            if paths.insert(path) {
                first.push(key);
            } else {
                extra.push(key);
            }
        }
        let mut left = self.bytes.min(24_000).saturating_sub(2);
        first.into_iter().chain(extra).filter(|key| {
            let bytes = serde_json::to_vec(&self.evidence[*key]).unwrap().len() + 1;
            if bytes > left { return false; }
            left -= bytes;
            true
        }).collect()
    }

    pub(crate) fn focus_evidence(&self, files: &[ChangedFile]) -> Vec<&Value> {
        self.focus_keys(files).into_iter().map(|key| &self.evidence[key]).collect()
    }

    /// Pair only requests sharing at least half of the smaller evidence payload.
    /// Preserve every excerpt each focus would receive on its own.
    pub(crate) fn paired_evidence(&self, left: &[&str], right: &[&str]) -> Option<Vec<&Value>> {
        let left_keys: HashSet<_> = left.iter().copied().collect();
        let size = |key: &str| serde_json::to_vec(&self.evidence[key]).unwrap().len() + 1;
        let common: usize = right
            .iter()
            .filter(|k| left_keys.contains(**k))
            .map(|k| size(k))
            .sum();
        let left_bytes: usize = left.iter().map(|k| size(k)).sum();
        let right_bytes: usize = right.iter().map(|k| size(k)).sum();
        if common == 0 || common * 2 < left_bytes.min(right_bytes) {
            return None;
        }
        let union: Vec<_> = left
            .iter()
            .chain(right.iter().filter(|k| !left_keys.contains(**k)))
            .map(|k| &self.evidence[*k])
            .collect();
        (union.len() <= self.limit && 1 + left_bytes + right_bytes - common <= self.bytes)
            .then_some(union)
    }

    pub(crate) fn select_keys(&self, files: &[ChangedFile]) -> Vec<&str> {
        let matching = self.matching(files);
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut bytes = 2;
        for rank in 0..matching.iter().map(|m| m.evidence.len()).max().unwrap_or(0) {
            for m in &matching {
                let Some(key) = m.evidence.get(rank) else {
                    continue;
                };
                if !seen.insert(key) {
                    continue;
                }
                let v = &self.evidence[key];
                let size = serde_json::to_vec(v).unwrap().len() + usize::from(!out.is_empty());
                if bytes + size <= self.bytes && out.len() < self.limit {
                    out.push(key.as_str());
                    bytes += size;
                    if out.len() == self.limit { return out; }
                }
            }
        }
        out
    }
}

fn overlaps(a: &LineEdit, b: &LineEdit) -> bool {
    let range = |x: u32, n: u32, y: u32, m: u32| {
        n > 0 && m > 0 && x < y.saturating_add(m) && y < x.saturating_add(n)
    };
    range(
        a.target_start,
        a.target_lines,
        b.target_start,
        b.target_lines,
    ) || range(a.base_start, a.base_lines, b.base_start, b.base_lines)
}

struct Part {
    id: String,
    file: ChangedFile,
    input: String,
    doc: bool,
}

fn collect(
    files: &[ChangedFile],
    scope: &str,
    context: &mut Context,
    job: &ReviewJob,
    limit: usize,
    manifest: Option<&Manifest>,
) -> Result<Vec<Part>> {
    let current = manifest.filter(|m| m.revision.as_ref() == Some(&job.target_revision()))
        .and_then(|m| m.files.as_ref());
    let mut parts = Vec::new();
    let mut bytes = 0usize;
    for file in files {
        if file.unknown
            || file.edits.is_empty()
            || !indexer::candidate(&file.path)
            || (!indexer::eligible(&file.path) && !current.and_then(|m| m.get(&file.path))
                .map_or_else(|| indexer::accepts(&file.path, &file.hunk_text), |f| f.text))
            || (!file.base_path.is_empty() && !indexer::candidate(&file.base_path))
            || indexer::contains_secret(&file.hunk_text)
        {
            continue;
        }
        let doc = documentation(&file.path)
            && (file.base_path.is_empty() || documentation(&file.base_path));
        let start = parts.len();
        let mut complete = true;
        for fragment in crate::review_batches::hunk_fragments(file, FRAGMENT_BYTES) {
            let input = format!("File: {}\n{}", fragment.path, fragment.hunk_text);
            if input.len() > 6400 || fragment.edits.len() != 1 {
                complete = false;
                continue;
            }
            bytes += input.len();
            if limit > 0 && bytes > limit {
                return Err(err(Code::Retrieval, "PR index exceeds input allowance"));
            }
            let id = point_id(&GoJson::Array(vec![
                GoJson::s(scope),
                GoJson::Int(parts.len() as i64),
            ]));
            parts.push(Part {
                id,
                file: fragment,
                input,
                doc,
            });
        }
        if doc
            && complete
            && parts.len() > start
            && !job.prior_findings.iter().any(|p| p.path == file.path)
            && !job.followup.as_ref().is_some_and(|scope| scope.previous_findings.iter()
                .any(|f| f.current_location.as_ref().is_some_and(|loc| loc.path == file.path)))
            && !job.finding_feedback.iter().any(|item| {
                item.current_location.as_ref().map_or(&item.finding.path, |loc| &loc.path) == &file.path
            })
        {
            context.documents.insert(file.path.clone());
        }
    }
    Ok(parts)
}

fn completed(value: Value) -> Result<()> {
    if value["status"] == "completed" {
        Ok(())
    } else {
        Err(err(Code::Retrieval, "PR index write incomplete"))
    }
}

pub trait DocumentVectors {
    fn index_concurrency(&self) -> usize { 1 }
    fn adaptive_batches(&self) -> bool { false }
    async fn documents(&self, input: &[String]) -> Result<Vec<Vec<f32>>>;
}
impl DocumentVectors for Bedrock {
    fn index_concurrency(&self) -> usize { self.index_concurrency }
    fn adaptive_batches(&self) -> bool { self.adaptive_document_rate }
    async fn documents(&self, input: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_documents_async(input).await
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn retrieve(
    p: &Pipeline<'_>,
    documents: &impl DocumentVectors,
    job: &ReviewJob,
    files: &[ChangedFile],
    manifest: Option<&Manifest>,
    focus: &str,
    reuse_on_throttle: bool,
    limit: usize,
) -> Result<Option<Context>> {
    let rev = job.target_revision();
    let ns = Namespace::for_revision(&rev);
    let scope = super::hash::digest(&GoJson::Array(vec![
        ns.go_json(),
        GoJson::s(&job.run_id),
        GoJson::s(&job.head_sha),
        GoJson::s(rand::random::<u128>().to_string()),
    ]));
    let mut context = Context::new(p.config);
    let parts = collect(files, &scope, &mut context, job, limit, manifest)?;
    if !parts.iter().any(|v| implementation(&v.file.path)) {
        return Ok(None);
    }
    let route = format!("/collections/{}_review", p.schema.collection());
    p.qdrant.ensure_at(&p.schema, &route).await?;
    let delete = format!("{route}/points/delete?wait=true");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| err(Code::Internal, "invalid system time"))?
        .as_secs();
    // Recover orphaned vectors after a killed worker. Unexpired attempts are isolated.
    let expired = json!({"filter":{"must":[{"key":"expires","range":{"lt":now}}]}});
    completed(p.qdrant.post(&delete, &expired).await?)?;
    let result = match_parts(
        p,
        documents,
        &ns,
        &scope,
        &route,
        now,
        &parts,
        manifest,
        focus,
        reuse_on_throttle,
        &mut context,
    )
    .await;
    let cleanup = p
        .qdrant
        .post(
            &delete,
            &json!({"filter":{"must":[{"key":"scope","match":{"value":scope}}]}}),
        )
        .await
        .and_then(completed);
    cleanup?;
    result?;
    Ok(Some(context))
}

// A throttled supplementary query can use the same pinned fragment
// vector as non-reranked hunks. Still rerank and verify all returned sources.
fn query_vector(query: Result<Vec<f32>>, document: Vec<f32>, reuse: bool) -> Result<Vec<f32>> {
    match query {
        Err(e) if reuse && e.code == Code::Retrieval && e.reason == super::cohere::THROTTLED => {
            crate::telemetry::record(json!({"kind":"review.query_vector_reused","reason":"throttled"}))?;
            Ok(document)
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
async fn match_parts(
    p: &Pipeline<'_>,
    documents: &impl DocumentVectors,
    ns: &Namespace,
    scope: &str,
    route: &str,
    now: u64,
    parts: &[Part],
    manifest: Option<&Manifest>,
    focus: &str,
    reuse_on_throttle: bool,
    context: &mut Context,
) -> Result<()> {
    let mut code_vectors = super::scratch::ScratchRecords::new()?;
    let mut totals = cache::Totals::default();
    for batch in parts.chunks(16) {
        let page = cache::page(p.qdrant, ns, &p.schema, &p.config.embed_model, documents, route, batch, now, true).await?;
        totals.add(&page);
        let vectors = page.vectors;
        let mut points = Vec::with_capacity(batch.len());
        for (part, vector) in batch.iter().zip(vectors) {
            if implementation(&part.file.path) {
                code_vectors.write(std::slice::from_ref(&vector))?;
            }
            points.push(json!({"id":part.id,"vector":vector,
                "payload":{"scope":scope,"document":part.doc,"expires":now+86400}}));
        }
        completed(
            p.qdrant
                .put(
                    &format!("{route}/points?wait=true"),
                    &json!({"points":points}),
                )
                .await?,
        )?;
    }
    totals.record()?;
    let by_id: HashMap<_, _> = parts.iter().map(|v| (v.id.as_str(), v)).collect();
    let mut verified = HashMap::new();
    let code_parts = parts.iter().filter(|p| implementation(&p.file.path));
    let code_count = code_parts.clone().count();
    let query_limit = p.config.queries.min(code_count);
    for (n, (part, document_vector)) in code_parts.zip(code_vectors.records()?).enumerate() {
        let document_vector = document_vector?;
        // Spread the configured paid query/rerank calls across the change.
        // Every other hunk still searches both indexes with its existing vector.
        let rerank = (n + 1) * query_limit / code_count > n * query_limit / code_count;
        let query = super::bounded(
            &format!(
                "{focus}\nFind implementation evidence: callers, helper bodies, validators and existing consumers of changed data. Include relevant contracts and documentation.\n{}",
                part.input
            ),
            6000,
        );
        let vector = if rerank {
            query_vector(p.embedder.embed_query(&query), document_vector, reuse_on_throttle)?
        } else {
            document_vector
        };
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        // Reserve recall for documentation even when identical code is nearest.
        for docs_only in [true, false] {
            let mut must = vec![json!({"key":"scope","match":{"value":scope}})];
            if docs_only {
                must.push(json!({"key":"document","match":{"value":true}}));
            }
            let response=p.qdrant.post(&format!("{route}/points/query"),&json!({"query":vector,
                    "limit":p.config.candidates.min(12),"filter":{"must":must,"must_not":[{"has_id":[part.id]}]},
                    "with_payload":false,"with_vector":false})).await?;
            let hits = response["points"]
                .as_array()
                .ok_or_else(|| err(Code::Retrieval, "invalid PR search response"))?;
            if hits.len() > p.config.candidates.min(12) {
                return Err(err(Code::Retrieval, "PR search returned too many candidates"));
            }
            for hit in hits {
                let key = hit["id"].as_str().unwrap_or("");
                let v = by_id
                    .get(key)
                    .ok_or_else(|| err(Code::Retrieval, "unexpected PR index point"))?;
                if v.file.path == part.file.path || !seen.insert(key.to_string()) {
                    continue;
                }
                let edit = &v.file.edits[0];
                let value = json!({"source":"pull_request_diff","path":v.file.path,"start_line":edit.target_start,
                    "end_line":edit.target_start.saturating_add(edit.target_lines.saturating_sub(1)),"hunk":v.file.hunk_text});
                let score = hit["score"]
                    .as_f64()
                    .ok_or_else(|| err(Code::Retrieval, "missing PR search score"))?;
                candidates.push((key.to_string(), v.input.clone(), value, v.doc, score));
            }
        }
        if let Some(main) = manifest {
            // Use the rest of the rerank request for helpers and consumers from the pinned tree.
            let head_limit = p.config.candidates.min(RERANK_DOCUMENT_LIMIT - candidates.len());
            for (c, score) in p.qdrant.query_inner(
                ns,
                &p.schema,
                main,
                &vector,
                head_limit,
                true,
            )? {
                if c.key != c.computed_key() {
                    return Err(err(Code::Retrieval, "repository candidate key mismatch"));
                }
                let edit = &part.file.edits[0];
                let already_in_hunk = c.path == part.file.path && c.start_line >= edit.target_start
                    && c.end_line < edit.target_start.saturating_add(edit.target_lines);
                if already_in_hunk
                    || p.ignore.is_some_and(|i| i.excluded(&c.path))
                    || !indexer::candidate(&c.path)
                    || !seen.insert(c.key.clone())
                {
                    continue;
                }
                let matches_head = match verified.entry(c.key.clone()) {
                    std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                    std::collections::hash_map::Entry::Vacant(e) => *e.insert(
                        p.verifier.read(&c.path, c.start_line, c.end_line)?.as_ref()
                            == Some(&c.content),
                    ),
                };
                if !matches_head {
                    continue;
                }
                candidates.push((
                    c.key.clone(),
                    c.input(),
                    json!({"source":"repository_head","path":c.path,"start_line":c.start_line,
                        "end_line":c.end_line,"content":c.content}),
                    documentation(&c.path),
                    score,
                ));
            }
        }
        if candidates.is_empty() {
            continue;
        }
        let relevant: Vec<_> = if rerank {
            let docs = candidates.iter().map(|c| c.1.clone()).collect::<Vec<_>>();
            let ranked = p.reranker.rerank(&query, &docs)?;
            super::review::validate_ranking(&ranked, docs.len())?;
            ranked
                .into_iter()
                .filter(|(_, score)| *score >= 0.05)
                .collect()
        } else {
            let mut nearest: Vec<_> = candidates
                .iter()
                .enumerate()
                .map(|(i, c)| (i, c.4))
                .filter(|(_, cosine)| *cosine > 0.0)
                .collect();
            nearest.sort_by(|a, b| b.1.total_cmp(&a.1));
            nearest
        };
        let best_doc = relevant.iter().find(|(i, _)| candidates[*i].3);
        let mut evidence = Vec::new();
        for &(idx, _) in best_doc.into_iter().chain(&relevant) {
            let (key, _, value, _, _) = &candidates[idx];
            if evidence.contains(key) {
                continue;
            }
            context
                .evidence
                .entry(key.clone())
                .or_insert_with(|| value.clone());
            evidence.push(key.clone());
        }
        let mut matched = Match {
            path: part.file.path.clone(),
            edit: part.file.edits[0].clone(),
            evidence,
        };
        matched.prioritize_implementation(&context.evidence);
        context.matches.push(matched);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, text: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            base_path: String::new(),
            kind: "added".into(),
            unknown: false,
            excerpt: String::new(),
            hunk_text: format!("@@ -0,0 +1 @@\n+{text}\n"),
            edits: vec![LineEdit {
                base_start: 0,
                base_lines: 0,
                target_start: 1,
                target_lines: 1,
            }],
        }
    }
    #[test]
    fn paired_focus_keeps_unique_evidence_or_leaves_requests_separate() {
        let mut ctx = Context { limit: 3,bytes:1000,..Default::default() };
        for (key, content) in [("shared","a long shared implementation window"),("a","one"),("b","two")] {
            ctx.evidence.insert(key.into(), json!({"content":content}));
        }
        let left = ["shared", "a"];
        let right = ["shared", "b"];
        let union = ctx.paired_evidence(&left, &right).unwrap();
        assert_eq!(union, [&ctx.evidence["shared"], &ctx.evidence["a"], &ctx.evidence["b"]]);
        assert!(ctx.paired_evidence(&["a"], &["b"]).is_none());
        ctx.limit = 2;
        assert!(ctx.paired_evidence(&left, &right).is_none());
        ctx.limit = 3;
        ctx.bytes = 16;
        assert!(ctx.paired_evidence(&left, &right).is_none());
    }

    #[test]
    fn full_and_focused_requests_select_their_own_verified_consumers() {
        let migration = file("migrations/update.sql", "UPDATE inventory SET state = 'active'");
        let editor = file("src/editor.ts", "available(item)");
        let mut context = Context::new(&crate::config::RetrievalConfig {
            content_bytes: 90_000, max_files: 3, ..Default::default()
        });
        for (primary, helper) in [(&migration, "src/pending.ts"), (&editor, "src/capacity.ts")] {
            let doc = "docs/spec.md";
            for path in [doc, helper] {
                context.evidence.insert(path.into(), json!({
                    "path":path, "source":"repository_head", "content":"x".repeat(34_000)
                }));
            }
            let mut matched = Match {
                path: primary.path.clone(), edit: primary.edits[0].clone(),
                evidence: vec![doc.into(), helper.into()],
            };
            matched.prioritize_implementation(&context.evidence);
            context.matches.push(matched);
        }
        let mut seen = HashMap::new();
        context.mark_sent(std::slice::from_ref(&editor), 0, &mut seen);
        assert_eq!(context.supported_paths(&seen).len(), 2);
        context.mark_sent(std::slice::from_ref(&editor), 1, &mut seen);
        assert_eq!(context.supported_paths(&seen), HashSet::from(["migrations/update.sql"]));
        assert_eq!(context.supported_paths(&HashMap::new()), HashSet::from(["migrations/update.sql", "src/editor.ts"]));
        let main = context.select(&[migration, editor.clone()]);
        assert_eq!(main.iter().map(|v| v["path"].as_str().unwrap()).collect::<Vec<_>>(),
            ["src/pending.ts", "src/capacity.ts"]);
        context.limit = 1;
        assert_eq!(context.select(&[editor])[0]["path"], "src/capacity.ts");
    }

    #[test]
    fn only_explicit_throttling_allows_the_pinned_vector() {
        let rejected = || Err(err(Code::Retrieval, super::super::cohere::THROTTLED));
        assert_eq!(query_vector(rejected(), vec![1.0], true).unwrap(), [1.0]);
        assert!(query_vector(rejected(), vec![1.0], false).is_err());
        assert!(query_vector(Err(err(Code::Retrieval, "invalid embedding")), vec![1.0], true).is_err());
        assert_eq!(query_vector(Ok(vec![0.5]), vec![1.0], true).unwrap(), [0.5]);
    }

    #[test]
    fn focus_prefers_distinct_sources_without_changing_primary_retrieval() {
        let primary = file("src/a.rs", "call()");
        let mut ctx = Context::new(&crate::config::RetrievalConfig {
            content_bytes: 200_000, max_files: 20, ..Default::default()
        });
        let mut keys = vec!["same".to_string()];
        ctx.evidence.insert(keys[0].clone(), json!({"source":"pull_request_diff",
            "path":primary.path, "hunk":primary.hunk_text}));
        for i in 0..10 {
            let key = i.to_string();
            let path = if i < 9 { "one" } else { "two" };
            ctx.evidence.insert(key.clone(), json!({"source":"repository_head","path":path,
                "content":"x".repeat(4000)}));
            keys.push(key);
        }
        ctx.matches.push(Match {path:primary.path.clone(),edit:primary.edits[0].clone(),evidence:keys});
        let files = [primary];
        assert_eq!(ctx.select_keys(&files).len(), 11);
        assert_eq!(ctx.focus_keys(&files), ["0","9","1","2","3"]);
        assert!(serde_json::to_vec(&ctx.focus_evidence(&files)).unwrap().len() < 24_000);
    }

    #[test]
    fn small_edits_in_new_languages_use_only_the_pinned_classification() {
        let job: ReviewJob = serde_json::from_str(include_str!("../../examples/job.example.json")).unwrap();
        let changed = [file("x.oddlang", "return 2;")];
        let mut manifest = Manifest {revision: Some(job.target_revision()), ..Default::default()};
        manifest.files = Some([("x.oddlang".into(), crate::retrieval::qdrant::IndexedFile {
            text: true, ..Default::default()
        })].into_iter().collect());
        let parts = |m: &Manifest| collect(&changed, "test", &mut Context::default(), &job, 0, Some(m)).unwrap();
        assert_eq!(parts(&manifest).len(), 1);
        assert!(implementation("x.oddlang") && implementation("main.rt") && implementation("spec.antt"));
        manifest.revision = None;
        assert!(parts(&manifest).is_empty());
    }

    #[test]
    fn indexes_over_thirty_thousand_pr_fragments() {
        let job = serde_json::from_str(include_str!("../../examples/job.example.json")).unwrap();
        let files: Vec<_> = (0..30_001).map(|i| file(&format!("src/f{i}.rs"), "text")).collect();
        let parts = collect(&files, "a", &mut Context::default(), &job, 0, None).unwrap();
        assert_eq!(parts.len(), files.len());
    }

    #[test]
    fn code_under_docs_is_primary_and_unindexed_or_prior_documents_stay_in_scope() {
        let mut job: ReviewJob =
            serde_json::from_str(include_str!("../../examples/job.example.json")).unwrap();
        job.prior_findings.push(crate::config::PriorFinding {
            path: "docs/prior.md".into(),
            title: "prior".into(),
            thread: "1".into(),
            reason: String::new(),
            suggestion: String::new(),
        });
        job.finding_feedback.push(serde_json::from_value(serde_json::json!({
            "original_head":job.base_sha,"thread":"12","path":"docs/old.md","start":1,"end":1,
            "title":"Example","reason":"Incorrect usage","feedback":"The example is supported",
            "current_location":{"path":"docs/renamed.md","start_line":1,"end_line":1}
        })).unwrap());
        job.followup = Some(serde_json::from_value(serde_json::json!({
            "previous_head":job.base_sha,"ranges":[],
            "previous_findings":[{"path":"docs/original.md","title":"Prior","reason":"Incorrect usage",
                "current_location":{"path":"docs/mapped.md","start_line":1,"end_line":1}}]
        })).unwrap());
        let files = [
            file("docs/mapped.md", "review this prior site"),
            file("docs/renamed.md", "updated example"),
            file("docs/run.py", "print(1)"),
            file("docs/normal.md", "read this"),
            file("docs/prior.md", "prior"),
            file("docs/long.md", &"x".repeat(9000)),
            file("config.json", "{}"),
            file("docs/validation/output.json", "{}"),
        ];
        let mut context = Context::default();
        let parts = collect(&files, "a", &mut context, &job, 0, None).unwrap();
        assert_eq!(
            context.documents,
            HashSet::from([
                "docs/normal.md".into(),
                "docs/validation/output.json".into()
            ])
        );
        assert!(parts.iter().any(|p| p.file.path == "docs/run.py" && !p.doc));
        assert!(collect(&files, "b", &mut context, &job, 10, None).is_err());
    }
}
