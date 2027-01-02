//! Isolated source manifests. The caller owns revision provenance. Only plain
//! text blobs and trees enter the temporary object database, never a checkout,
//! repository config, refs from another repository, a remote or a hook.
use crate::{
    config::{HostConfig, ReviewJob, ReviewStrategy},
    error::{err, Code, Result},
    github::PrSnapshot,
    ignore,
    index_progress::IndexProgress,
    model::ReviewModel,
    pipeline::{self, ReviewSource},
    retrieval::{self, indexer},
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    revision: String,
    policy_revision: String,
    #[serde(default)]
    exclude: Vec<String>,
}
type Files = BTreeMap<String, String>;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    job: ReviewJob,
    provider: String,
    instance: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    base: Files,
    head: Files,
}
fn invalid() -> crate::error::EngineError {
    err(Code::Source, "invalid prepared source")
}
fn oid(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn safe(path: &str) -> bool {
    path.len() <= 512
        && path.split('/').count() <= 64
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
        && !indexer::contains_secret(path)
        && indexer::candidate(path)
}
fn allowed(path: &str, text: &str) -> bool {
    safe(path)
        && text.len() <= indexer::MAX_FILE_BYTES as usize
        && !text.contains('\0')
        && !indexer::contains_secret(text)
        && indexer::accepts(path, text)
}
const MAX: usize = 64 * 1024 * 1024;

// Keep one local cat-file process per export. Query size before contents so an
// oversized blob never enters memory. Only immutable object IDs go to stdin.
struct Reader {
    process: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: tokio::io::BufReader<tokio::process::ChildStdout>,
}
impl Reader {
    fn open(dir: &Path) -> Result<Self> {
        use std::process::Stdio;
        let mut process = tokio::process::Command::new("git")
            .args(["--no-pager", "--no-replace-objects", "-C"])
            .arg(dir)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.allow=never",
                "cat-file",
                "--batch-command",
            ])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| invalid())?;
        let input = process.stdin.take().ok_or_else(invalid)?;
        let output = tokio::io::BufReader::new(process.stdout.take().ok_or_else(invalid)?);
        Ok(Self {
            process,
            input,
            output,
        })
    }
    async fn blob(&mut self, id: &str) -> Result<Option<String>> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        if !oid(id) {
            return Err(invalid());
        }
        let mut header = String::new();
        for command in ["info", "contents"] {
            self.input
                .write_all(format!("{command} {id}\n").as_bytes())
                .await
                .map_err(|_| invalid())?;
            let mut line = String::new();
            self.output
                .read_line(&mut line)
                .await
                .map_err(|_| invalid())?;
            let size = line
                .trim_end()
                .strip_prefix(&format!("{id} blob "))
                .ok_or_else(invalid)?
                .parse::<usize>()
                .map_err(|_| invalid())?;
            if size > indexer::MAX_FILE_BYTES as usize {
                return Ok(None);
            }
            if command == "info" {
                header = line;
                continue;
            }
            if line != header {
                return Err(invalid());
            }
            let mut data = vec![0; size + 1];
            self.output
                .read_exact(&mut data)
                .await
                .map_err(|_| invalid())?;
            if data.pop() != Some(b'\n') {
                return Err(invalid());
            }
            return Ok(String::from_utf8(data).ok());
        }
        Err(invalid())
    }
    async fn finish(mut self) -> Result<()> {
        drop(self.input);
        if !self.process.wait().await.map_err(|_| invalid())?.success() {
            return Err(invalid());
        }
        Ok(())
    }
}

async fn export(dir: &Path, s: Export) -> Result<Value> {
    if !oid(&s.revision)
        || !oid(&s.policy_revision)
        || s.exclude.iter().any(|p| p.contains(['\n', '\r']))
    {
        return Err(invalid());
    }
    let local = ignore::IgnorePolicy::parse(s.exclude.join("\n").as_bytes())?;
    let policy = ignore::load(dir, &s.policy_revision, "").await?;
    let mut files = Files::new();
    let mut bytes = 0;
    let entries = indexer::list_blobs(dir, &s.revision, "").await?;
    let total = entries.len();
    let mut reader = Reader::open(dir)?;
    for (path, blob) in entries {
        if !safe(&path)
            || local.excluded(&path)
            || policy.as_ref().is_some_and(|v| v.excluded(&path))
        {
            continue;
        }
        if let Some(text) = reader.blob(&blob).await? {
            if allowed(&path, &text) {
                bytes += text.len();
                if bytes > MAX || files.len() >= 20000 {
                    return Err(invalid());
                }
                files.insert(path, text);
            }
        }
    }
    reader.finish().await?;
    Ok(json!({"revision":s.revision,"files":files,"omitted":total-files.len()}))
}

// The CLI runs one job per process. Bind mappings to this exact temporary
// directory, including when reviewers spawn concurrent lookup tasks.
struct View {
    dir: PathBuf,
    refs: Vec<(String, String)>,
}
static VIEW: OnceLock<View> = OnceLock::new();
pub(crate) fn route<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Option<Vec<OsString>> {
    let view = VIEW.get().filter(|v| v.dir == dir)?;
    let mut literal = false;
    let mut pattern = false;
    Some(
        args.iter()
            .map(|arg| {
                let raw = arg.as_ref();
                if pattern {
                    pattern = false;
                    return raw.to_owned();
                }
                if raw == "--" {
                    literal = true;
                }
                if !literal && raw == "-e" {
                    pattern = true;
                }
                if !literal {
                    if let Some(text) = raw.to_str() {
                        for (sha, tree) in &view.refs {
                            if let Some(tail) = text.strip_prefix(sha) {
                                if tail.is_empty() || tail.starts_with(':') || tail == "^{tree}" {
                                    return OsString::from(format!("{tree}{tail}"));
                                }
                            }
                        }
                    }
                }
                raw.to_owned()
            })
            .collect(),
    )
}
pub(crate) fn restore_grep_labels(dir: &Path, bytes: &mut [u8]) {
    if let Some(view) = VIEW.get().filter(|v| v.dir == dir) {
        for item in bytes.split_mut(|b| *b == 0) {
            for (sha, tree) in &view.refs {
                if item.starts_with(tree.as_bytes()) && item.get(40) == Some(&b':') {
                    item[..40].copy_from_slice(sha.as_bytes());
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
struct Tree {
    dirs: BTreeMap<String, Tree>,
    blobs: BTreeMap<String, [u8; 20]>,
}
fn object(root: &Path, kind: &str, data: &[u8]) -> Result<[u8; 20]> {
    let header = format!("{kind} {}\0", data.len());
    let digest: [u8; 20] = Sha1::new()
        .chain_update(header.as_bytes())
        .chain_update(data)
        .finalize()
        .into();
    let name = hex::encode(digest);
    let dir = root.join("objects").join(&name[..2]);
    let path = dir.join(&name[2..]);
    if !path.exists() {
        fs::create_dir_all(&dir).map_err(|_| invalid())?;
        let file = fs::File::create_new(path).map_err(|_| invalid())?;
        let mut writer = flate2::write::ZlibEncoder::new(file, flate2::Compression::fast());
        writer
            .write_all(header.as_bytes())
            .and_then(|_| writer.write_all(data))
            .and_then(|_| writer.finish())
            .map_err(|_| invalid())?;
    }
    Ok(digest)
}
impl Tree {
    fn write(self, root: &Path) -> Result<[u8; 20]> {
        let mut entries = BTreeMap::new();
        for (name, id) in self.blobs {
            entries.insert(name, (id, "100644"));
        }
        for (name, sub) in self.dirs {
            if entries.contains_key(&name) {
                return Err(invalid());
            }
            entries.insert(format!("{name}/"), (sub.write(root)?, "40000"));
        }
        let mut bytes = Vec::new();
        for (name, (id, mode)) in entries {
            bytes.extend_from_slice(format!("{mode} {}\0", name.trim_end_matches('/')).as_bytes());
            bytes.extend_from_slice(&id);
        }
        object(root, "tree", &bytes)
    }
}
fn tree(root: &Path, files: &Files) -> Result<String> {
    if files.len() > 20000 || files.values().map(String::len).sum::<usize>() > MAX {
        return Err(invalid());
    }
    let mut top = Tree::default();
    for (path, text) in files {
        if !allowed(path, text) {
            return Err(invalid());
        }
        let mut parts = path.split('/').collect::<Vec<_>>();
        let name = parts.pop().ok_or_else(invalid)?;
        let mut node = &mut top;
        for part in parts {
            node = node.dirs.entry(part.into()).or_default();
        }
        node.blobs
            .insert(name.into(), object(root, "blob", text.as_bytes())?);
    }
    Ok(hex::encode(top.write(root)?))
}
// A mounted review can use a caller's prior findings as untrusted evidence.
// The engine still has no provider credentials or publishing capability.
fn valid_history(mode: &str, prior: &[crate::config::PriorFinding], base: &Files, head: &Files) -> bool {
    let mut ids = std::collections::BTreeSet::new();
    prior.is_empty() || (matches!(mode, "review" | "projected-review") && prior.iter().all(|finding| {
        ids.insert(&finding.thread) && (base.contains_key(&finding.path) || head.contains_key(&finding.path))
    }))
}

async fn process(mode: &str, input: Input, config: Option<PathBuf>) -> Result<Value> {
    let Input {
        mut job,
        provider,
        instance,
        title,
        body,
        base,
        head,
    } = input;
    job.validate()?;
    if ![&provider, &instance].iter().all(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    }) || job.publish_inline_comments
        || job.followup.is_some()
        || !valid_history(mode, &job.prior_findings, &base, &head)
        || title.len() > 2048
        || body.len() > 32768
        || (mode == "index" && !base.is_empty())
        || (mode.ends_with("review") && job.head_sha == job.base_sha)
    {
        return Err(invalid());
    }
    job.source_origin = Some((provider, instance));
    let temp = tempfile::tempdir().map_err(|_| invalid())?;
    let dir = temp.path();
    fs::create_dir(dir.join("refs"))
        .and_then(|_| fs::write(dir.join("HEAD"), "ref: refs/heads/unused\n"))
        .map_err(|_| invalid())?;
    let head_tree = tree(dir, &head)?;
    let base_tree = tree(dir, &base)?;
    VIEW.set(View {
        dir: dir.to_owned(),
        refs: vec![
            (job.head_sha.clone(), head_tree),
            (job.base_sha.clone(), base_tree),
        ],
    })
    .map_err(|_| invalid())?;
    let rev = job.target_revision();
    if mode == "inspect" {
        let (diff, _) =
            crate::git::scoped_diff(dir, &job.base_sha, &job.head_sha, "", None, None).await?;
        let paths = indexer::list_blobs(dir, &job.head_sha, "").await?;
        for (path, _) in &paths {
            if indexer::read_blob(dir, &job.head_sha, path, "")
                .await?
                .as_ref()
                != head.get(path)
            {
                return Err(invalid());
            }
        }
        return Ok(
            json!({"target":rev,"files":paths.len(),"changes":diff.files.iter().map(|f|&f.path).collect::<Vec<_>>(),"chunks":head.iter().map(|(p,t)|indexer::chunk_file(p,t).len()).sum::<usize>()}),
        );
    }
    let mut host: HostConfig = crate::load_json(&config.ok_or_else(invalid)?, "prepared config")?;
    let timeout = std::time::Duration::from_secs(host.timeout_seconds);
    tokio::time::timeout(timeout,async {
        if mode=="index" {
            let rc=&host.retrieval;
            let bedrock=retrieval::cohere::Bedrock::new(&rc.region,&rc.embed_model,&rc.rerank_region,&rc.rerank_model,rc.dimensions,rc.adaptive_document_rate).await?.for_index(rc.index_concurrency,&rc.region);
            let db=retrieval::qdrant::Qdrant::from_env()?;
            let schema=retrieval::Schema::cohere(rc.dimensions);
            let mut progress=IndexProgress::new();
            let chunks=indexer::index_repository(dir,&job.head_sha,&rev,&schema,&bedrock,&db,"",None,&mut progress,host.index_max_input_bytes).await?;
            return Ok(json!({"target":rev,"chunks":chunks,"embedded":progress.embedded,"reused":progress.reused}));
        }
        host.token_planned_review=true;
        host.review_strategy=ReviewStrategy::Agentic;
        host.require_indexed_context=mode=="review";
        host.prepare_review_snapshot=host.require_indexed_context;
        let snapshot=PrSnapshot{base_sha:job.base_sha.clone(),merge_base_sha:job.base_sha.clone(),head_sha:job.head_sha.clone(),title,body};
        let model=ReviewModel::new(&host.model_region,&host.model_id,host.model_max_output_tokens).await?.with_review_cache(&host);
        let report=pipeline::review_prepared(&host,&job,&snapshot,dir,ReviewSource::Mounted(&model)).await?;
        serde_json::to_value(report).map_err(|_|invalid())
    }).await.map_err(|_|err(Code::Internal,"prepared operation timeout"))?
}
pub async fn run(
    mode: &str,
    request: PathBuf,
    out: PathBuf,
    config: Option<PathBuf>,
    repo: Option<PathBuf>,
) -> Result<()> {
    let value = if mode == "export" {
        export(
            &repo.ok_or_else(invalid)?,
            crate::load_json(&request, "source export")?,
        )
        .await?
    } else {
        process(mode, crate::load_json(&request, "source manifest")?, config).await?
    };
    fs::write(out, serde_json::to_vec(&value).map_err(|_| invalid())?).map_err(|_| invalid())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_requires_unique_threads_on_supplied_review_paths() {
        let prior = crate::config::PriorFinding {
            thread: "2".into(), path: "lib.rs".into(), title: "Mismatch".into(),
            reason: "Wrong total".into(), suggestion: "Recompute".into(),
        };
        let empty = Files::new();
        let files = Files::from([("lib.rs".into(), "fn example() {}".into())]);
        let one = std::slice::from_ref(&prior);
        assert!(valid_history("review", one, &empty, &files));
        assert!(valid_history("projected-review", one, &files, &empty));
        assert!(!valid_history("index", one, &empty, &files));
        assert!(!valid_history("inspect", one, &files, &files));
        assert!(!valid_history("review", one, &empty, &empty));
        assert!(!valid_history("review", &[prior.clone(),prior], &files, &files));
    }

    #[test]
    fn rejects_unsafe_source() {
        for p in [
            "../x.rs",
            ".env",
            "src/.ssh/key.rs",
            "vendor/t.rs",
            "src/x\\a.rs",
            "credentials.json",
        ] {
            assert!(!allowed(p, "text"));
        }
        assert!(!allowed("src/key.rs", "-----BEGIN PRIVATE KEY-----"));
        assert!(allowed("lib/example.rs", "fn main() {}"));
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;
    #[tokio::test]
    async fn applies_trusted_policy_and_operator_exclusions() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::create_dir(dir.join("refs")).unwrap();
        fs::write(dir.join("HEAD"), "ref: refs/heads/unused\n").unwrap();
        let mut input = Tree::default();
        for (path, content) in [
            ("ok.ts", "const a = 1;"),
            ("local.ts", "excluded by operator"),
            ("skip.ts", "excluded by repo"),
            ("key.ts", "-----BEGIN PRIVATE KEY-----"),
            ("binary.ts", "\0"),
            (".inkspectignore", "skip.ts\n"),
        ] {
            input.blobs.insert(
                path.into(),
                object(dir, "blob", content.as_bytes()).unwrap(),
            );
        }
        let revision = hex::encode(input.write(dir).unwrap());
        let out = export(
            dir,
            Export {
                policy_revision: revision.clone(),
                revision,
                exclude: vec!["local.ts".into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(out["files"], json!({"ok.ts":"const a = 1;"}));
        assert_eq!(out["omitted"], 5);
    }
}
