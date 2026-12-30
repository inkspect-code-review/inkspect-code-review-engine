//! Fetch eligible pinned objects in bounded windows. A local size check precedes
//! every body read, including for objects just fetched from a promisor.
use super::*;
use crate::git::index_batch;
use std::collections::{BTreeSet, HashMap};

pub(super) use crate::git::INDEX_BATCH_LIMIT as WINDOW;

pub(super) struct Entry<'a> {
    pub path: String,
    pub blob: String,
    pub eligible: bool,
    pub cached: Option<&'a IndexedFile>,
}

impl Entry<'_> {
    pub fn needed(&self) -> Option<&str> {
        (self.eligible && self.cached.is_none()).then_some(self.blob.as_str())
    }
}

fn invalid() -> crate::error::EngineError {
    err(Code::Source, "invalid indexing blob response")
}

async fn sizes(repo: &Path, ids: &[&str]) -> Result<HashMap<String, u64>> {
    let output = index_batch(repo, &["cat-file", "--batch-check"], ids, "").await?;
    let mut lines = std::str::from_utf8(&output).map_err(|_| invalid())?.lines();
    let mut sizes = HashMap::new();
    for &id in ids {
        let mut fields = lines.next().ok_or_else(invalid)?.split_whitespace();
        if fields.next() != Some(id) {
            return Err(invalid());
        }
        match (fields.next(), fields.next(), fields.next()) {
            (Some("blob"), Some(n), None) => {
                sizes.insert(id.to_owned(), n.parse().map_err(|_| invalid())?);
            }
            _ => return Err(invalid()),
        }
    }
    if lines.next().is_some() {
        return Err(invalid());
    }
    Ok(sizes)
}

pub(super) async fn prepare(
    repo: &Path,
    objects: BTreeSet<&str>,
    promisor: bool,
    token: &str,
) -> Result<HashMap<String, u64>> {
    if objects.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<_> = objects.into_iter().collect();
    // Git skips the transfer for an entirely local window. Do not probe
    // missing objects with cat-file first: on Git 2.39 that can trigger
    // one lazy fetch per object or fail when lazy fetching is disabled.
    if promisor {
        index_batch(
            repo,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--recurse-submodules=no",
                "--filter=blob:none",
                "--stdin",
                "origin",
            ],
            &ids,
            token,
        )
        .await?;
    }
    sizes(repo, &ids).await
}

// Limit the sum of requested bytes. Larger files get a reader to themselves.
pub(super) fn groups<'a, 'b>(
    mut entries: &'a [Entry<'b>],
    sizes: &HashMap<String, u64>,
) -> Vec<&'a [Entry<'b>]> {
    let mut groups = Vec::new();
    while !entries.is_empty() {
        let mut bytes = 0;
        let mut n = 0;
        for entry in entries.iter().take(4) {
            let size = entry.needed().map_or(0, |id| sizes[id]);
            if n > 0 && bytes + size > 4 * MAX_FILE_BYTES {
                break;
            }
            bytes += size;
            n += 1;
        }
        groups.push(&entries[..n]);
        entries = &entries[n..];
    }
    groups
}

// Read small groups concurrently while keeping the maximum resident body
// bytes independent of the number of files in the tree.
pub(super) async fn read(
    repo: &Path,
    ids: &[&str],
    sizes: &HashMap<String, u64>,
) -> Result<HashMap<String, String>> {
    let mut contents = HashMap::new();
    if ids.is_empty() {
        return Ok(contents);
    }
    let raw = index_batch(repo, &["cat-file", "--batch"], ids, "").await?;
    let mut rest = raw.as_slice();
    for &id in ids {
        let size = sizes[id] as usize;
        let header = format!("{id} blob {size}\n");
        rest = rest.strip_prefix(header.as_bytes()).ok_or_else(invalid)?;
        let (body, tail) = rest.split_at_checked(size).ok_or_else(invalid)?;
        rest = tail.strip_prefix(b"\n").ok_or_else(invalid)?;
        if let Ok(text) = std::str::from_utf8(body) {
            if !text.contains('\0') && !contains_secret(text) {
                contents.insert(id.to_owned(), text.to_owned());
            }
        }
    }
    if !rest.is_empty() {
        return Err(invalid());
    }
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[tokio::test]
    async fn old_size_skips_are_rechecked_in_full_scans_and_unchanged_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let init = Command::new("git")
            .current_dir(dir.path())
            .args(["init", "--quiet", "--bare"])
            .status()
            .unwrap();
        assert!(init.success());
        let mut source = "x".repeat(127) + "\n";
        source = source.repeat(MAX_INDEX_BYTES as usize / source.len());
        assert_eq!(source.len() as u64, MAX_INDEX_BYTES);
        let mut git = Command::new("git")
            .current_dir(dir.path())
            .args(["hash-object", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        git.stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .unwrap();
        let result = git.wait_with_output().unwrap();
        assert!(result.status.success());
        let oid = String::from_utf8(result.stdout).unwrap().trim().to_owned();
        // Auxiliary reads (e.g. summaries and edits) retain their smaller cap.
        assert!(read_pinned_blob(dir.path(), &oid, "")
            .await
            .unwrap()
            .is_none());
        let old: IndexedFile = serde_json::from_value(serde_json::json!({
            "blob":oid,"text":false,"input_bytes":0,"points":{}
        }))
        .unwrap();
        let path = "source.py".to_owned();
        let prior = Manifest {
            files: Some([(path.clone(), old)].into()),
            ..Default::default()
        };
        for delta in [false, true] {
            let (changed, inherited) = if delta {
                (vec![], prior.files.clone().unwrap())
            } else {
                (vec![(path.clone(), oid.clone())], SnapshotFiles::new())
            };
            let mut progress = IndexProgress::default();
            let (store, files) = collect_files(
                dir.path(),
                changed,
                inherited,
                "",
                None,
                &mut progress,
                0,
                Some(&prior),
                4,
            )
            .await
            .unwrap();
            assert!(files[&path].text && files[&path].input_bytes >= source.len());
            assert_eq!(progress.scan.processed, 1);
            assert!(progress.chunks > 0);
            let last = store.records().unwrap().last().unwrap().unwrap();
            assert_eq!(last.end_line, 65536);
        }
    }

    #[tokio::test]
    async fn windows_preserve_filters_and_skip_cached_or_ignored_objects_before_io() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str], data: &[u8]| {
            let mut child = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(data).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet", "--bare"], b"");
        let blob = |data: &[u8]| git(&["hash-object", "-w", "--stdin"], data);
        let id = blob(b"first line\nwithout final newline");
        let mut tree: Vec<_> = (0..WINDOW + 1)
            .map(|i| (format!("f{i}.rs"), id.clone()))
            .collect();
        let missing = "a".repeat(40);
        tree.extend([
            ("ignored.rs".into(), missing.clone()),
            ("vendor/foo.rs".into(), missing.clone()),
            ("cached.rs".into(), missing.clone()),
            ("binary.rs".into(), blob(b"x\0y")),
            ("bad.rs".into(), blob(&[255])),
            ("token.rs".into(), blob(b"github_pat_fixture")),
            (
                "large.rs".into(),
                blob(&vec![b'a'; MAX_INDEX_BYTES as usize + 1]),
            ),
        ]);
        let policy = IgnorePolicy::parse(b"ignored.rs\n").unwrap();
        let cached = IndexedFile {
            blob: missing,
            text: true,
            input_bytes: 12,
            checked_limit: 0,
            points: [("key".into(), "point".into())].into(),
        };
        let prior = Manifest {
            files: Some([("cached.rs".into(), cached)].into()),
            ..Default::default()
        };
        let mut progress = IndexProgress::default();
        let (store, files) = collect_files(
            dir.path(),
            tree,
            SnapshotFiles::new(),
            "",
            Some(&policy),
            &mut progress,
            0,
            Some(&prior),
            4,
        )
        .await
        .unwrap();
        assert_eq!(
            (progress.scan.processed, progress.reused, progress.chunks),
            (WINDOW + 8, 1, WINDOW + 2)
        );
        assert_eq!(files.len(), WINDOW + 6);
        for name in ["binary.rs", "bad.rs", "token.rs", "large.rs"] {
            assert!(!files[name].text);
            assert!(reusable(&files[name]));
        }
        let chunks = store
            .records()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(chunks.len(), WINDOW + 1);
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.path, format!("f{i}.rs"));
        }
        assert!(
            index_batch(dir.path(), &["cat-file", "--batch"], &["--help"], "")
                .await
                .is_err()
        );
    }
}
