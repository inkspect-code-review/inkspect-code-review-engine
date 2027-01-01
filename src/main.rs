//! Inkspect Rust review engine.
//!
//! A single-call AI code reviewer:
//!   1. clone the PR repo into a sandbox,
//!   2. diff the merge-base against the PR head, minus paths excluded by the
//!      base revision's `.inkspectignore`,
//!   3. retrieve + rerank related code from the shared Qdrant index (RAG),
//!   4. one hardened, prompt-injection-resistant model call returns findings
//!      and a diagram together,
//!   5. (new vs. the Go engine) post findings as inline PR comments.
//!
//! CLI:
//!   inkspect-engine review --config host.json --job job.json [--out report.json]
//!
//! Credentials come from the environment, never from the config or job files:
//!   INKSPECT_GITHUB_READ_TOKEN   (required) installation token for reads/clone
//!   INKSPECT_GITHUB_WRITE_TOKEN  (optional) token with pull_requests:write
//!   INKSPECT_QDRANT_URL / INKSPECT_QDRANT_API_KEY  (optional) RAG index
//!   AWS credential chain          for Bedrock (model, embed, rerank).
//!   Set AWS_BEARER_TOKEN_BEDROCK to a Bedrock API key to use bearer-token
//!   auth; otherwise the standard AWS credential chain applies.

mod audit;
mod prepared;
mod local;
mod snapshot;
mod byok;
mod fix;
mod fix_verification;
mod config;
mod domain;
mod error;
mod failure_reporting;
mod git;
mod git_process;
mod github;
mod github_app;
mod ignore;
mod index_progress;
mod model;
mod pipeline;
mod review_batches;
mod reviewbench;
mod review_focus;
mod review_rules;
mod workspace_knowledge;
mod review_locale;
mod validation_json;
mod prompts;
mod provider_usage;
mod render;
mod retrieval;
mod review;
mod sandbox;
mod service;
mod setup;
mod telemetry;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

use config::{HostConfig, ReviewJob};

#[derive(Parser)]
#[command(name = "inkspect-engine", version = render::ENGINE_VERSION, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Work with a filtered, provider-independent source manifest.
    Prepared {
        #[arg(long, value_parser = ["export", "inspect", "index", "review", "projected-review"])] mode: String,
        #[arg(long)] request: PathBuf,
        #[arg(long)] out: PathBuf,
        #[arg(long)] config: Option<PathBuf>,
        #[arg(long)] repo: Option<PathBuf>,
    },
    /// Prepare a private local-review configuration; call a provider only with --run.
    Setup(setup::SetupOptions),
    /// Pass an environment-held provider key to a review through a private pipe.
    WithProvider {
        #[command(flatten)] provider: setup::ProviderOptions,
        /// Review command and arguments, after -- (local, review or snapshot).
        #[arg(last = true, required = true)] args: Vec<std::ffi::OsString>,
    },
    /// Resolve a GitHub PR into a pinned job using the authenticated GitHub CLI.
    PrepareJob(setup::JobOptions),
    /// Review a mounted ReviewBench pull request using the Agentic strategy.
    #[command(name = "reviewbench")]
    ReviewBench {
        /// Trusted operator configuration for indexed reviews with a local verifier broker.
        #[arg(long)] config: Option<PathBuf>,
    },
    /// Review an inline before/after snapshot and task criteria without a repository.
    Snapshot {
        #[arg(long)] config: PathBuf,
        #[arg(long)] request: PathBuf,
        #[arg(long)] out: PathBuf,
    },
    /// Review a local working tree or folder without GitHub access.
    Local {
        #[arg(long)] config: PathBuf,
        #[arg(long, default_value = ".")] repo: PathBuf,
        /// Compare the working tree to this local commit/branch (default HEAD).
        #[arg(long)] base: Option<String>,
        #[arg(long)] out: Option<PathBuf>,
        #[arg(long, default_value = "markdown", value_parser = ["json", "markdown", "md"])] format: String,
    },
    /// Authenticated API dispatch for indexing, chat retrieval and source reads.
    Service {
        #[arg(long)] config: PathBuf,
        #[arg(long)] job: PathBuf,
        #[arg(long)] request: PathBuf,
        #[arg(long, value_parser = ["index", "index-slice", "index-stats", "context", "source", "describe", "fix", "verify-fix"])] mode: String,
        #[arg(long)] out: PathBuf,
    },
    /// Run a single PR review end to end.
    Review {
        /// Path to the trusted host config JSON.
        #[arg(long)]
        config: PathBuf,
        /// Path to the per-job review request JSON.
        #[arg(long)]
        job: PathBuf,
        /// Where to write the report (stdout if omitted).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Output format: "json" (default) or "markdown".
        #[arg(long, default_value = "json")]
        format: String,
        /// Reuse an already-prepared bare clone (must contain base + head
        /// commits) instead of cloning. For fast local iteration only.
        #[arg(long)]
        repo_dir: Option<PathBuf>,
    },
    /// Print the fixed review system prompt (for audit).
    Prompt,
    /// Render a stored report without fetching source or calling a model.
    Render {
        #[arg(long)] report: PathBuf,
        #[arg(long)] out: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let mut run_id = None;
    match run(cli, &mut run_id).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Stable, non-sensitive error line for the dispatching API.
            eprintln!("error: {e}");
            if let Err(write_error) = audit::capture_failure(&e) {
                tracing::error!(%write_error, "could not persist engine failure");
            }
            failure_reporting::report(&e, run_id.as_deref()).await;
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli, run_id: &mut Option<String>) -> error::Result<()> {
    match cli.command {
        Command::Prepared { mode, request, out, config, repo } =>
            prepared::run(&mode, request, out, config, repo).await,
        Command::ReviewBench { config } => reviewbench::run(config).await,
        Command::Setup(options) => setup::prepare(options),
        Command::PrepareJob(options) => setup::prepare_job(options),
        Command::WithProvider { provider, args } => {
            // Validate the complete child command before reading credentials.
            let child = Cli::try_parse_from(std::iter::once(std::ffi::OsString::from("inkspect-engine")).chain(args.iter().cloned()))
                .map_err(|_| error::err(error::Code::QueueInvalid, "expected a valid local, review or snapshot command after --"))?;
            if !matches!(child.command, Command::Local { .. } | Command::Review { .. } | Command::Snapshot { .. }) {
                return Err(error::err(error::Code::QueueInvalid, "only local, review and snapshot may use with-provider"));
            }
            setup::launch(&provider, &args)
        },
        Command::Snapshot { config, request, out } => {
            let host: HostConfig = load_json(&config, "host config")?;
            let input: snapshot::Input = load_json(&request, "inline snapshot")?;
            let report = tokio::time::timeout(std::time::Duration::from_secs(host.timeout_seconds), snapshot::run(&host, input)).await
                .map_err(|_| error::err(error::Code::Internal, "snapshot review timeout"))??;
            std::fs::write(out, serde_json::to_vec(&report).map_err(|_| error::err(error::Code::Internal, "snapshot encoding failed"))?)
                .map_err(|_| error::err(error::Code::Internal, "snapshot report write failed"))?;
            Ok(())
        },
        Command::Local {config,repo,base,out,format} => {
            let host: HostConfig = load_json(&config, "host config")?;
            let report = tokio::time::timeout(std::time::Duration::from_secs(host.timeout_seconds), local::run(&host,&repo,base.as_deref())).await
                .map_err(|_| error::err(error::Code::Internal,"local review timeout"))??;
            let rendered = if format == "json" {serde_json::to_string_pretty(&report).map_err(|_|error::err(error::Code::Internal,"report serialization failed"))?}
                else {report.presentation.as_ref().ok_or_else(||error::err(error::Code::Internal,"missing presentation"))?.markdown.clone()};
            if let Some(path)=out {std::fs::write(path,rendered).map_err(|_|error::err(error::Code::Internal,"could not write report"))?;} else {println!("{rendered}");}
            Ok(())
        },
        Command::Render { report, out } => {
            let mut report: domain::Report = load_json(&report, "saved report")?;
            render::attach_saved(&mut report)?;
            std::fs::write(out, serde_json::to_vec(&report.presentation).map_err(|_| error::err(error::Code::Internal, "presentation encoding failed"))?)
                .map_err(|_| error::err(error::Code::Internal, "presentation write failed"))?;
            Ok(())
        }
        Command::Service { config, job, request, mode, out } => {
            let host: HostConfig = load_json(&config, "host config")?;
            let job: ReviewJob = load_json(&job, "job")?;
            *run_id = Some(job.run_id.clone());
            let request: serde_json::Value = load_json(&request, "request")?;
            let operation = service::operation(&host, &job, &mode, request);
            let result = if matches!(mode.as_str(), "index" | "index-stats") && supervised_progress(&host) {
                operation.await?
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(host.timeout_seconds), operation).await
                    .map_err(|_| error::err(error::Code::Internal, if matches!(mode.as_str(), "index" | "index-slice") { "index slice expired" } else { "operation timeout" }))??
            };
            std::fs::write(out, serde_json::to_vec(&result).unwrap()).map_err(|_| error::err(error::Code::Internal, "output write failed"))?;
            Ok(())
        },
        Command::Prompt => {
            // Show the prompt with a placeholder nonce for auditing.
            println!("{}", prompts::system_prompt("<per-call-nonce>"));
            Ok(())
        }
        Command::Review {
            config,
            job,
            out,
            format,
            repo_dir,
        } => {
            let host: HostConfig = load_json(&config, "host config")?;
            let job: ReviewJob = load_json(&job, "review job")?;
            *run_id = Some(job.run_id.clone());

            let operation = pipeline::run(&host, &job, repo_dir);
            let report = if supervised_progress(&host) {
                operation.await?
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(host.timeout_seconds), operation).await
                    .map_err(|_| error::err(error::Code::Internal, "review timeout"))??
            };

            let rendered = match format.as_str() {
                "markdown" | "md" => report.presentation.as_ref().ok_or_else(|| error::err(error::Code::Internal, "missing engine presentation"))?.markdown.clone(),
                "json" => serde_json::to_string_pretty(&report).map_err(|_| {
                    error::err(error::Code::Internal, "report serialization failed")
                })?,
                _ => return Err(error::err(error::Code::QueueInvalid, "unknown output format")),
            };
            match out {
                Some(path) => std::fs::write(&path, rendered)
                    .map_err(|_| error::err(error::Code::Internal, "could not write report"))?,
                None => println!("{rendered}"),
            }
            Ok(())
        }
    }
}

fn load_json<T: serde::de::DeserializeOwned>(path: &PathBuf, what: &str) -> error::Result<T> {
    let bytes = std::fs::read(path)
        .map_err(|_| error::err(error::Code::QueueInvalid, format!("could not read {what}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| error::err(error::Code::QueueInvalid, format!("invalid {what} JSON")))
}

fn supervised_progress(host: &HostConfig) -> bool {
    host.progress_based_timeout && std::env::var_os("INKSPECT_INDEX_PROGRESS_FILE").is_some()
}
