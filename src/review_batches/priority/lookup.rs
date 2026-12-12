//! Bounded literal searches for discovery hints and unresolved evidence.
use super::{Location, PinnedHead, Retrieved};
use crate::{config::RetrievalConfig, error::Result, retrieval::indexer};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, OnceCell};

#[derive(Default)]
pub(in crate::review_batches) struct Lookup {
    paths: OnceCell<Vec<String>>,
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
    pub(in crate::review_batches) async fn paths_for(
        &self,
        head: &PinnedHead<'_>,
        sha: &str,
        term: &str,
    ) -> Result<Arc<OnceCell<Vec<String>>>> {
        let hits = self
            .hits
            .lock()
            .await
            .entry(term.to_owned())
            .or_default()
            .clone();
        hits.get_or_try_init(|| async {
            let allowed = self
                .paths
                .get_or_try_init(|| async {
                    Ok::<_, crate::error::EngineError>(
                        indexer::list_blobs(head.dir, sha, head.token)
                            .await?
                            .into_iter()
                            .map(|(path, _)| path)
                            .filter(|p| {
                                indexer::eligible(p)
                                    && !head.policy.is_some_and(|policy| policy.excluded(p))
                            })
                            .collect::<Vec<_>>(),
                    )
                })
                .await?;
            let mut found = Vec::new();
            let mut paths = allowed.iter().peekable();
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
                        })
                        .take(24 - found.len()),
                );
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
                        indexer::read_blob(head.dir, sha, path, head.token).await?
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

fn add_window(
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
    for s in cited.iter().filter_map(|&i| seen.get(i)).take(12) {
        if !super::covers(&fresh, s) {
            fresh.push(s.clone());
        }
    }
    fresh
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
        let retry = retry_sources(&seen, &site, vec![source("guard.rb")], &[0, 1, usize::MAX]);
        assert_eq!(
            retry.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            ["caller.js", "guard.rb", "saved.go"]
        );
    }
}
