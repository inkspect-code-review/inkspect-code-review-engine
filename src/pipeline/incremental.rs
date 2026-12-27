//! Recover missing target coordinates from the already policy-filtered Git delta.
use crate::{
    config::FollowupScope,
    domain::Location,
    git::{self, ChangedFile, DiffSummary, parse_hunk_header},
    ignore::IgnorePolicy,
};

pub(super) async fn review_diff(
    repo_dir: &std::path::Path,
    base: &str,
    head: &str,
    token: &str,
    policy: Option<&IgnorePolicy>,
    source_bytes: Option<u64>,
    followup: &mut Option<FollowupScope>,
) -> crate::error::Result<(DiffSummary, usize)> {
    let incremental = followup.as_mut().filter(|scope| scope.incremental);
    let diff_base = incremental
        .as_ref()
        .map_or(base, |scope| &scope.previous_head);
    let (mut diff, mut excluded_files) =
        git::scoped_diff(repo_dir, diff_base, head, token, policy, source_bytes).await?;
    // Resolve omitted patches before adding historical excerpts. Otherwise an
    // old addition could incorrectly become eligible for a new finding.
    if let Some(scope) = incremental.filter(|s| !s.derive_ranges_for.is_empty()) {
        let paths = scope.derive_ranges_for.len();
        let recovered = source_bytes.is_some() && recover(scope, &diff, policy);
        crate::telemetry::record(
            serde_json::json!({"kind":"review.range_recovery","paths":paths,"recovered":recovered}),
        )?;
        if !recovered {
            *followup = None;
            (diff, excluded_files) =
                git::scoped_diff(repo_dir, base, head, token, policy, source_bytes).await?;
        }
    }
    Ok((diff, excluded_files))
}

fn recover(scope: &mut FollowupScope, delta: &DiffSummary, policy: Option<&IgnorePolicy>) -> bool {
    for path in std::mem::take(&mut scope.derive_ranges_for) {
        if policy.is_some_and(|p| p.excluded(&path)) {
            continue;
        }
        let Some(file) = delta.files.iter().find(|f| f.path == path) else {
            return false;
        };
        // Keep binary files in the delta with their normal coverage treatment.
        if file.kind != "deleted"
            && !file.unknown
            && append_ranges(file, &mut scope.ranges).is_none()
        {
            return false;
        }
    }
    scope.valid()
}

// Hunk headers include context. Only runs of edits are new sites. For a pure
// deletion retain the adjacent target lines, as for a host-supplied range.
fn append_ranges(file: &ChangedFile, ranges: &mut Vec<Location>) -> Option<()> {
    let mut lines = file.hunk_text.lines().peekable();
    while let Some(header) = lines.next() {
        let Some(header) = header.strip_prefix("@@ ") else {
            continue;
        };
        let hunk = parse_hunk_header(header)?;
        let (mut old, mut new) = (hunk.base_lines, hunk.target_lines);
        let mut line = if new == 0 {
            hunk.target_start.checked_add(1)?
        } else {
            hunk.target_start
        };
        while old > 0 || new > 0 {
            if lines.peek()?.starts_with(' ') {
                old = old.checked_sub(1)?;
                new = new.checked_sub(1)?;
                line = line.checked_add(1)?;
                lines.next();
                continue;
            }
            if !lines.peek()?.starts_with(['-', '+']) {
                return None;
            }
            let start = line;
            while lines.peek().is_some_and(|s| s.starts_with('-')) {
                old = old.checked_sub(1)?;
                lines.next();
            }
            while lines.peek().is_some_and(|s| s.starts_with('+')) {
                new = new.checked_sub(1)?;
                line = line.checked_add(1)?;
                lines.next();
            }
            if ranges.len() >= 512 {
                return None;
            }
            let (start_line, end_line) = if line == start {
                (start.saturating_sub(1).max(1), start)
            } else {
                (start, line - 1)
            };
            ranges.push(Location {
                path: file.path.clone(),
                start_line,
                end_line,
            });
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command};

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out.stderr);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn tree(repo: &Path) -> String {
        git(repo, &["add", "-A"]);
        git(repo, &["write-tree"])
    }

    fn scope(previous: &str, paths: &[&str]) -> FollowupScope {
        serde_json::from_value(serde_json::json!({
            "incremental": true, "previous_head": previous, "derive_ranges_for": paths,
            "ranges": [{"path":"known","start_line":1,"end_line":1}]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn omitted_patches_use_the_pinned_delta_before_historical_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        let base = tree(repo);
        fs::write(repo.join("historical"), "old\n").unwrap();
        fs::write(repo.join("edited"), "a\n--b\nc\nd\ne\nf\n").unwrap();
        fs::write(repo.join("gone"), "removed\n").unwrap();
        let previous = tree(repo);
        fs::remove_file(repo.join("gone")).unwrap();
        fs::write(repo.join("edited"), "a\n++b\nb2\nc\nd\nf\n").unwrap();
        fs::write(repo.join("large"), "value\n".repeat(6000)).unwrap();
        fs::write(repo.join("known"), "change\n").unwrap();
        fs::write(repo.join("binary"), [0, 1, 2]).unwrap();
        fs::write(repo.join("ignored"), "hidden\n").unwrap();
        let head = tree(repo);
        let policy = IgnorePolicy::parse(b"ignored\n").unwrap();
        let mut followup = Some(scope(
            &previous,
            &["large", "edited", "gone", "binary", "ignored"],
        ));
        let (diff, excluded) = review_diff(
            repo,
            &base,
            &head,
            "",
            Some(&policy),
            Some(2_000_000),
            &mut followup,
        )
        .await
        .unwrap();
        assert_eq!(excluded, 1);
        assert!(
            !diff
                .files
                .iter()
                .any(|f| f.path == "historical" || f.path == "ignored")
        );
        assert!(diff.files.iter().any(|f| f.path == "binary" && f.unknown));
        let resolved = followup.unwrap();
        assert!(resolved.derive_ranges_for.is_empty());
        assert_eq!(
            resolved
                .ranges
                .iter()
                .map(|r| (r.path.as_str(), r.start_line, r.end_line))
                .collect::<Vec<_>>(),
            [
                ("known", 1, 1),
                ("large", 1, 6000),
                ("edited", 2, 3),
                ("edited", 5, 6)
            ]
        );
    }

    #[tokio::test]
    async fn unverified_or_oversized_ranges_restore_the_full_diff() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        let base = tree(repo);
        fs::write(repo.join("historical"), "old\n").unwrap();
        let previous = tree(repo);
        fs::write(repo.join("known"), "change\n").unwrap();
        fs::write(repo.join("extra"), "new\n").unwrap();
        let head = tree(repo);
        let complete = Some(2_000_000);
        for (path, budget, count) in [
            ("absent", complete, 1),
            ("extra", None, 1),
            ("extra", complete, 512),
        ] {
            let mut input = scope(&previous, &[path]);
            input.ranges.resize(count, input.ranges[0].clone());
            assert!(input.valid());
            let mut followup = Some(input);
            let (diff, _) = review_diff(repo, &base, &head, "", None, budget, &mut followup)
                .await
                .unwrap();
            assert!(followup.is_none());
            assert!(diff.files.iter().any(|f| f.path == "historical"));
        }
    }

    #[test]
    fn recovery_requires_bounded_paths_and_incremental_mode() {
        let mut input = scope(&"a".repeat(40), &["file"]);
        assert!(input.valid());
        input.incremental = false;
        assert!(!input.valid());
        input.incremental = true;
        input.derive_ranges_for = vec!["x".repeat(1025)];
        assert!(!input.valid());
        input.derive_ranges_for = vec!["x".into(); 513];
        assert!(!input.valid());
    }
}
