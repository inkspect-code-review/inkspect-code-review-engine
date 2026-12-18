//! One read-only request from the first verifier turn. Paths always refer
//! to the filtered head. The model cannot supply reference text or URLs.
use super::{lookup, PinnedHead, Retrieved};
use crate::retrieval::indexer;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    ReadSource { path: String, term: String },
    LookupContract { library: String, symbol: String },
}

fn short(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 128
        && !s.chars().any(char::is_control)
        && !indexer::contains_secret(s)
}

fn valid_path(path: &str) -> bool {
    path.len() <= 512
        && !path.contains([':', '\\'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|s| !matches!(s, "" | "." | ".."))
        && indexer::candidate(path)
}

impl Request {
    // Only source excerpts can support a verdict. These are search hints.
    pub fn add_terms(&self, terms: &mut Vec<String>) {
        if let Self::LookupContract { library, symbol } = self {
            for term in [symbol, library] {
                if short(term) && terms.len() < 4 && !terms.contains(term) {
                    terms.push(term.clone());
                }
            }
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::ReadSource { .. } => "read_source",
            Self::LookupContract { .. } => "lookup_contract",
        }
    }

    pub async fn read_source(
        &self,
        seen: &[Retrieved],
        pool: &[Retrieved],
        head: Option<&PinnedHead<'_>>,
        sha: &str,
        budget: usize,
    ) -> Option<Retrieved> {
        let Self::ReadSource { path, term } = self else {
            return None;
        };
        if !valid_path(path)
            || !short(term)
            || head.is_some_and(|h| h.policy.is_some_and(|p| p.excluded(path)))
        {
            return None;
        }
        let mut bytes = budget.min(4800);
        let mut out = vec![];
        for s in pool.iter().filter(|s| s.path == *path) {
            lookup::add_window(
                &mut out,
                &mut bytes,
                seen,
                term,
                path,
                s.start_line,
                &s.content,
            );
            if let Some(hit) = out.pop() {
                return Some(hit);
            }
        }
        let head = head?;
        let content = indexer::review_blob(head.dir, sha, path, head.token)
            .await
            .ok()??;
        lookup::add_window(&mut out, &mut bytes, seen, term, path, 1, &content);
        out.pop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snippet(path: &str, content: &str) -> Retrieved {
        Retrieved {
            path: path.into(),
            content: content.into(),
            start_line: 5,
            end_line: 4 + content.lines().count() as u32,
        }
    }

    #[test]
    fn contract_hints_are_bounded_and_deduplicated() {
        let tool = Request::LookupContract {
            library: "fixture".into(),
            symbol: "decode".into(),
        };
        let mut terms = vec!["decode".into(), "parse".into()];
        tool.add_terms(&mut terms);
        assert_eq!(terms, ["decode", "parse", "fixture"]);
        terms.push("extra".into());
        Request::LookupContract {
            library: "other".into(),
            symbol: "apply".into(),
        }
        .add_terms(&mut terms);
        assert_eq!(terms.len(), 4);
    }

    #[tokio::test]
    async fn agent_reads_only_fresh_filtered_source() {
        assert!(serde_json::from_value::<Request>(json!({"tool":"lookup_contract","library":"x","symbol":"f","url":"https://example.invalid"})).is_err());
        for path in [
            "../sample.rs",
            "/absolute.rs",
            "file:read.rs",
            ".env",
            "path/../test.js",
            "ignored.rs",
        ] {
            let term = "guard";
            let policy = crate::ignore::IgnorePolicy::parse(b"ignored.rs\n").unwrap();
            let head = PinnedHead {
                dir: std::path::Path::new("."),
                token: "",
                policy: Some(&policy),
            };
            let tool = Request::ReadSource {
                path: path.into(),
                term: term.into(),
            };
            assert!(tool
                .read_source(&[], &[snippet(path, term)], Some(&head), "", 4800)
                .await
                .is_none());
        }
        let source = [snippet("safe.rs", "guard()")];
        let tool = Request::ReadSource {
            path: "safe.rs".into(),
            term: "guard".into(),
        };
        assert!(tool
            .read_source(&source, &source, None, "", 4800)
            .await
            .is_none());
    }
}
