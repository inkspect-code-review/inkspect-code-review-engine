//! Bounded literal searches for discovery hints and unresolved evidence.
use super::{Location, PinnedHead, Retrieved};
use crate::{config::RetrievalConfig, error::Result, retrieval::indexer};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{Mutex, OnceCell};

pub(super) fn evidence_query(question: &str, terms: &[String]) -> Option<String> {
    let question = question.split_whitespace().collect::<Vec<_>>().join(" ");
    let hints = literals(terms).join(" ");
    let query = format!("{question} {hints}");
    let query = query.trim();
    if query.len() < 3
        || query.chars().any(char::is_control)
        || !query.chars().any(char::is_alphanumeric)
        || indexer::contains_secret(query)
    {
        return None;
    }
    Some(crate::retrieval::bounded(query, 320))
}

// Keep the new sources inside one retry allowance, even when both searches hit.
pub(super) fn merge_evidence(
    semantic: Vec<Retrieved>,
    literal: Vec<Retrieved>,
    seen: &[Retrieved],
    config: &RetrievalConfig,
) -> Vec<Retrieved> {
    let mut selected = Vec::new();
    let mut left = config.content_bytes.min(16_384);
    for source in semantic.into_iter().chain(literal) {
        if selected.len() >= config.max_files.min(8) {
            break;
        }
        let cost = source.path.len() + source.content.len() + 128;
        if cost > left || super::covers(seen, &source) || super::covers(&selected, &source) {
            continue;
        }
        left -= cost;
        selected.push(source);
    }
    selected
}

// A document can point to the implementation, but a mention alone does not
// establish the behavior. Resolve only exact, unambiguous names in this tree.
fn referenced_paths(docs: &[Retrieved], paths: impl Iterator<Item = String>) -> Vec<String> {
    let names: std::collections::BTreeSet<_> = docs
        .iter()
        .filter(|s| s.path.ends_with(".md") || s.path.ends_with(".mdx"))
        .flat_map(|s| {
            s.content
                .split(|c: char| !c.is_alphanumeric() && !"_./-".contains(c))
        })
        .map(|w| w.trim_end_matches('.').trim_start_matches("./"))
        .filter(|w| w.contains('.') && w.len() <= 256 && !w.ends_with(".md"))
        .take(64)
        .collect();
    let mut matched = std::collections::BTreeMap::new();
    for path in paths {
        let name = path.rsplit('/').next().unwrap_or(&path);
        let key = if names.contains(path.as_str()) {
            &path
        } else if names.contains(name) {
            name
        } else {
            continue;
        };
        matched
            .entry(key.to_string())
            .and_modify(|v| *v = None)
            .or_insert(Some(path));
    }
    matched.into_values().flatten().take(2).collect()
}

pub(super) async fn follow_references(
    docs: &[Retrieved],
    terms: &[String],
    seen: &[Retrieved],
    head: &PinnedHead<'_>,
    sha: &str,
) -> Result<Vec<Retrieved>> {
    if !docs
        .iter()
        .any(|s| s.path.ends_with(".md") || s.path.ends_with(".mdx"))
    {
        return Ok(vec![]);
    }
    let tree = indexer::list_blobs(head.dir, sha, head.token).await?;
    let paths = referenced_paths(
        docs,
        tree.into_iter().map(|(p, _)| p).filter(|p| {
            indexer::candidate(p) && !head.policy.is_some_and(|policy| policy.excluded(p))
        }),
    );
    let mut out = Vec::new();
    let mut bytes = 6000;
    for path in paths {
        if let Some(content) = indexer::review_blob(head.dir, sha, &path, head.token).await? {
            for term in literals(terms) {
                add_window(&mut out, &mut bytes, seen, term, &path, 1, &content);
                if out.len() == 3 {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

#[derive(Default)]
pub(in crate::review_batches) struct Lookup {
    paths: OnceCell<(Vec<String>, bool)>,
    hits: Mutex<HashMap<String, Arc<OnceCell<Vec<String>>>>>,
}

pub(super) fn literals(terms: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    for term in terms {
        let term = term.trim();
        if (3..=96).contains(&term.len())
            && !term.chars().any(char::is_control)
            && term.chars().any(char::is_alphanumeric)
            && !out.contains(&term)
        {
            out.push(term);
            if out.len() == 4 {
                break;
            }
        }
    }
    out
}

impl Lookup {
    #[cfg(test)]
    pub(in crate::review_batches) fn partial_inventory(mut paths: Vec<String>) -> Self {
        paths.sort_unstable();
        let lookup = Self::default();
        lookup.paths.set((paths, true)).unwrap();
        lookup
    }

    pub(in crate::review_batches) fn partial(&self) -> bool {
        self.paths.get().is_some_and(|(_, partial)| *partial)
    }

    pub(in crate::review_batches) fn searched_locally(&self, path: &str) -> bool {
        self.paths.get().is_some_and(|(paths, _)| {
            paths.binary_search_by(|p| p.as_str().cmp(path)).is_ok()
        })
    }

    pub(in crate::review_batches) async fn paths_for(
        &self,
        head: &PinnedHead<'_>,
        sha: &str,
        term: &str,
    ) -> Result<Arc<OnceCell<Vec<String>>>> {
        self.ranked_paths(head, sha, term, None).await
    }

    pub(in crate::review_batches) async fn ranked_paths(
        &self,
        head: &PinnedHead<'_>,
        sha: &str,
        term: &str,
        order: Option<&crate::retrieval::pull::semantic::SourceOrder<'_>>,
    ) -> Result<Arc<OnceCell<Vec<String>>>> {
        let hits = self
            .hits
            .lock()
            .await
            .entry(term.to_owned())
            .or_default()
            .clone();
        hits.get_or_try_init(|| async {
            let (allowed, _) = self
                .paths
                .get_or_try_init(|| async {
                    // A reused index does not populate the partial clone. Git grep
                    // can abort a whole batch on a single unfetched blob. Walk
                    // only this tree, omitting promised objects, never history.
                    let objects = crate::git::index_git(
                        head.dir,
                        &["rev-list", "--objects", "--no-object-names", "--no-walk",
                          "--missing=allow-promisor", &format!("{sha}^{{tree}}")],
                        head.token,
                    ).await?;
                    let available: HashSet<_> = objects.split(|b| *b == b'\n').collect();
                    let mut paths = Vec::new();
                    let mut skipped = 0usize;
                    for (path, oid) in indexer::list_blobs(head.dir, sha, head.token).await? {
                        if !indexer::candidate(&path) || head.policy.is_some_and(|policy| policy.excluded(&path)) {
                            continue;
                        }
                        if available.contains(oid.as_bytes()) {
                            paths.push(path);
                        } else {
                            skipped += 1;
                        }
                    }
                    if skipped > 0 {
                        paths.sort_unstable();
                        crate::telemetry::record(serde_json::json!({"kind":"review.partial_lookup","available":paths.len(),"skipped":skipped}))?;
                    }
                    Ok::<_, crate::error::EngineError>((paths, skipped > 0))
                })
                .await?;
            let mut found = Vec::new();
            // Keep the inventory sorted for searched_locally. Apply the
            // review's path preference before the 24-hit ceiling.
            let mut paths: Vec<_> = allowed.iter().map(String::as_str).collect();
            if let Some(order) = order {
                paths.sort_by_cached_key(|path| order.rank(path));
            }
            let mut paths = paths.into_iter().peekable();
            while paths.peek().is_some() && found.len() < 24 {
                let mut args = vec![
                    "--literal-pathspecs",
                    "grep",
                    "--no-textconv",
                    "--threads=1",
                    "-I",
                    "-F",
                    "-l",
                    "-z",
                    "-e",
                    term,
                    sha,
                    "--",
                ];
                let mut bytes = 0;
                while let Some(path) = paths.peek() {
                    if bytes > 0 && bytes + path.len() > 64_000 {
                        break;
                    }
                    bytes += path.len() + 1;
                    args.push(paths.next().unwrap());
                }
                let names = crate::git::index_git(head.dir, &args, head.token).await?;
                found.extend(
                    names
                        .split(|b| *b == 0)
                        .filter_map(|raw| {
                            let name = std::str::from_utf8(raw)
                                .ok()?
                                .strip_prefix(sha)?
                                .strip_prefix(':')?;
                            Some(name.to_owned())
                        }),
                );
                // The tree walk can return names in a different order.
                if let Some(order) = order {
                    found.sort_by_cached_key(|path| order.rank(path));
                }
                found.truncate(24);
            }
            Ok::<_, crate::error::EngineError>(found)
        })
        .await?;
        Ok(hits)
    }

    pub(super) async fn search(
        &self,
        terms: &[String],
        seen: &[Retrieved],
        pool: &[Retrieved],
        head: Option<&PinnedHead<'_>>,
        sha: &str,
        config: &RetrievalConfig,
    ) -> Result<Vec<Retrieved>> {
        let mut new = Vec::new();
        // With repository retrieval disabled the pool consists only of changed lines.
        let retrieval = config.content_bytes > 0 && config.max_files > 0;
        let head = head.filter(|_| retrieval);
        let max_windows = if retrieval {
            config.max_files.min(8)
        } else {
            8
        };
        let mut bytes = if retrieval {
            config.content_bytes.min(48_000)
        } else {
            48_000
        };
        for term in literals(terms) {
            if bytes == 0 || new.len() >= max_windows {
                break;
            }
            let start = new.len();
            // Prefer evidence already verified for this job before reading other head files.
            for s in pool {
                add_window(
                    &mut new,
                    &mut bytes,
                    seen,
                    term,
                    &s.path,
                    s.start_line,
                    &s.content,
                );
                if new.len() - start >= 2 || new.len() >= max_windows {
                    break;
                }
            }
            if new.len() > start {
                continue;
            }
            if let Some(head) = head {
                let paths = self.paths_for(head, sha, term).await?;
                for path in paths.get().expect("initialized search") {
                    if let Some(content) =
                        indexer::review_blob(head.dir, sha, path, head.token).await?
                    {
                        add_window(&mut new, &mut bytes, seen, term, path, 1, &content);
                        if new.len() - start >= 2 || new.len() >= max_windows {
                            break;
                        }
                    }
                }
            }
        }
        Ok(new)
    }
}

pub(super) fn add_window(
    out: &mut Vec<Retrieved>,
    bytes: &mut usize,
    seen: &[Retrieved],
    term: &str,
    path: &str,
    first: u32,
    content: &str,
) {
    if !content.contains(term) {
        return;
    }
    if content.len() as u64 > indexer::MAX_FILE_BYTES {
        let count = out.len();
        for (line, window) in indexer::matching_windows(content, term) {
            add_window(out, bytes, seen, term, path, first + (line - 1), window);
            if out.len() > count {
                break;
            }
        }
        return;
    }
    let lines: Vec<_> = content.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if !line.contains(term) {
            continue;
        }
        let number = first + i as u32;
        if seen
            .iter()
            .chain(out.iter())
            .any(|s| s.path == path && (s.start_line..=s.end_line).contains(&number))
        {
            continue;
        }
        let start = i.saturating_sub(8);
        let end = (i + 10).min(lines.len());
        let cost = path.len() + 128 + lines[start..end].iter().map(|s| s.len() + 1).sum::<usize>();
        if cost > *bytes {
            continue;
        }
        *bytes -= cost;
        out.push(Retrieved {
            path: path.to_owned(),
            start_line: first + start as u32,
            end_line: first + end as u32 - 1,
            content: lines[start..end].join("\n"),
        });
        break;
    }
}

pub(super) fn retry_sources(
    seen: &[Retrieved],
    anchor: &Location,
    mut fresh: Vec<Retrieved>,
    cited: &[usize],
) -> Vec<Retrieved> {
    if fresh.is_empty() {
        return fresh;
    }
    // The first pair must survive any subsequent token-window reduction.
    let at_site = |s: &Retrieved| {
        s.path == anchor.path && s.start_line <= anchor.end_line && anchor.start_line <= s.end_line
    };
    if let Some(site) = seen.iter().find(|s| at_site(s)) {
        fresh.insert(0, site.clone());
    } else if let Some(index) = fresh.iter().position(at_site) {
        fresh.swap(0, index);
    }
    for s in cited.iter().filter_map(|&i| seen.get(i)).take(super::MAX_CITATIONS) {
        if !super::covers(&fresh, s) {
            fresh.push(s.clone());
        }
    }
    // An insufficient verdict may have no citations. Keep prior steps of
    // the same path when adding a missing link, even for partial overlaps.
    let mut remaining =
        32_000usize.saturating_sub(fresh.iter().map(|s| s.content.len()).sum::<usize>());
    for source in seen {
        if source.content.len() <= remaining && !super::covers(&fresh, source) {
            remaining -= source.content.len();
            fresh.push(source.clone());
        }
    }
    super::compact_sources(&fresh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_missing_literal_from_pinned_tree_and_honors_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "fixture command failed: {args:?}");
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet"]);
        for path in ["gate with spaces.rb", "excluded.rs", ".env"] {
            std::fs::write(
                dir.path().join(path),
                "inspect()\nreturn LIMIT_MISSING\nfinish()\n",
            )
            .unwrap();
        }
        git(&["add", "--", "gate with spaces.rb", "excluded.rs", ".env"]);
        let sha = git(&["write-tree"]);
        std::fs::write(
            dir.path().join("gate with spaces.rb"),
            "working copy changed",
        )
        .unwrap();
        let ignore = crate::ignore::IgnorePolicy::parse(b"excluded.rs\n").unwrap();
        let head = PinnedHead {
            dir: dir.path(),
            token: "",
            policy: Some(&ignore),
        };
        let config = RetrievalConfig::default();
        let lookup = Lookup::default();
        let terms = [
            "LIMIT_MISSING".to_owned(),
            "no matching evidence".to_owned(),
        ];
        let hits = lookup
            .search(&terms, &[], &[], Some(&head), &sha, &config)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            (&*hits[0].path, hits[0].start_line, hits[0].end_line),
            ("gate with spaces.rb", 1, 3)
        );
        assert!(hits[0].content.contains("return LIMIT_MISSING"));
        let repeated = lookup
            .search(&terms, &hits, &[], Some(&head), &sha, &config)
            .await
            .unwrap();
        assert!(repeated.is_empty());
    }

    #[tokio::test]
    async fn partial_clone_keeps_local_hits_without_fetching_missing_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let r = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(r.status.success(), "fixture command failed: {args:?}");
            r.stdout
        };
        git(&["init", "--quiet"]);
        git(&["config", "uploadpack.allowFilter", "true"]);
        std::fs::write(dir.path().join("cached.rs"), "local_hit").unwrap();
        std::fs::write(dir.path().join("remote.rs"), "remote_hit").unwrap();
        git(&["add", "cached.rs", "remote.rs"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ]);
        git(&[
            "clone",
            "-q",
            "--no-local",
            "--filter=blob:none",
            "--no-checkout",
            ".",
            "partial",
        ]);
        git(&["-C", "partial", "cat-file", "blob", "HEAD:cached.rs"]);
        let sha = String::from_utf8(git(&["rev-parse", "HEAD"])).unwrap();
        let repo = dir.path().join("partial");
        let head = PinnedHead {
            dir: &repo,
            token: "",
            policy: None,
        };
        let lookup = Lookup::default();
        let hits = lookup
            .search(
                &["local_hit".into(), "remote_hit".into()],
                &[],
                &[],
                Some(&head),
                sha.trim(),
                &RetrievalConfig::default(),
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "cached.rs");
        assert!(lookup.partial());
        let inventory = git(&[
            "-C",
            "partial",
            "rev-list",
            "--objects",
            "--missing=print",
            "HEAD",
        ]);
        assert!(inventory
            .split(|b| *b == b'\n')
            .any(|line| line.starts_with(b"?")));
    }

    #[test]
    fn document_references_require_a_unique_file_in_the_tree() {
        let docs = [Retrieved {
            path: "guide.md".into(),
            start_line: 1,
            end_line: 1,
            content: "See `action.rs`, `lib/update.py` and `missing.ts`".into(),
        }];
        let paths = [
            "lib/action.rs",
            "cli/action.rs",
            "lib/update.py",
            "src/update.py",
        ];
        assert_eq!(
            referenced_paths(&docs, paths.into_iter().map(String::from)),
            ["lib/update.py"]
        );
    }

    #[test]
    fn missing_fact_queries_are_bounded_and_prefer_new_implementation_over_mentions() {
        assert_eq!(evidence_query("  \n", &[]), None);
        let query = evidence_query(&"ş".repeat(220), &[]).unwrap();
        assert_eq!(query.len(), 320);
        assert_eq!(
            evidence_query("Who handles\nupdate?", &["applyPatch".into()]).unwrap(),
            "Who handles update? applyPatch"
        );
        let source = |path: &str| Retrieved {
            path: path.into(),
            start_line: 1,
            end_line: 1,
            content: "update()".into(),
        };
        let mut cfg = RetrievalConfig {
            max_files: 1,
            content_bytes: 512,
            ..Default::default()
        };
        let choose = |cfg: &RetrievalConfig| {
            merge_evidence(
                vec![source("form.ts"), source("handler.rs")],
                vec![source("guide.md")],
                &[source("form.ts")],
                cfg,
            )
        };
        let hits = choose(&cfg);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "handler.rs");
        cfg.content_bytes = 12;
        assert!(choose(&cfg).is_empty());
    }

    #[test]
    fn retry_keeps_the_changed_site_and_new_evidence_first() {
        let source = |path: &str| Retrieved {
            path: path.into(),
            start_line: 1,
            end_line: 1,
            content: "source".into(),
        };
        let seen = [source("caller.js"), source("saved.go")];
        let site = Location {
            path: seen[0].path.clone(),
            start_line: 1,
            end_line: 1,
        };
        assert!(retry_sources(&seen, &site, vec![], &[0, 1]).is_empty());
        assert_eq!(retry_sources(&seen, &site, vec![source("guard.rb")], &[]).len(), 3);
        let retry = retry_sources(&seen, &site, vec![source("guard.rb")], &[0, 1, usize::MAX]);
        assert_eq!(
            retry.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            ["caller.js", "guard.rb", "saved.go"]
        );
    }
}
