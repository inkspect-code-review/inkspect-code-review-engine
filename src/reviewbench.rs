//! ReviewBench runs one mounted PR per process without GitHub or publishing.
//! Indexed mode requires a trusted host profile and a local verifier broker.
use crate::{
    config::{HostConfig, RetrievalConfig, ReviewJob, ReviewStrategy, SandboxConfig},
    domain::Report,
    error::{err, Code, EngineError, Result},
    git::index_git,
    github::PrSnapshot,
    model::ReviewModel,
    pipeline::{self, ReviewSource},
    setup::{self, Provider, ProviderOptions},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const OUTPUT_TOKENS: i32 = 16384;
const TIMEOUT_SECONDS: u64 = 3600;

fn invalid(reason: &'static str) -> EngineError {
    err(Code::QueueInvalid, reason)
}

fn required(name: &str) -> Result<String> {
    env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| err(Code::QueueInvalid, format!("missing {name}")))
}

// Keep the engine's fixed-host credential boundary. Never send a provider
// key to an arbitrary endpoint supplied by an image configuration.
fn provider(url: &str) -> Result<Provider> {
    match url.trim_end_matches('/') {
        "https://api.openai.com/v1" => Ok(Provider::Openai),
        "https://api.anthropic.com" | "https://api.anthropic.com/v1" => Ok(Provider::Anthropic),
        "https://generativelanguage.googleapis.com"
        | "https://generativelanguage.googleapis.com/v1beta" => Ok(Provider::Google),
        _ => Err(invalid("unsupported RB_MODEL_BASE_URL")),
    }
}

#[derive(Deserialize)]
struct PullRequest {
    repo: String,
    nwo: String,
    pr_number: u64,
    base: String,
    head: String,
    title: Option<String>,
    body: Option<String>,
}

struct Input {
    repo: PathBuf,
    out: PathBuf,
    agent: String,
    pr: PullRequest,
}

impl Input {
    fn load() -> Result<Self> {
        let mut bytes = Vec::new();
        fs::File::open(required("RB_PR_JSON")?)
            .and_then(|f| f.take(1024 * 1024 + 1).read_to_end(&mut bytes))
            .map_err(|_| invalid("cannot read ReviewBench metadata"))?;
        if bytes.len() > 1024 * 1024 {
            return Err(invalid("oversized ReviewBench metadata"));
        }
        let pr: PullRequest =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid ReviewBench metadata"))?;
        pr.check(
            &required("RB_NWO")?,
            &required("RB_PR_NUMBER")?,
            &required("RB_BASE")?,
            &required("RB_HEAD")?,
        )?;
        Ok(Self {
            repo: env::var_os("RB_REPO")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/work/repo".into()),
            out: required("RB_OUT")?.into(),
            agent: required("RB_AGENT")?,
            pr,
        })
    }

    fn output(&self, report: &Report) -> Result<Value> {
        if report.run.status != "completed"
            || report.run.freshness != "current"
            || !report.run.coverage_complete
            || report.verification_gaps.iter().any(|g| g.blocking)
            || report.run.target.revision_id != self.pr.head
        {
            return Err(err(
                Code::Model,
                "incomplete or mismatched ReviewBench report",
            ));
        }
        let mut findings = Vec::new();
        for f in &report.findings {
            let loc = &f.location;
            if f.revision != report.run.target
                || !loc.valid()
                || loc
                    .path
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
            {
                return Err(err(Code::Source, "invalid ReviewBench finding location"));
            }
            findings.push(json!({
                "file":loc.path, "start_line":loc.start_line, "end_line":loc.end_line,
                "message":format!("[{}] {}\n{}", crate::render::severity_label(f.severity), f.title, f.reason), "producer":self.agent
            }));
        }
        Ok(json!({
            "pr":{"repo":self.pr.repo,"pr_number":self.pr.pr_number,"base":self.pr.base,"head":self.pr.head},
            "agent":self.agent,"findings":findings
        }))
    }

    fn write(&self, report: &Report) -> Result<()> {
        let data = self.output(report)?;
        let failure = || err(Code::Internal, "cannot write ReviewBench findings");
        let parent = self.out.parent().ok_or_else(failure)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| failure())?;
        serde_json::to_writer(&mut tmp, &data).map_err(|_| failure())?;
        tmp.flush().map_err(|_| failure())?;
        // The driver runs outside the container as the host runner user.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(|_| failure())?;
        }
        tmp.persist(&self.out).map_err(|_| failure())?;
        Ok(())
    }
}

impl PullRequest {
    fn check(&self, nwo: &str, number: &str, base: &str, head: &str) -> Result<()> {
        if self.nwo != nwo
            || self.repo != format!("https://github.com/{nwo}")
            || self.pr_number.to_string() != number
            || self.base != base
            || self.head != head
        {
            return Err(invalid("ReviewBench PR identity mismatch"));
        }
        Ok(())
    }

    fn job(&self) -> Result<ReviewJob> {
        let (owner, repo) = self
            .nwo
            .split_once('/')
            .ok_or_else(|| invalid("invalid RB_NWO"))?;
        // Stable across PRs of one repo. Never select a customer's namespace.
        use sha2::{Digest, Sha256};
        let identity = Sha256::digest(self.nwo.to_ascii_lowercase().as_bytes());
        let id = u128::from_be_bytes(identity[..16].try_into().unwrap());
        let job: ReviewJob = serde_json::from_value(json!({
            "run_id":format!("mounted-{}-{}", self.pr_number, self.head),
            "tenant_id":"reviewbench-v1","repository_id":id.to_string(),"owner":owner,"repo":repo,
            "pull_number":self.pr_number,"base_sha":self.base,"head_sha":self.head
        }))
        .map_err(|_| invalid("invalid ReviewBench job"))?;
        job.validate()?;
        Ok(job)
    }
}

// Use only the mounted object database. A fresh bare view has no inherited
// remotes, hooks, textconv drivers, working files or credential helpers.
async fn pinned_objects(repo: &Path, job: &ReviewJob) -> Result<tempfile::TempDir> {
    let source_error = || err(Code::Source, "invalid ReviewBench checkout");
    let root = repo.canonicalize().map_err(|_| source_error())?;
    let objects = root.join(".git/objects");
    if objects.canonicalize().map_err(|_| source_error())? != objects {
        return Err(source_error());
    }
    let safe = format!("safe.directory={}", root.to_str().ok_or_else(source_error)?);
    let head = index_git(&root, &["-c", &safe, "rev-parse", "--verify", "HEAD"], "").await?;
    if head != format!("{}\n", job.head_sha).as_bytes() {
        return Err(err(Code::Source, "checkout HEAD differs from RB_HEAD"));
    }
    let objects = objects
        .to_str()
        .filter(|s| !s.contains(['\n', '\r']))
        .ok_or_else(source_error)?;
    let dir = tempfile::tempdir().map_err(|_| source_error())?;
    let bare = dir.path();
    fs::create_dir(bare.join("refs"))
        .and_then(|_| fs::create_dir_all(bare.join("objects/info")))
        .and_then(|_| fs::write(bare.join("objects/info/alternates"), format!("{objects}\n")))
        .and_then(|_| fs::write(bare.join("HEAD"), format!("{}\n", job.head_sha)))
        .map_err(|_| source_error())?;
    // A minimized checkout may end at a commit whose parents are absent.
    // Preserve those boundaries when computing the three-dot comparison.
    let shallow = root.join(".git/shallow");
    match fs::symlink_metadata(&shallow) {
        Ok(info) if info.is_file() && info.len() <= 4 * 1024 * 1024 => {
            fs::copy(shallow, bare.join("shallow")).map_err(|_| source_error())?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err(source_error()),
    }
    Ok(dir)
}

async fn review(input: &Input, host: &HostConfig, model: &ReviewModel) -> Result<Report> {
    let mut job = input.pr.job()?;
    let objects = pinned_objects(&input.repo, &job).await?;
    // The contract uses a three-dot comparison. Retain the supplied base tip
    // for the output and use the actual merge base for rules and review.
    let bytes = index_git(
        objects.path(),
        &["merge-base", &job.base_sha, &job.head_sha],
        "",
    )
    .await?;
    let merge_base = std::str::from_utf8(&bytes)
        .map_err(|_| invalid("invalid merge base"))?
        .trim()
        .to_owned();
    let snapshot = PrSnapshot {
        base_sha: input.pr.base.clone(),
        head_sha: input.pr.head.clone(),
        merge_base_sha: merge_base.clone(),
        title: input.pr.title.clone().unwrap_or_default(),
        body: input.pr.body.clone().unwrap_or_default(),
    };
    job.base_sha = merge_base;
    job.validate()?;
    pipeline::review_prepared(
        host,
        &job,
        &snapshot,
        objects.path(),
        ReviewSource::Mounted(model),
    )
    .await
}

fn direct(provider: crate::byok::Provider) -> Result<(HostConfig, ReviewModel)> {
    let host: HostConfig = serde_json::from_value(json!({
        "review_strategy":ReviewStrategy::Agentic, "token_planned_review":true,
        "model_id":provider.model,"model_region":provider.provider,
        "model_max_output_tokens":provider.max_output_tokens,
        "timeout_seconds":TIMEOUT_SECONDS,"retrieval":RetrievalConfig::default(),"sandbox":SandboxConfig::default()
    })).map_err(|_| invalid("invalid ReviewBench host configuration"))?;
    let model = ReviewModel::from_provider(provider, host.model_max_output_tokens);
    Ok((host, model))
}

fn validate_indexed(host: &HostConfig, model: &str) -> Result<()> {
    let rc = &host.retrieval;
    if host.model_id != model
        || host.review_strategy != ReviewStrategy::Agentic
        || !host.token_planned_review
        || !host.require_indexed_context
        || !host.prepare_review_snapshot
        || rc.queries == 0
        || rc.candidates == 0
        || rc.max_files < 2
        || rc.content_bytes < 512
        || host.agentic_verifier.is_none()
        || !(1..=TIMEOUT_SECONDS).contains(&host.timeout_seconds)
    {
        return Err(invalid(
            "indexed ReviewBench requires Agentic, retrieval and independent verification",
        ));
    }
    Ok(())
}

pub async fn run(config: Option<PathBuf>) -> Result<()> {
    if let Some(path) = config {
        let host: HostConfig = crate::load_json(&path, "indexed reviewer configuration")?;
        validate_indexed(&host, &required("RB_CONFIG_MODEL")?)?;
        if env::var_os("INKSPECT_BYOK_STDIN").is_some() {
            return Err(invalid("indexed review requires the local model broker"));
        }
        let input = Input::load()?;
        let model = ReviewModel::new(
            &host.model_region,
            &host.model_id,
            host.model_max_output_tokens,
        )
        .await?
        .with_review_cache(&host);
        return execute(&input, &host, &model).await;
    }
    let options = ProviderOptions {
        provider: provider(&required("RB_MODEL_BASE_URL")?)?,
        model: required("RB_CONFIG_MODEL")?,
        max_output_tokens: OUTPUT_TOKENS,
    };
    if env::vars_os()
        .any(|(k, _)| k.to_string_lossy().starts_with("RB_CONFIG_") && k != "RB_CONFIG_MODEL")
    {
        return Err(invalid("only the model configuration label is supported"));
    }
    // Reuse with-provider's private pipe so the review child and its tools
    // never inherit provider keys in their environment.
    let Some(credentials) = crate::byok::Provider::from_pipe()? else {
        return setup::launch(&options, &["reviewbench".into()]);
    };
    if credentials.provider != options.provider.name()
        || credentials.model != options.model
        || credentials.max_output_tokens != OUTPUT_TOKENS
    {
        return Err(invalid("ReviewBench provider configuration mismatch"));
    }
    let (host, model) = direct(credentials)?;
    execute(&Input::load()?, &host, &model).await
}

async fn execute(input: &Input, host: &HostConfig, model: &ReviewModel) -> Result<()> {
    eprintln!(
        "strategy=agentic provider={} model={} indexed={}",
        model.provider(),
        model.model_id(),
        host.require_indexed_context
    );
    let report = tokio::time::timeout(
        Duration::from_secs(host.timeout_seconds),
        review(input, host, model),
    )
    .await
    .map_err(|_| err(Code::Internal, "ReviewBench review timeout"))??;
    input.write(&report)
}

#[cfg(test)]
mod tests;
