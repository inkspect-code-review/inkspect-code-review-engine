use super::*;

/// Compare both entire trees, including for follow-up reviews whose review
/// scope only covers the latest push. No rename detection or blob downloads.
pub(super) async fn changes(
    repo: &Path,
    base: &str,
    head: &str,
    token: &str,
    saved: &SnapshotFiles,
    ignore: Option<&IgnorePolicy>,
) -> Result<(Vec<(String, String)>, SnapshotFiles)> {
    let raw = crate::git::index_git(
        repo,
        &[
            "diff-tree",
            "-r",
            "--raw",
            "--no-commit-id",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "-z",
            base,
            head,
            "--",
        ],
        token,
    )
    .await?;
    apply(&raw, saved, ignore)
}

fn apply(
    raw: &[u8],
    saved: &SnapshotFiles,
    ignore: Option<&IgnorePolicy>,
) -> Result<(Vec<(String, String)>, SnapshotFiles)> {
    let mut inherited = saved.clone();
    inherited.retain(|path, _| candidate(path) && !ignore.is_some_and(|p| p.excluded(path)));
    let mut changed = Vec::new();
    let invalid = || err(Code::Source, "invalid index tree delta");
    if raw.is_empty() {
        return Ok((changed, inherited));
    }
    let mut fields = raw
        .strip_suffix(&[0])
        .ok_or_else(invalid)?
        .split(|b| *b == 0);
    while let Some(header) = fields.next() {
        let meta = std::str::from_utf8(header)
            .map_err(|_| invalid())?
            .strip_prefix(':')
            .ok_or_else(invalid)?;
        let mut parts = meta.split(' ');
        let (Some(_), Some(mode), Some(_), Some(blob), Some("A" | "M" | "D" | "T"), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(invalid());
        };
        if !matches!(blob.len(), 40 | 64) || !blob.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let name = fields
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        // Match list_blobs: non-UTF-8 paths, symlinks and submodules have no membership.
        let Ok(path) = std::str::from_utf8(name) else {
            continue;
        };
        inherited.remove(path);
        if matches!(mode, "100644" | "100755") {
            changed.push((path.to_owned(), blob.to_owned()));
        }
    }
    Ok((changed, inherited))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_renamed_ignored_and_non_regular_paths_are_removed_from_this_pr_only() {
        let saved: SnapshotFiles = [
            "stay.rs",
            "old.rs",
            "delete.rs",
            "link.rs",
            "private.rs",
            "edit.rs",
        ]
        .into_iter()
        .map(|name| (name.into(), IndexedFile::default()))
        .collect();
        let ignore = IgnorePolicy::parse(b"private.rs\n").unwrap();
        let mut raw = String::new();
        for (path, mode, kind) in [
            ("old.rs", "000000", "D"),
            ("new name.rs", "100644", "A"),
            ("delete.rs", "000000", "D"),
            ("link.rs", "120000", "T"),
            ("edit.rs", "100755", "M"),
        ] {
            raw.push_str(&format!(
                ":100644 {mode} {} {} {kind}\0{path}\0",
                "a".repeat(40),
                "b".repeat(40)
            ));
        }
        let (changes, reused) = apply(raw.as_bytes(), &saved, Some(&ignore)).unwrap();
        assert_eq!(
            changes,
            vec![
                ("new name.rs".into(), "b".repeat(40)),
                ("edit.rs".into(), "b".repeat(40))
            ]
        );
        assert_eq!(reused.keys().collect::<Vec<_>>(), ["stay.rs"]);
        assert_eq!(saved.len(), 6);
        assert!(apply(&raw.as_bytes()[..raw.len() - 1], &saved, None).is_err());
        assert!(apply(b":bad\0name.rs\0", &saved, None).is_err());
    }

    #[test]
    fn delta_requires_matching_repository_schema_revision_and_file_map() {
        let schema = Schema::cohere(1024);
        let base = SourceRevision {
            tenant_id: "tenant".into(),
            revision_id: "base".into(),
            ..Default::default()
        };
        let mut manifest = Manifest {
            revision: Some(base.clone()),
            snapshot: snapshot_id(&base, &schema),
            files: Some(SnapshotFiles::new()),
        };
        let mut target = SourceRevision {
            revision_id: "head".into(),
            ..base
        };
        assert!(review_base(Some(&manifest), &target, &schema, "base").is_some());
        assert!(review_base(Some(&manifest), &target, &schema, "other").is_none());
        assert!(review_base(Some(&manifest), &target, &Schema::cohere(512), "base").is_none());
        target.tenant_id = "other".into();
        assert!(review_base(Some(&manifest), &target, &schema, "base").is_none());
        target.tenant_id = "tenant".into();
        manifest.files = None;
        assert!(review_base(Some(&manifest), &target, &schema, "base").is_none());
    }
}
