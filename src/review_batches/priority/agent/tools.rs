//! Read-only source access. Only complete lines returned by Read or Grep
//! qualify as evidence, independently for each pinned revision.
use super::super::{lookup::Lookup, PinnedHead};
use crate::{
    config::{RetrievalConfig, ReviewJob},
    domain::Location,
    error::Result,
    git::DiffSummary,
    retrieval::indexer,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn definitions() -> Vec<Value> {
    let search = json!({"path":{"type":"string","description":"head or base, optionally followed by /directory or /file"},
                        "query":{"type":"string","minLength":1,"maxLength":192}});
    let read = json!({"path":{"type":"string","description":"head/path/to/file or base/path/to/file"},
                      "start":{"type":"integer","minimum":1},"end":{"type":"integer","minimum":1}});
    [
        ("Read", "Read complete source lines, 1-based inclusive, default 1..80, up to 160. Each lines array starts at start.", read, vec!["path"]),
        ("Grep", "Find a case-sensitive literal in source. Returns matching lines with 1-based start. Results may be partial. Use Glob then Read for unfetched files.", search.clone(), vec!["path","query"]),
        ("Glob", "List eligible source paths matching a case-insensitive path fragment. * matches any text. Results may be partial.", search, vec!["path","query"]),
    ].into_iter().map(|(name, description, properties, required)| json!({
        "type":"function","name":name,"description":description,"strict":false,
        "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
    })).collect()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    start: Option<u32>,
    end: Option<u32>,
    query: Option<String>,
}

fn safe(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|part| matches!(part, "" | "." | ".."))
        && !indexer::contains_secret(path)
}

fn scoped(path: &str, scope: &str) -> bool {
    scope.is_empty()
        || path == scope
        || path.strip_prefix(scope).is_some_and(|s| s.starts_with('/'))
}

fn matches_path(path: &str, pattern: &str) -> bool {
    // Consume the remaining suffix once per fragment. No regex or wildcard
    // backtracking, even for a long sequence of repeated stars.
    let lower = path.to_lowercase();
    let mut rest = lower.as_str();
    for part in pattern.split('*').filter(|part| !part.is_empty()) {
        let Some((_, tail)) = rest.split_once(part) else {
            return false;
        };
        rest = tail;
    }
    true
}

/// Charge the escaped JSON length, including the separator between results.
/// An over-budget line ends the excerpt, never elides a line in its middle.
fn excerpt<'a>(
    path: &str,
    start: u32,
    lines: impl Iterator<Item = &'a str>,
    out: &mut Vec<Value>,
    left: &mut usize,
) -> Option<std::ops::Range<u32>> {
    let mut item = json!({"path":path,"start":start,"lines":[]});
    let overhead = item.to_string().len() + usize::from(!out.is_empty());
    let mut budget = left.checked_sub(overhead)?;
    let mut visible = Vec::new();
    for line in lines {
        if line.len() > budget {
            break;
        }
        let cost = json!(line).to_string().len() + usize::from(!visible.is_empty());
        if cost > budget {
            break;
        }
        budget -= cost;
        visible.push(line);
    }
    if visible.is_empty() {
        return None;
    }
    let range = start..start + visible.len() as u32;
    item["lines"] = json!(visible);
    *left = budget;
    out.push(item);
    Some(range)
}

#[derive(Default)]
struct Tree {
    paths: Option<BTreeSet<String>>,
    search: Lookup,
    blobs: BTreeMap<String, Option<String>>,
    large: BTreeSet<String>,
    seen: BTreeMap<String, BTreeSet<u32>>,
}

pub(super) struct Repository<'a> {
    head: &'a PinnedHead<'a>,
    job: &'a ReviewJob,
    diff: &'a DiffSummary,
    trees: [Tree; 2],
    bytes: usize,
    files: usize,
}

impl<'a> Repository<'a> {
    pub(super) fn new(
        head: &'a PinnedHead<'a>,
        job: &'a ReviewJob,
        diff: &'a DiffSummary,
        config: &'a RetrievalConfig,
    ) -> Self {
        Self {
            head,
            job,
            diff,
            trees: Default::default(),
            bytes: config.content_bytes,
            files: config.max_files.min(64),
        }
    }

    pub(super) fn observed(&self, base: bool, location: &Location) -> bool {
        location.valid()
            && self.trees[base as usize]
                .seen
                .get(&location.path)
                .is_some_and(|seen| {
                    (location.start_line..=location.end_line).all(|line| seen.contains(&line))
                })
    }

    #[cfg(test)]
    pub(super) fn seed(&mut self, base: bool, path: &str, content: &str) {
        let tree = &mut self.trees[base as usize];
        tree.paths
            .get_or_insert_with(BTreeSet::new)
            .insert(path.to_owned());
        tree.blobs.insert(path.to_owned(), Some(content.to_owned()));
    }

    pub(super) async fn execute(
        &mut self,
        name: &str,
        args: &Value,
        limit: usize,
    ) -> Result<Value> {
        let limit = limit.min(self.bytes).min(32_768);
        if limit < 2 {
            return Ok(json!([]));
        }
        let invalid = || {
            if limit >= 34 {
                json!({"error":"invalid tool arguments"})
            } else {
                json!([])
            }
        };
        let Ok(args) = serde_json::from_value::<Args>(args.clone()) else {
            return Ok(invalid());
        };
        let path = args.path.strip_prefix("/work/").unwrap_or(&args.path);
        if !safe(path.strip_suffix('/').unwrap_or(path)) {
            return Ok(invalid());
        }
        let (side, scope) = path.split_once('/').unwrap_or((path, ""));
        let scope = scope.strip_suffix('/').unwrap_or(scope);
        let (base, sha) = match side {
            "head" => (false, &self.job.head_sha),
            "base" => (true, &self.job.base_sha),
            _ => return Ok(invalid()),
        };
        let query = args.query.as_deref().unwrap_or_default();
        let start = args.start.unwrap_or(1);
        let end = args
            .end
            .unwrap_or(start.saturating_add(79))
            .min(start.saturating_add(159));
        match name {
            "Read" if !scope.is_empty() && start > 0 && end >= start && args.query.is_none() => (),
            "Grep" | "Glob"
                if args.start.is_none()
                    && args.end.is_none()
                    && !query.trim().is_empty()
                    && query.len() <= 192
                    && !query.chars().any(char::is_control)
                    && !indexer::contains_secret(query) => {}
            _ => return Ok(invalid()),
        }
        let tree = &mut self.trees[base as usize];
        if self.files == 0 && tree.paths.is_none() {
            return Ok(json!([]));
        }
        if tree.paths.is_none() {
            // list_blobs excludes symlinks and submodules before any path lookup.
            let entries = indexer::list_blobs(self.head.dir, sha, self.head.token).await?;
            tree.paths = Some(
                entries
                    .into_iter()
                    .map(|(path, _)| path)
                    .filter(|path| {
                        safe(path)
                            && indexer::candidate(path)
                            && !self.head.policy.is_some_and(|p| p.excluded(path))
                    })
                    .collect(),
            );
        }
        let paths = tree.paths.as_ref().unwrap();
        let mut out = Vec::new();
        let mut left = limit - 2; // JSON array brackets
        if name == "Glob" {
            let pattern = query.to_lowercase();
            for path in paths
                .range(scope.to_owned()..)
                .take_while(|path| path.starts_with(scope))
                .filter(|path| scoped(path, scope) && matches_path(path, &pattern))
                .filter(|p| indexer::eligible(p) || self.diff.files.iter().any(|f| if base { f.base_path == **p } else { f.path == **p }))
                .take(48)
            {
                let item = json!(format!("{side}/{path}"));
                let cost = item.to_string().len() + usize::from(!out.is_empty());
                if cost > left {
                    break;
                }
                left -= cost;
                out.push(item);
            }
        } else {
            let mut candidates = Vec::new();
            if let Some(file) = paths.get(scope) {
                candidates.push(file);
            } else if name == "Grep" && paths.len() == tree.blobs.len() {
                candidates.extend(paths.iter().filter(|p| {
                    scoped(p, scope)
                        && tree.blobs[*p]
                            .as_deref()
                            .is_some_and(|text| text.contains(query))
                }));
            } else if name == "Grep" {
                let hits = tree.search.paths_for(self.head, sha, query).await?;
                candidates.extend(
                    hits.get()
                        .into_iter()
                        .flatten()
                        .filter(|p| scoped(p, scope))
                        .filter_map(|p| paths.get(p)),
                );
                // Lookup caches the locally available objects. Include lazy reads
                // made since then and a bounded set of changed paths on a cold clone.
                if tree.search.partial() {
                    let changed =
                        self.diff
                            .files
                            .iter()
                            .map(|f| if base { &f.base_path } else { &f.path });
                    for path in tree
                        .blobs
                        .keys()
                        .chain(tree.large.iter())
                        .chain(changed.filter(|p| scoped(p, scope)).take(8))
                        .filter_map(|p| paths.get(p))
                    {
                        if scoped(path, scope) && !candidates.contains(&path) {
                            candidates.push(path);
                        }
                    }
                }
            }
            let mut observed = Vec::new();
            for path in candidates.into_iter().take(16) {
                if left < 32 || out.len() >= 24 {
                    break;
                }
                let transient;
                let text = if let Some(cached) = tree.blobs.get(path) {
                    let Some(text) = cached else { continue };
                    text
                } else {
                    if !tree.large.contains(path) {
                        if self.files == 0 {
                            continue;
                        }
                        self.files -= 1;
                    }
                    let Some(body) =
                        indexer::review_blob(self.head.dir, sha, path, self.head.token).await?
                    else {
                        tree.blobs.insert(path.clone(), None);
                        continue;
                    };
                    if body.len() as u64 > indexer::MAX_FILE_BYTES {
                        // Remember the path for partial-clone searches, never the large body.
                        tree.large.insert(path.clone());
                        transient = body;
                        &transient
                    } else {
                        tree.blobs.entry(path.clone()).or_default().insert(body)
                    }
                };
                let full_path = format!("{side}/{path}");
                if name == "Read" {
                    let lines = text
                        .lines()
                        .skip((start - 1) as usize)
                        .take((end - start + 1) as usize);
                    if let Some(range) = excerpt(&full_path, start, lines, &mut out, &mut left) {
                        observed.push((path, range));
                    }
                } else {
                    for (i, line) in text
                        .lines()
                        .enumerate()
                        .filter(|(_, line)| line.contains(query))
                        .take(6.min(24 - out.len()))
                    {
                        if let Some(range) = excerpt(
                            &full_path,
                            i as u32 + 1,
                            std::iter::once(line),
                            &mut out,
                            &mut left,
                        ) {
                            observed.push((path, range));
                        }
                    }
                }
            }
            // A cancelled or failed multi-file search returned no model evidence.
            for (path, range) in observed {
                tree.seen.entry(path.to_owned()).or_default().extend(range);
            }
        }
        self.bytes -= limit - left;
        Ok(Value::Array(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_relative_paths_and_component_scopes() {
        for path in [
            "",
            "/",
            "/tmp/a.rs",
            "../a.rs",
            "base/./x",
            "a//b",
            "a:b",
            "a\\b",
            "a\nb",
            "github_pat_redacted.rs",
        ] {
            assert!(!safe(path));
        }
        assert!(!scoped("src2/file.rs", "src"));
        assert!(scoped("src/file.rs", "src"));
        assert!(matches_path("p/File.rs", "*file*.rs"));
        assert!(!matches_path("p/File.rs", "rs*file"));
    }

    #[tokio::test]
    async fn verifier_recognizes_source_outside_the_hunk_and_rejects_unsafe_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let code = b"fn calculate(x: int) -> int {\n    return x + 1;\n}\n";
        let job = crate::review_batches::source_fixture::trees(dir.path(), &[
            ("src/main.nov42", b"fn calculate(x: int) { return x; }", code),
            ("src/example.rt", b"", code),
            ("src/ignored.nov42", b"", code),
            ("src/notes.nov42", b"", b"Meeting notes"),
            ("src/data.nov42", b"", b"fn calculate() {}\0binary"),
            ("src/bad.nov42", b"", b"fn calculate() {}\n-----BEGIN PRIVATE KEY-----"),
        ]);
        let policy = crate::ignore::IgnorePolicy::parse(b"src/ignored.nov42\n").unwrap();
        let head = PinnedHead {dir:dir.path(),token:"",policy:Some(&policy)};
        let diff = DiffSummary {files:vec![]};
        let config = RetrievalConfig::default();
        let mut repo = Repository::new(&head, &job, &diff, &config);
        let hits = repo.execute("Grep", &json!({"path":"head","query":"calculate"}), 4096).await.unwrap();
        assert_eq!(hits.as_array().unwrap().len(),2,"{hits}");
        for name in ["head/src/main.nov42","base/src/main.nov42","head/src/example.rt"] {
            let lines = repo.execute("Read", &json!({"path":name,"start":1,"end":1}), 512).await.unwrap();
            assert!(lines[0]["lines"][0].as_str().unwrap().contains("calculate"));
        }
        for name in ["ignored", "data","notes","bad"] {
            let path = format!("head/src/{name}.nov42");
            let lines = repo.execute("Read",&json!({"path":path,"start":1,"end":1}),512).await.unwrap();
            assert_eq!(lines, json!([]));
        }
    }

    #[tokio::test]
    async fn verifier_reads_and_searches_large_sources_without_caching_or_overclaiming() {
        let dir = tempfile::tempdir().unwrap();
        let path = "src/large.js";
        let text = format!("{}\nprevious();\nconsume(value);", "x".repeat(530_000));
        let job = crate::review_batches::source_fixture::fixture(
            dir.path(),
            path,
            b"old",
            text.as_bytes(),
        );
        let head = PinnedHead {
            dir: dir.path(),
            token: "",
            policy: None,
        };
        let diff = DiffSummary { files: vec![] };
        let config = RetrievalConfig {
            max_files: 1,
            ..Default::default()
        };
        let mut repo = Repository::new(&head, &job, &diff, &config);
        let args = json!({"path":"head/src/large.js","start":2,"end":2});
        let location = Location {
            path: path.into(),
            start_line: 2,
            end_line: 3,
        };
        let lines = repo.execute("Read", &args, 512).await.unwrap();
        assert_eq!(lines[0]["lines"], json!(["previous();"]));
        assert!(!repo.observed(false, &location));
        assert!(repo.trees[0].blobs.is_empty());
        let grep = json!({"path":"head","query":"consume"});
        let matches = repo.execute("Grep", &grep, 512).await.unwrap();
        assert_eq!(matches[0]["start"], 3);
        assert!(repo.observed(false, &location));
        assert!(!repo.observed(true, &location));
    }

    #[tokio::test]
    async fn only_complete_visible_lines_count_as_evidence() {
        let head = PinnedHead {
            dir: std::path::Path::new(""),
            token: "",
            policy: None,
        };
        let job =
            serde_json::from_str(include_str!("../../../../examples/job.example.json")).unwrap();
        let diff = DiffSummary { files: vec![] };
        let config = RetrievalConfig::default();
        let mut repo = Repository::new(&head, &job, &diff, &config);
        let path = "src/a.rs";
        repo.seed(false, path, "hit\n\t\"é\"\nhit\n");
        repo.seed(true, path, "other\n");
        let loc = |start_line, end_line| Location {
            path: path.to_owned(),
            start_line,
            end_line,
        };
        let names = repo
            .execute("Glob", &json!({"path":"head/src","query":"*.rs"}), 200)
            .await
            .unwrap();
        assert_eq!(names, json!(["head/src/a.rs"]));
        assert!(!repo.observed(false, &loc(1, 1)));
        let matches = repo
            .execute("Grep", &json!({"path":"head","query":"hit"}), 200)
            .await
            .unwrap();
        assert_eq!(matches[1]["start"], 3);
        assert!(repo.observed(false, &loc(1, 1)));
        assert!(repo.observed(false, &loc(3, 3)));
        assert!(!repo.observed(false, &loc(1, 3)));
        assert!(!repo.observed(true, &loc(1, 1)));
        let args = json!({"path":"/work/head/src/a.rs","start":2,"end":2});
        let expected = json!([{"path":"head/src/a.rs","start":2,"lines":["\t\"é\""]}]);
        let size = expected.to_string().len();
        assert_eq!(
            repo.execute("Read", &args, size - 1).await.unwrap(),
            json!([])
        );
        assert!(!repo.observed(false, &loc(2, 2)));
        assert_eq!(repo.execute("Read", &args, size).await.unwrap(), expected);
        assert!(repo.observed(false, &loc(1, 3)));
        assert!(!repo.observed(false, &loc(1, 4)));
        let result = repo
            .execute("Read", &json!({"path":"base/src/a.rs"}), 200)
            .await
            .unwrap();
        assert_eq!(result[0]["lines"], json!(["other"]));
        assert!(repo.observed(true, &loc(1, 1)));
        assert!(!repo.observed(true, &loc(1, 2)));
        let fresh = Repository::new(&head, &job, &diff, &config);
        assert!(!fresh.observed(true, &loc(1, 1)));
        assert!(!fresh.observed(false, &loc(1, 1)));
    }
}
