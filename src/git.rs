//! PR branch checkout and diff computation (step 2).
//!
//! Operates on the pinned bare clone produced by `crate::sandbox`. It computes
//! the change between the merge-base (`base_sha`) and head (`head_sha`) using
//! hardened, read-only git plumbing: no hooks, no network, no filters,
//! `--no-renames` disabled lazy fetch, literal pathspecs.
//!
//! Output is a structured `DiffSummary` of line-range edits (like the Go
//! engine's ChangeSet) plus, per changed file, a bounded hunk excerpt used both
//! as the model prompt context and to build RAG queries. No raw file bytes
//! leave this module except the diff hunks themselves.

use crate::error::{err, Code, Result};
use crate::ignore::IgnorePolicy;
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// A single edited line range on both sides. 1-based; a zero `*_lines` marks an
/// insertion/deletion point. Matches Go `domain.LineEdit`.
#[derive(Debug, Clone)]
pub struct LineEdit {
    pub base_start: u32,
    pub base_lines: u32,
    pub target_start: u32,
    pub target_lines: u32,
}

/// A changed file. Matches Go `domain.FileChange` plus a rendered hunk excerpt.
#[derive(Debug, Clone)]
pub struct ChangedFile {
    /// modified | added | deleted | renamed.
    pub kind: String,
    /// Target path (empty for deleted files).
    pub path: String,
    /// Base path (for renames/deletes).
    pub base_path: String,
    pub edits: Vec<LineEdit>,
    /// Whether the whole file counts as changed (binary/oversized fallback).
    pub unknown: bool,
    /// Bounded unified-diff hunk text for the prompt. Untrusted.
    pub hunk_text: String,
    /// Bounded excerpt of the changed+nearby lines, used to build RAG queries.
    pub excerpt: String,
}

#[derive(Debug, Clone)]
pub struct DiffSummary {
    pub files: Vec<ChangedFile>,
}

const MAX_FILE_HUNK_BYTES: usize = 64_000;
const MAX_DIFF_FILES: usize = 500;

/// Git for the indexer. Like the diff reader but permits https lazy-fetch of
/// missing blobs from the promisor remote (the clone is `blob:none`), using the
/// installation token from INKSPECT_GITHUB_READ_TOKEN via http.extraHeader.
/// Hooks, submodules and non-https protocols stay disabled. Indexing only ever
/// reads immutable objects of the pinned commit.
pub(crate) async fn index_git(repo_dir: &Path, args: &[&str], token: &str) -> Result<Vec<u8>> {
    index_git_args(repo_dir, args, token, None).await
}

/// `index_git` for arguments that need not be UTF-8, such as repository paths
/// passed as pathspecs.
async fn index_git_args<S>(repo_dir: &Path, args: &[S], token: &str, remaining: Option<u64>) -> Result<Vec<u8>>
where
    S: AsRef<OsStr>,
{
    run_index_git(repo_dir, args, token, remaining, None).await
}

pub(crate) const INDEX_BATCH_LIMIT: usize = 128;

/// Batch commands receive only validated, pinned object IDs on stdin. Disable
/// implicit lazy fetches so probing the local store never makes network calls.
pub(crate) async fn index_batch(repo: &Path, args: &[&str], ids: &[&str], token: &str) -> Result<Vec<u8>> {
    if ids.is_empty() || ids.len() > INDEX_BATCH_LIMIT || ids.iter().any(|id|
        !matches!(id.len(), 40 | 64) || !id.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(err(Code::Source, "invalid indexing object IDs"));
    }
    let input = ids.join("\n") + "\n";
    run_index_git(repo, args, token, None, Some(input.as_bytes())).await
}

async fn run_index_git<S: AsRef<OsStr>>(repo_dir: &Path, args: &[S], token: &str,
    remaining: Option<u64>, input: Option<&[u8]>) -> Result<Vec<u8>> {
    use base64::Engine;
    let mut cmd = tokio::process::Command::new("git");
    cmd.kill_on_drop(true);
    let routed = crate::prepared::route(repo_dir, args);
    cmd.arg("--no-pager")
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo_dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.quotePath=false",
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "submodule.recurse=false",
        ]);
    if let Some(ref mapped) = routed {
        cmd.args(mapped);
    } else {
        cmd.args(args);
    }
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .env("HOME", repo_dir)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https")
        .env("GIT_LFS_SKIP_SMUDGE", "1");

    // Supply the token for lazy blob fetches, scoped to github.com, via env
    // config only (never argv/disk), matching the clone path.
    if !token.is_empty() {
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{token}"));
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {auth}"));
    }

    let mut verbs = args.iter().map(AsRef::as_ref);
    let mut verb = verbs.next();
    if verb == Some(OsStr::new("--literal-pathspecs")) { verb = verbs.next(); }
    let operation = match verb.and_then(OsStr::to_str) {
        Some("diff") => "source.git_diff",
        Some("rev-list") => "source.git_rev_list",
        Some("grep") => "source.git_grep",
        Some("ls-tree") => "source.git_ls_tree",
        Some("cat-file") => "source.git_cat_file",
        Some("fetch") => "source.git_batch_fetch",
        _ => "source.git_read",
    };
    if input.is_some() || matches!(operation, "source.git_grep" | "source.git_rev_list") {
        // An optional verification lookup must not fetch a whole partial clone.
        cmd.env("GIT_NO_LAZY_FETCH", "1");
    }
    cmd.stdout(std::process::Stdio::piped());
    let mut bytes = crate::git_process::run_with_input(cmd, operation, remaining, input).await?;
    if routed.is_some() && operation == "source.git_grep" {
        crate::prepared::restore_grep_labels(repo_dir, &mut bytes);
    }
    Ok(bytes)
}

/// Compute the diff between base and head. Both commits/trees are present in
/// the partial clone; the changed-file blobs are lazy-fetched from the promisor
/// remote via `index_git` (token-scoped https), since the clone omits blobs.
async fn read_diff(repo_dir: &Path, base_sha: &str, head_sha: &str, token: &str, remaining: Option<u64>) -> Result<DiffSummary> {
    let raw = index_git_args(
        repo_dir,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--find-renames",
            "--unified=3",
            base_sha,
            head_sha,
        ],
        token, remaining,
    )
    .await?;
    let text = String::from_utf8_lossy(&raw);
    parse_unified_diff(&text, remaining.is_some())
}

/// Upper bound on pathspec bytes passed to git, far below the OS argv limit.
const MAX_PATHSPEC_BYTES: usize = 256 * 1024;

/// The review diff with the repository's exclusion policy applied. Returns the
/// diff of the kept paths and how many changed paths the policy excluded.
/// Without a policy, or when it excludes nothing, this is exactly `diff`.
///
/// Changed paths are listed from the trees alone (`--no-renames` reads no
/// blob), filtered, and only the kept paths are content-diffed. Excluded files
/// are therefore never fetched and never count toward `MAX_DIFF_FILES`. Rename
/// detection still pairs kept paths; a rename across the policy boundary shows
/// up as an addition or deletion of the kept side.
pub async fn diff_with_policy(
    repo_dir: &Path,
    base_sha: &str,
    head_sha: &str,
    token: &str,
    policy: Option<&IgnorePolicy>,
) -> Result<(DiffSummary, usize)> {
    scoped_diff(repo_dir, base_sha, head_sha, token, policy, None).await
}

pub async fn scoped_diff(repo_dir: &Path, base_sha: &str, head_sha: &str, token: &str,
    policy: Option<&IgnorePolicy>, remaining: Option<u64>) -> Result<(DiffSummary, usize)> {
    scoped_diff_paths(repo_dir, base_sha, head_sha, token, policy, remaining, None).await
}

pub(crate) async fn scoped_diff_paths(repo_dir: &Path, base_sha: &str, head_sha: &str, token: &str,
    policy: Option<&IgnorePolicy>, mut remaining: Option<u64>,
    paths: Option<&std::collections::BTreeSet<&str>>) -> Result<(DiffSummary, usize)> {
    let complete=remaining.is_some();
    if policy.is_none() && paths.is_none() {
        return Ok((read_diff(repo_dir, base_sha, head_sha, token, remaining).await?, 0));
    }
    let names = index_git_args(
        repo_dir,
        &["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", base_sha, head_sha],
        token, remaining,
    )
    .await?;
    let mut kept: Vec<&[u8]> = Vec::new();
    let mut excluded = 0;
    for path in names.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let name = String::from_utf8_lossy(path);
        if paths.is_some_and(|paths| !paths.contains(name.as_ref())) { continue; }
        if policy.is_some_and(|policy| policy.excluded(&name)) {
            excluded += 1;
        } else {
            kept.push(path);
        }
    }
    if excluded == 0 && paths.is_none() {
        return Ok((read_diff(repo_dir, base_sha, head_sha, token, remaining).await?, 0));
    }
    // Never run the content diff without a pathspec here: that would diff
    // everything, excluded files included.
    if kept.is_empty() {
        return Ok((DiffSummary { files: Vec::new() }, excluded));
    }
    let mut args: Vec<OsString> = [
        "--literal-pathspecs",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--find-renames",
        "--unified=3",
        base_sha,
        head_sha,
        "--",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let fixed = args.len();
    let mut bytes = 0;
    let mut files = Vec::new();
    for path in kept.iter().take(if complete { usize::MAX } else { MAX_DIFF_FILES }) {
        if bytes + path.len() + 1 > MAX_PATHSPEC_BYTES {
            if !complete { break; }
            let raw = index_git_args(repo_dir, &args, token, remaining).await?;
            remaining=remaining.map(|n|n.saturating_sub(raw.len() as u64));
            files.extend(parse_unified_diff(&String::from_utf8_lossy(&raw), true)?.files);
            args.truncate(fixed);
            bytes = 0;
        }
        bytes += path.len() + 1;
        args.push(os_path(path));
    }
    let raw = index_git_args(repo_dir, &args, token, remaining).await?;
    files.extend(parse_unified_diff(&String::from_utf8_lossy(&raw), complete)?.files);
    Ok((DiffSummary { files }, excluded))
}

/// A repository path as git reported it, byte for byte.
#[cfg(unix)]
fn os_path(path: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(path.to_vec())
}

#[cfg(not(unix))]
fn os_path(path: &[u8]) -> OsString {
    OsString::from(String::from_utf8_lossy(path).into_owned())
}

/// Parse a unified diff into structured changed files. Binary files and
/// oversized hunks are marked `unknown` with an empty excerpt.
fn parse_unified_diff(text: &str, complete: bool) -> Result<DiffSummary> {
    let mut files: Vec<ChangedFile> = Vec::new();
    let mut current: Option<ChangedFile> = None;
    let mut hunk_buf = String::new();

    let file_limit = if complete { usize::MAX } else { MAX_DIFF_FILES };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            // Finalize the previous file.
            if let Some(mut f) = current.take() {
                f.hunk_text = std::mem::take(&mut hunk_buf);
                f.excerpt = build_excerpt(&f.hunk_text);
                files.push(f);
                if files.len() >= file_limit {
                    break;
                }
            }
            let (a, b) = parse_git_header_paths(rest);
            current = Some(ChangedFile {
                kind: "modified".into(),
                path: b,
                base_path: a,
                edits: Vec::new(),
                unknown: false,
                hunk_text: String::new(),
                excerpt: String::new(),
            });
            hunk_buf.clear();
            continue;
        }
        let Some(f) = current.as_mut() else { continue };

        if line.starts_with("new file mode") {
            f.kind = "added".into();
            f.base_path.clear();
        } else if line.starts_with("deleted file mode") {
            f.kind = "deleted".into();
            f.path = f.base_path.clone();
        } else if let Some(path) = line.strip_prefix("rename from ") {
            f.kind = "renamed".into();
            if !path.starts_with('"') { f.base_path = path.into(); }
        } else if let Some(path) = line.strip_prefix("rename to ") {
            f.kind = "renamed".into();
            if !path.starts_with('"') { f.path = path.into(); }
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            f.unknown = true;
        } else if let Some(h) = line.strip_prefix("@@ ") {
            if let Some(edit) = parse_hunk_header(h) {
                f.edits.push(edit);
            }
            push_diff_line(&mut hunk_buf, line, complete);
        } else if line.starts_with("+++") || line.starts_with("---") {
            // The separate headers disambiguate spaces and literal " b/" in a path.
            if f.edits.is_empty() {
                if let Some(path) = line.strip_prefix("+++ b/") {
                    f.path = path.trim_end_matches('\t').into();
                } else if let Some(path) = line.strip_prefix("--- a/") {
                    f.base_path = path.trim_end_matches('\t').into();
                    if f.kind == "deleted" { f.path.clone_from(&f.base_path); }
                }
            }
            push_diff_line(&mut hunk_buf, line, complete);
        } else if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            push_diff_line(&mut hunk_buf, line, complete);
        }
    }
    // Finalize the last file.
    if let Some(mut f) = current.take() {
        f.hunk_text = hunk_buf;
        if !complete && f.hunk_text.len() > MAX_FILE_HUNK_BYTES {
            let n = cut_boundary(&f.hunk_text, MAX_FILE_HUNK_BYTES);
            f.hunk_text.truncate(n);
            f.unknown = true;
        }
        f.excerpt = build_excerpt(&f.hunk_text);
        if files.len() < file_limit {
            files.push(f);
        }
    }


    Ok(DiffSummary { files })
}

/// Read an inclusive target-side selection from one complete unified diff hunk.
/// A capped hunk may have lost intermediate lines, so check its counts before
/// trusting the coordinates, even if the selection itself appears present.
pub(crate) fn selected_lines(patch: &str, start: u32, end: u32) -> Option<Vec<&str>> {
    if start == 0 || end < start {
        return None;
    }
    let mut lines = patch.lines().peekable();
    while let Some(header) = lines.next() {
        let Some(edit) = header.strip_prefix("@@ ").and_then(parse_hunk_header) else { continue };
        let target_end = u64::from(edit.target_start) + u64::from(edit.target_lines);
        if start < edit.target_start || u64::from(end) >= target_end {
            continue;
        }
        let mut target = u64::from(edit.target_start);
        let mut base_count = 0u64;
        let mut selected = Vec::new();
        while let Some(line) = lines.next_if(|line| !line.starts_with("@@ ")) {
            if line.starts_with(['-', ' ']) {
                base_count += 1;
            }
            if let Some(text) = line.strip_prefix(['+', ' ']) {
                if (u64::from(start)..=u64::from(end)).contains(&target) {
                    selected.push(text);
                }
                target += 1;
            }
        }
        return (target == target_end && base_count == u64::from(edit.base_lines)).then_some(selected);
    }
    None
}

/// Parse the `a/path b/path` portion of a `diff --git` header.
fn parse_git_header_paths(rest: &str) -> (String, String) {
    // Format: a/old b/new (quoting aside). Best-effort split on " b/".
    if let Some(idx) = rest.find(" b/") {
        let a = rest[..idx].trim_start_matches("a/").to_string();
        let b = rest[idx + 3..].to_string();
        return (a, b);
    }
    (String::new(), rest.to_string())
}

/// Parse `@@ -a,b +c,d @@` into a LineEdit. Counts default to 1 when omitted.
pub(crate) fn parse_hunk_header(h: &str) -> Option<LineEdit> {
    let end = h.find("@@")?;
    let spec = &h[..end];
    let mut parts = spec.split_whitespace();
    let minus = parts.next()?; // -a,b
    let plus = parts.next()?; // +c,d
    let (bs, bl) = parse_range(minus.strip_prefix('-')?);
    let (ts, tl) = parse_range(plus.strip_prefix('+')?);
    Some(LineEdit {
        base_start: bs,
        base_lines: bl,
        target_start: ts,
        target_lines: tl,
    })
}

fn parse_range(s: &str) -> (u32, u32) {
    let mut it = s.split(',');
    let start = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let lines = it.next().and_then(|v| v.parse().ok()).unwrap_or(1);
    (start, lines)
}

fn push_diff_line(buf: &mut String, line: &str, complete: bool) {
    if complete || buf.len() + line.len() + 1 <= MAX_FILE_HUNK_BYTES {
        buf.push_str(line);
        buf.push('\n');
    }
}

/// Build a query excerpt: added/removed lines without the +/- markers, bounded.
fn build_excerpt(hunk: &str) -> String {
    let mut out = String::new();
    for line in hunk.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
            continue;
        }
        if let Some(rest) = line.strip_prefix('+').or_else(|| line.strip_prefix('-')) {
            if out.len() + rest.len() + 1 > 6000 {
                break;
            }
            out.push_str(rest);
            out.push('\n');
        }
    }
    out
}

fn cut_boundary(s: &str, max: usize) -> usize {
    let mut n = max.min(s.len());
    while n > 0 && !s.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// Read a line range of a file at a pinned commit (used by the RAG verifier).
pub async fn read_range(
    repo_dir: &Path,
    sha: &str,
    path: &str,
    start: u32,
    end: u32,
    token: &str,
) -> Result<Option<String>> {
    if start == 0 || end < start {
        return Ok(None);
    }
    let Some(content) = crate::retrieval::indexer::review_blob(repo_dir, sha, path, token).await? else {
        return Ok(None);
    };
    // Preserve exact line endings for equality checks. Never accept a partial range.
    let mut lines = content.split_inclusive('\n').skip((start - 1) as usize);
    let mut slice = String::new();
    for _ in start..=end {
        let Some(line) = lines.next() else { return Ok(None) };
        slice.push_str(line);
    }
    Ok(Some(slice))
}
