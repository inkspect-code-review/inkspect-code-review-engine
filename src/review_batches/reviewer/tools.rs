//! Fixed, read-only operations. No arbitrary commands, paths or revision arguments.
use super::{Ledger, LineSource};
use crate::{
    config::ReviewJob,
    domain::Location,
    git::DiffSummary,
    retrieval::{
        indexer,
        pull::semantic::{Hit, Index},
        Retrieved,
    },
    review_batches::priority::{lookup::Lookup, PinnedHead},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Deserialize, serde::Serialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Tool {
    ListFiles { query: String },
    GetDiff { path: String, start: u32 },
    ReadFile { path: String, start: u32 },
    ReadBase { path: String, start: u32 },
    SearchCode { query: String },
    FindReferences { query: String },
    ReadTests { query: String },
    RelatedCode { query: String },
    SemanticSearch { query: String },
}

impl Tool {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ListFiles { .. } => "list_files",
            Self::ReadFile { .. } => "read_file",
            Self::ReadBase { .. } => "read_base",
            Self::GetDiff { .. } => "get_diff",
            Self::SearchCode { .. } => "search_code",
            Self::FindReferences { .. } => "find_references",
            Self::ReadTests { .. } => "read_tests",
            Self::RelatedCode { .. } => "related_code",
            Self::SemanticSearch { .. } => "semantic_search",
        }
    }
}

pub(super) struct Repository<'a> {
    pub head: Option<&'a PinnedHead<'a>>,
    pub job: &'a ReviewJob,
    pub diff: &'a DiffSummary,
    pub related: Vec<Retrieved>,
    pub index: Option<&'a Index>,
    pub queries_left: usize,
    pub searches: HashMap<String, Vec<Hit>>,
    pub lookup: Lookup,
    pub head_paths: Option<BTreeSet<String>>,
    pub base_paths: Option<BTreeSet<String>>,
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|c| !matches!(c, "" | "." | ".."))
        && indexer::eligible(path)
}

fn matches(text: &str, q: &str, symbol: bool) -> bool {
    if symbol {
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == q)
    } else {
        text.contains(q)
    }
}

fn is_test(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("test") || path.contains("spec.") || path.contains("/spec/")
}

fn snippet(
    path: &str,
    base: bool,
    first: u32,
    text: &str,
    start: u32,
    ledger: &mut Ledger,
) -> Option<Value> {
    if start == 0 || start < first {
        return None;
    }
    let mut body = String::new();
    let mut end = start - 1;
    for line in text.lines().skip((start - first) as usize).take(64) {
        if body.len() + line.len() + 1 > 4800 {
            break;
        }
        body.push_str(line);
        body.push('\n');
        end = end.checked_add(1)?;
    }
    if end < start || indexer::contains_secret(&body) {
        return None;
    }
    let location = Location {
        path: path.to_owned(),
        start_line: start,
        end_line: end,
    };
    if !location.valid() {
        return None;
    }
    if let Some((id, _)) = ledger
        .iter()
        .find(|(k, s)| k.starts_with('S') && s.location == location && s.base == base)
    {
        return Some(json!({"already_read":id}));
    }
    let id = format!("S{}", ledger.len() + 1);
    ledger.insert(id.clone(), LineSource { location, base });
    Some(
        json!({"source":id,"path":path,"revision":if base {"base"} else {"head"},"first":start,"last":end,"content":body}),
    )
}

fn semantic_results(hits: &[Hit], ledger: &mut Ledger, limit: usize) -> Value {
    let mut matches = Vec::new();
    let mut left = limit.saturating_sub(100);
    for hit in hits.iter().take(5) {
        let c = &hit.source;
        let location = Location {
            path: c.path.clone(),
            start_line: c.start_line,
            end_line: c.end_line,
        };
        if !location.valid() || !valid_path(&c.path) || indexer::contains_secret(&c.content) {
            continue;
        }
        let existing = ledger
            .iter()
            .find(|(k, s)| k.starts_with('S') && !s.base && s.location == location);
        let id = format!("S{}", ledger.len() + 1);
        let entry = if let Some((id, _)) = existing {
            json!({"already_read":id})
        } else {
            json!({"source":id,"path":c.path,"first":c.start_line,"last":c.end_line,
                "revision":if hit.diff {"pull_request_diff"} else {"head"},"content":c.content})
        };
        let size = entry.to_string().len() + 1;
        if size > left {
            continue;
        }
        if existing.is_none() {
            ledger.insert(
                id,
                LineSource {
                    location,
                    base: false,
                },
            );
        }
        left -= size;
        matches.push(entry);
    }
    json!({"matches":matches,"exhaustive":false})
}

// Follow only explicit sibling source includes. These paths still go through
// the pinned tree allowlist, ignore rules and secret checks in blob().
fn embedded_script(line: &str) -> Option<&str> {
    let (_, tail) = line.split_once("include_str!(\"")?;
    let (name, _) = tail.split_once("\")")?;
    (valid_path(name)
        && !name.contains('/')
        && matches!(
            name.rsplit_once('.')?.1,
            "js" | "mjs" | "py" | "rb" | "lua" | "sql" | "ts"
        ))
    .then_some(name)
}

fn preferred_script<'a>(
    lines: &[&'a str],
    path: &str,
    diff: &DiffSummary,
) -> Option<(usize, &'a str)> {
    use std::path::Path;
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| embedded_script(line).map(|name| (i, name)))
        .min_by_key(|(_, name)| {
            let child = Path::new(path).with_file_name(name);
            (
                !diff.files.iter().any(|f| Path::new(&f.path) == child),
                child.file_stem() != Path::new(path).file_stem(),
            )
        })
}

impl Repository<'_> {
    pub async fn embedded_sources(
        &mut self,
        config: &crate::config::RetrievalConfig,
    ) -> Vec<[Retrieved; 2]> {
        use std::path::Path;
        let mut out = Vec::new();
        let mut remaining = config.content_bytes.min(20_000);
        let mut reads = config.max_files.min(10);
        let hosts: Vec<_> = self
            .diff
            .files
            .iter()
            .filter(|f| f.path.ends_with(".rs") && !f.unknown)
            .map(|f| f.path.clone())
            .collect();
        for path in hosts {
            if reads < 2 || remaining < 512 {
                break;
            }
            reads -= 1;
            let Some(body) = self.blob(&path, false).await else {
                continue;
            };
            let lines: Vec<_> = body.lines().collect();
            let Some((i, name)) = preferred_script(&lines, &path, self.diff) else {
                continue;
            };
            let script = Path::new(&path)
                .with_file_name(name)
                .to_string_lossy()
                .into_owned();
            reads -= 1;
            let Some(code) = self.blob(&script, false).await else {
                continue;
            };
            let first = i.saturating_sub(44);
            let end = (i + 33).min(lines.len());
            let host = lines[first..end].join("\n");
            let cost = host.len() + code.len() + path.len() + script.len() + 256;
            if cost > remaining || code.trim().is_empty() || code.len() > 12_000 {
                continue;
            }
            remaining -= cost;
            out.push([
                Retrieved {
                    path,
                    start_line: first as u32 + 1,
                    end_line: end as u32,
                    content: host,
                },
                Retrieved {
                    path: script,
                    start_line: 1,
                    end_line: code.lines().count() as u32,
                    content: code,
                },
            ]);
        }
        out
    }

    // Match exact tree entries. The indexer admits regular blobs and omits symlinks.
    async fn paths(&mut self, base: bool) -> Option<&BTreeSet<String>> {
        let head = self.head?;
        let (sha, slot) = if base {
            (&self.job.base_sha, &mut self.base_paths)
        } else {
            (&self.job.head_sha, &mut self.head_paths)
        };
        if slot.is_none() {
            let files = indexer::list_blobs(head.dir, sha, head.token).await.ok()?;
            *slot = Some(
                files
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| {
                        valid_path(p) && !head.policy.is_some_and(|policy| policy.excluded(p))
                    })
                    .collect(),
            );
        }
        slot.as_ref()
    }

    async fn blob(&mut self, path: &str, base: bool) -> Option<String> {
        if !valid_path(path) || !self.paths(base).await?.contains(path) {
            return None;
        }
        let head = self.head?;
        let sha = if base {
            &self.job.base_sha
        } else {
            &self.job.head_sha
        };
        indexer::read_blob(head.dir, sha, path, head.token)
            .await
            .ok()
            .flatten()
    }

    // The verifier accepts numbered head lines only. Re-read the actual
    // locations behind the agent's source IDs. Never treat a base read or
    // a diff containing deletions as the text of the current implementation.
    pub async fn cited_head(
        &mut self,
        report: &crate::domain::Report,
        config: &crate::config::RetrievalConfig,
    ) -> Vec<Retrieved> {
        let locations: HashMap<_, _> = report
            .evidence
            .iter()
            .filter(|e| e.revision == report.run.target)
            .filter_map(|e| Some((&e.id, e.location.as_ref()?)))
            .collect();
        let mut seen = HashSet::new();
        let mut remaining = config.content_bytes;
        let trace = super::boundary(&self.diff.files);
        let mut sources = Vec::new();
        for f in &report.findings {
            for id in &f.evidence_ids {
                if remaining == 0 || seen.len() >= config.max_files {
                    return sources;
                }
                let Some(loc) = locations.get(id) else {
                    continue;
                };
                if !seen.insert(id) || !loc.valid() {
                    continue;
                }
                let Some(body) = self.blob(&loc.path, false).await else {
                    continue;
                };
                let lines: Vec<_> = body.lines().collect();
                let first = (loc.start_line as usize) - 1;
                let last = loc.end_line as usize;
                if last > lines.len() {
                    continue;
                }
                // Include nearby callers of a cited support type. A read
                // ending halfway through its consumer loses the contract.
                let support = loc.path != f.location.path && trace;
                let margins: &[(usize, usize)] = if support {
                    &[(16, 128), (16, 80), (24, 24), (0, 0)]
                } else {
                    &[(24, 24), (0, 0)]
                };
                for &(before, after) in margins {
                    let start = first.saturating_sub(before);
                    let end = last.saturating_add(after).min(lines.len());
                    let content = lines[start..end].join("\n") + "\n";
                    let cost = content.len() + loc.path.len() + 128;
                    if cost > remaining.min(8500) {
                        continue;
                    }
                    remaining -= cost;
                    sources.push(Retrieved {
                        path: loc.path.clone(),
                        start_line: (start + 1) as u32,
                        end_line: end as u32,
                        content,
                    });
                    break;
                }
            }
        }
        sources
    }

    pub async fn semantic(
        &mut self,
        query: &str,
        ledger: &mut Ledger,
        limit: usize,
        part_left: &mut usize,
    ) -> Option<Value> {
        if !(3..=320).contains(&query.len())
            || query.chars().any(char::is_control)
            || !query.chars().any(char::is_alphanumeric)
            || indexer::contains_secret(query)
            || limit < 512
        {
            return None;
        }
        let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if !self.searches.contains_key(&query) {
            let index = self.index?;
            let head = self.head?;
            if self.queries_left == 0 || *part_left == 0 {
                return None;
            }
            self.queries_left -= 1;
            *part_left -= 1;
            let hits = match index
                .search(&query, head.dir, head.token, self.job, head.policy)
                .await
            {
                Ok(hits) => hits,
                Err(_) => {
                    let _ = crate::telemetry::record(json!({"kind":"review.semantic_unavailable"}));
                    return None;
                }
            };
            self.searches.insert(query.clone(), hits);
        }
        Some(semantic_results(self.searches.get(&query)?, ledger, limit))
    }

    pub async fn execute(&mut self, tool: &Tool, ledger: &mut Ledger) -> Option<Value> {
        use Tool::*;
        let query = match tool {
            ListFiles { query } if query.len() <= 128 => {
                let paths: Vec<_> = self
                    .paths(false)
                    .await?
                    .iter()
                    .filter(|p| p.contains(query))
                    .take(40)
                    .collect();
                return Some(json!({"paths":paths,"limited":paths.len()==40}));
            }
            ReadFile { path, start } | ReadBase { path, start } => {
                let base = matches!(tool, ReadBase { .. });
                let text = self.blob(path, base).await?;
                return snippet(path, base, 1, &text, *start, ledger);
            }
            GetDiff { path, start } => {
                let f = self
                    .diff
                    .files
                    .iter()
                    .find(|f| f.path == *path && !f.unknown && valid_path(path))?;
                let part = crate::review_batches::hunk_fragments(f, 4200)
                    .into_iter()
                    .find(|f| {
                        f.edits
                            .first()
                            .is_some_and(|e| e.target_start.saturating_add(e.target_lines) > *start)
                    })?;
                if part.hunk_text.len() > 4800 || indexer::contains_secret(&part.hunk_text) {
                    return None;
                }
                let e = part.edits.first()?;
                if e.target_lines == 0 || e.target_start == 0 {
                    return None;
                }
                let id = format!("S{}", ledger.len() + 1);
                ledger.insert(
                    id.clone(),
                    LineSource {
                        base: false,
                        location: Location {
                            path: path.to_owned(),
                            start_line: e.target_start,
                            end_line: e.target_start.checked_add(e.target_lines - 1)?,
                        },
                    },
                );
                return Some(json!({"source":id,"path":path,"diff":part.hunk_text}));
            }
            SearchCode { query }
            | FindReferences { query }
            | ReadTests { query }
            | RelatedCode { query } => query,
            _ => return None,
        };
        if !(3..=96).contains(&query.len())
            || query.chars().any(char::is_control)
            || !query.chars().any(char::is_alphanumeric)
            || indexer::contains_secret(query)
        {
            return None;
        }
        let tests = matches!(tool, ReadTests { .. });
        let symbol = matches!(tool, FindReferences { .. });
        let mut results = Vec::new();
        let mut seen = HashSet::new();
        // Search the pinned index excerpts first. Return at most two ranges.
        for r in &self.related {
            if tests && !is_test(&r.path) || !valid_path(&r.path) || seen.contains(&r.path) {
                continue;
            }
            if let Some(i) = r.content.lines().position(|l| matches(l, query, symbol)) {
                if let Some(v) = snippet(
                    &r.path,
                    false,
                    r.start_line,
                    &r.content,
                    r.start_line.saturating_add(i.saturating_sub(12) as u32),
                    ledger,
                ) {
                    results.push(v);
                    seen.insert(r.path.clone());
                    if results.len() == 2 {
                        break;
                    }
                }
            }
        }
        let mut partial = false;
        if results.len() < 2 && !matches!(tool, RelatedCode { .. }) {
            if let Some(h) = self.head {
                if let Ok(paths) = self.lookup.paths_for(h, &self.job.head_sha, query).await {
                    partial = self.lookup.partial();
                    for p in paths
                        .get()?
                        .iter()
                        .filter(|p| !seen.contains(*p) && (!tests || is_test(p)))
                        .take(6)
                    {
                        let Some(text) = self.blob(p, false).await else {
                            partial = true;
                            continue;
                        };
                        if let Some(i) = text.lines().position(|l| matches(l, query, symbol)) {
                            if let Some(v) =
                                snippet(p, false, 1, &text, 1 + i.saturating_sub(12) as u32, ledger)
                            {
                                results.push(v);
                                if results.len() == 2 {
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    partial = true;
                }
            } else {
                partial = true;
            }
        }
        Some(json!({"matches":results,"lookup_unavailable":partial,"exhaustive":false}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefer_changed_script_over_first_include() {
        let lines = [
            r#"include_str!("other.js")"#,
            r#"include_str!("host.js")"#,
            r#"include_str!("codec.js")"#,
        ];
        let mut diff = DiffSummary { files: vec![] };
        assert_eq!(
            preferred_script(&lines, "pkg/host.rs", &diff),
            Some((1, "host.js"))
        );
        diff.files.push(crate::git::ChangedFile {
            path: "pkg/codec.js".into(),
            base_path: String::new(),
            kind: "modified".into(),
            unknown: false,
            edits: vec![],
            hunk_text: String::new(),
            excerpt: String::new(),
        });
        assert_eq!(
            preferred_script(&lines, "pkg/host.rs", &diff),
            Some((2, "codec.js"))
        );
    }
    #[test]
    fn script_links_are_local_source_only() {
        assert_eq!(
            embedded_script(r#"execute(include_str!("script.py"))"#),
            Some("script.py")
        );
        for path in [
            "../script.py",
            "/script.js",
            "private.env",
            "code/worker.ts",
            "secret.pem",
        ] {
            assert!(embedded_script(&format!("include_str!(\"{path}\")")).is_none());
        }
    }
    #[test]
    fn tool_arguments_and_paths_are_restricted() {
        for p in [
            "../other.rs",
            "/tmp/x.rs",
            "src/../other.rs",
            "x\\y.rs",
            "a:b.rs",
            ".env",
            "foo//bar.rs",
        ] {
            assert!(!valid_path(p));
        }
        assert!(valid_path("src/other.rs"));
        assert!(serde_json::from_str::<Tool>(
            r#"{"tool":"read_file","path":"src/a.rs","start":1,"sha":"other"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<Tool>(r#"{"tool":"shell","command":"ignored"}"#).is_err());
        assert!(!matches("also_remove()", "remove", true));
    }
    #[test]
    fn semantic_sources_are_bounded_and_not_reissued() {
        let hits: Vec<_> = (1..=8)
            .map(|line| Hit {
                diff: line == 1,
                source: Retrieved {
                    path: "src/handler.rs".into(),
                    start_line: line,
                    end_line: line,
                    content: "data".into(),
                },
            })
            .collect();
        let mut ledger = Ledger::new();
        let tiny = semantic_results(&hits, &mut ledger, 64);
        assert_eq!(tiny["matches"], json!([]));
        assert!(ledger.is_empty());
        let result = semantic_results(&hits, &mut ledger, 12_000);
        assert_eq!(result["matches"][0]["revision"], "pull_request_diff");
        assert_eq!(result["matches"][1]["revision"], "head");
        assert_eq!(ledger.len(), 5);
        let again = semantic_results(&hits, &mut ledger, 12_000);
        assert_eq!(again["matches"][0]["already_read"], "S1");
        assert!(again["matches"][0].get("content").is_none());
        assert_eq!(ledger.len(), 5);
        assert!(serde_json::from_str::<Tool>(
            r#"{"tool":"semantic_search","query":"data","tenant_id":"other"}"#
        )
        .is_err());
    }

    #[test]
    fn exact_slices_remain_distinct_across_revisions() {
        let mut l = Ledger::new();
        let text = "line\n".repeat(90);
        let first = snippet("src/a.rs", false, 1, &text, 7, &mut l).unwrap();
        assert_eq!(first["last"], 70);
        assert!(snippet("src/a.rs", false, 1, &text, 7, &mut l)
            .unwrap()
            .get("already_read")
            .is_some());
        assert_ne!(
            first["source"],
            snippet("src/a.rs", true, 1, &text, 7, &mut l).unwrap()["source"]
        );
        assert!(snippet("src/a.rs", true, 1, &text, 0, &mut l).is_none());
    }
}
