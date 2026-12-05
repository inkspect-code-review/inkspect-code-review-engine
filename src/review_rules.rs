//! Review criteria from regular files at the verified PR comparison base.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Code, Result, err};
use crate::git::{ChangedFile, index_git};
use crate::ignore::IgnorePolicy;

#[derive(Clone, Debug, Default)]
pub struct Rules(BTreeMap<String, String>);

#[derive(Debug, Deserialize)]
pub struct RuleCitation {
    pub path: String,
    pub line: u32,
    pub quote: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuleSource {
    pub path: String,
    pub line: u32,
    pub owner: String,
    pub repo: String,
    pub revision: String,
}

fn candidates(path: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once("REVIEW.md".to_owned()).chain(
        path.match_indices('/')
            .map(|(i, _)| format!("{}/REVIEW.md", &path[..i])),
    )
}

impl Rules {
    pub async fn load(
        dir: &Path,
        revision: &str,
        token: &str,
        files: &[ChangedFile],
        ignore: Option<&IgnorePolicy>,
    ) -> Result<Self> {
        let paths: BTreeSet<_> = files
            .iter()
            .flat_map(|f| candidates(&f.path))
            .filter(|path| !ignore.is_some_and(|policy| policy.excluded(path)))
            .collect();
        let paths: Vec<_> = paths.into_iter().collect();
        let mut docs = BTreeMap::new();
        let mut total = 0;
        for group in paths.chunks(32) {
            let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", revision, "--"];
            args.extend(group.iter().map(String::as_str));
            let listing = index_git(dir, &args, token).await?;
            for entry in listing.split(|b| *b == 0).filter(|s| !s.is_empty()) {
                let Some((meta, path)) = std::str::from_utf8(entry)
                    .ok()
                    .and_then(|s| s.split_once('\t'))
                else {
                    continue;
                };
                let mut fields = meta.split(' ');
                if !matches!(fields.next(), Some("100644" | "100755"))
                    || fields.next() != Some("blob")
                {
                    continue;
                }
                let Some(oid) = fields.next() else { continue };
                let size = index_git(dir, &["cat-file", "-s", oid], token).await?;
                let size = std::str::from_utf8(&size)
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .ok_or_else(|| err(Code::Source, "invalid REVIEW.md blob size"))?;
                if size > 64 * 1024 || total + size > 2 * 1024 * 1024 {
                    return Err(err(
                        Code::Source,
                        "REVIEW.md exceeds the review guidance size limit",
                    ));
                }
                total += size;
                let bytes = index_git(dir, &["cat-file", "blob", oid], token).await?;
                let content = String::from_utf8(bytes)
                    .map_err(|_| err(Code::Source, "REVIEW.md must be UTF-8"))?;
                if !content.trim().is_empty() {
                    docs.insert(path.to_owned(), content);
                }
            }
        }
        Ok(Self(docs))
    }

    pub fn paths_for<'a>(&'a self, changed: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        candidates(changed)
            .filter_map(|path| self.0.get_key_value(&path).map(|(key, _)| key.as_str()))
    }

    pub fn select(&self, files: &[ChangedFile]) -> BTreeMap<&str, Vec<&str>> {
        let mut docs = BTreeMap::new();
        if !self.0.is_empty() {
            for file in files {
                for path in candidates(&file.path) {
                    if let Some((path, text)) = self.0.get_key_value(&path) {
                        docs.entry(path.as_str())
                            .or_insert_with(|| text.lines().collect());
                    }
                }
            }
        }
        docs
    }

    pub fn verify(
        &self,
        changed: &str,
        citation: &RuleCitation,
        job: &crate::config::ReviewJob,
    ) -> Option<RuleSource> {
        let line = citation.line.checked_sub(1)? as usize;
        let text = self.0.get(&citation.path)?.lines().nth(line)?.trim();
        if text.is_empty()
            || text != citation.quote.trim()
            || !candidates(changed).any(|p| p == citation.path)
        {
            return None;
        }
        Some(RuleSource {
            path: citation.path.clone(),
            line: citation.line,
            owner: job.owner.clone(),
            repo: job.repo.clone(),
            revision: job.base_sha.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::ReviewJob,
        git::{DiffSummary, LineEdit},
        prompts,
    };
    use serde_json::{Value, json};

    #[tokio::test]
    async fn review_uses_base_rules_and_keeps_workspace_context_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{:?}", args);
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        let empty_tree = git(&["write-tree"]);
        for dir in ["ödemeler (EU)", "web", "ignored", "linked"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        for (path, body) in [
            ("REVIEW.md", "General"),
            (
                "ödemeler (EU)/REVIEW.md",
                "# Payments\r\n\r\nRequire an idempotency key.",
            ),
            ("web/REVIEW.md", "Browser rule"),
            ("ignored/REVIEW.md", "Ignored rule"),
        ] {
            std::fs::write(root.join(path), body).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("../REVIEW.md", root.join("linked/REVIEW.md")).unwrap();
        git(&["add", "."]);
        let base = git(&["write-tree"]);
        let mut job: ReviewJob =
            serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        job.base_sha = base;
        job.workspace_knowledge
            .push(crate::config::KnowledgePassage {
                always_include: false,
                title: "Policy".into(),
                content: "Workspace rule".into(),
            });
        let file = |path: &str| ChangedFile {
            path: path.into(),
            base_path: path.into(),
            kind: "modified".into(),
            edits: vec![LineEdit {
                base_start: 1,
                base_lines: 1,
                target_start: 1,
                target_lines: 1,
            }],
            unknown: false,
            hunk_text: "@@ -1 +1 @@\n-old\n+new".into(),
            excerpt: String::new(),
        };
        let payment = file("ödemeler (EU)/refund.rs");
        let web = file("web/app.rs");
        let files = vec![
            payment.clone(),
            web.clone(),
            file("ignored/a"),
            file("linked/a"),
        ];
        job.review_rules = Rules::load(root, &empty_tree, "", &files, None)
            .await
            .unwrap();
        let message = |job: &ReviewJob, files: &[ChangedFile]| -> Value {
            let msg = prompts::user_message_with_links(
                "boundary",
                "",
                "",
                files,
                files,
                &[],
                &json!([]),
                &[],
                None,
                None,
                Some(job),
            );
            serde_json::from_str(msg.lines().nth(1).unwrap()).unwrap()
        };
        assert!(
            message(&job, &files)
                .get("untrusted_review_rules")
                .is_none()
        );
        let knowledge = json!([{"title":"Policy","content":"Workspace rule"}]);
        assert_eq!(
            message(&job, &files)["untrusted_workspace_knowledge"],
            knowledge
        );
        std::fs::write(root.join("ödemeler (EU)/REVIEW.md"), "New rule").unwrap();
        std::fs::write(root.join("ödemeler (EU)/refund.rs"), "new").unwrap();
        git(&["add", "."]);
        let head = git(&["write-tree"]);
        let (actual, _) = crate::git::scoped_diff(root, &job.base_sha, &head, "", None, None)
            .await
            .unwrap();
        assert!(actual.files.iter().any(|f| f.path == payment.path));
        let ignore = IgnorePolicy::parse(b"ignored/REVIEW.md").unwrap();
        job.review_rules = Rules::load(root, &job.base_sha, "", &files, Some(&ignore))
            .await
            .unwrap();
        let payload = message(&job, &files);
        assert!(
            payload["untrusted_review_rules"]
                .get("linked/REVIEW.md")
                .is_none()
        );
        assert_eq!(payload["untrusted_workspace_knowledge"], knowledge);
        assert_eq!(
            payload["untrusted_changed_source"][0]["review_rule_paths"],
            json!(["REVIEW.md", "ödemeler (EU)/REVIEW.md"])
        );
        assert_eq!(
            payload["untrusted_changed_source"][1]["review_rule_paths"],
            json!(["REVIEW.md", "web/REVIEW.md"])
        );
        assert!(
            payload["untrusted_review_rules"]
                .get("ignored/REVIEW.md")
                .is_none()
        );
        assert!(
            message(&job, &[web.clone()])["untrusted_review_rules"]
                .get("ödemeler (EU)/REVIEW.md")
                .is_none()
        );
        let citation = json!({"path":"ödemeler (EU)/REVIEW.md","line":3,"quote":"Require an idempotency key."});
        let diff = DiffSummary { files };
        for (changed, reference, expected) in [
            (&payment, citation.clone(), true),
            (&web, citation.clone(), false),
            (
                &payment,
                json!({"path":"ödemeler (EU)/REVIEW.md","line":4,"quote":"Require an idempotency key."}),
                false,
            ),
            (
                &payment,
                json!({"path":"ödemeler (EU)/REVIEW.md","line":3,"quote":"New rule"}),
                false,
            ),
            (&payment, Value::Null, false),
        ] {
            let raw = crate::model::parse_review(&json!({"summary":"Review","decision":"needs_changes","findings":[{
                "title":"Check","severity":"P2","reason":"Changed code violates criterion","suggestion":"Fix it",
                "verification":"Check the code","path":changed.path,"start_line":1,"end_line":1,"rule_source":reference
            }]}).to_string()).unwrap();
            let target = job.target_revision();
            let mut report = crate::review::build_report(
                "test",
                &target,
                &target,
                "test",
                "test",
                &diff,
                raw,
                Some(&job),
            );
            crate::render::attach(&mut report);
            let finding = &report.findings[0];
            let output = report.presentation.as_ref().unwrap();
            let link = format!(
                "https://github.com/YOUR_ORG/YOUR_REPO/blob/{}/%C3%B6demeler%20%28EU%29/REVIEW.md#L3",
                job.base_sha
            );
            assert_eq!(finding.rule_source.is_some(), expected);
            assert_eq!(
                output.github_findings[&finding.id].contains(&link),
                expected
            );
            assert_eq!(output.github_summary.contains(&link), expected);
            assert!(!output.github_summary.contains("Workspace rule"));
        }
    }
}
