//! End-to-end review pipeline: clone -> diff -> retrieve -> review
//! -> verify -> (optional) publish inline comments.
//!
//! This is the orchestration layer. Each step lives in its own module; this
//! file selects the request planning policy and publishes the final report.

use std::path::Path;

use crate::config::{HostConfig, ReviewJob};
use crate::domain::{IgnoreSnapshot, Report, ReviewExclusions, SourceRevision};
use crate::error::{Code, Result};
use crate::git::{self, DiffSummary};
use crate::github::GitHub;
use crate::ignore::{self, IgnorePolicy};
use crate::model::ReviewModel;
use crate::prompts;
use crate::retrieval::cohere::Bedrock;
use crate::retrieval::qdrant::Qdrant;
use crate::retrieval::{Pipeline as Retrieval, Schema, SourceVerifier};
use crate::{review, sandbox};

mod incremental;

// Use the actual previous-head patch as the primary input. Bring back just the
// PR hunks needed to check diagnoses outside it. Open threads from older
// reports may have only a path, so retain their historical hunks on that path.
fn followup_diff(mut delta: DiffSummary, cumulative: &DiffSummary, scope: &crate::config::FollowupScope,
    threads: &[crate::config::PriorFinding]) -> DiffSummary {
    for file in &cumulative.files {
        let sites: Vec<_> = scope.previous_findings.iter().filter_map(|finding|
            finding.current_location.as_ref().filter(|loc| loc.path == file.path)).collect();
        let unmapped_thread = threads.iter().any(|thread| thread.path == file.path &&
            !scope.previous_findings.iter().any(|f| f.title == thread.title && f.reason == thread.reason &&
                f.current_location.as_ref().is_some_and(|loc| loc.path == file.path)));
        if sites.is_empty() && !unmapped_thread { continue; }
        let existing = delta.files.iter().position(|f| f.path == file.path);
        // Unchanged context in the latest patch carries no addition ID. Keep
        // the original PR addition available for a mapped confirmation.
        let missing: Vec<_> = sites.into_iter().filter(|loc| !existing.is_some_and(|i| {
            let patch = &delta.files[i].hunk_text;
            review::visible_addition(patch, loc.start_line) && review::visible_addition(patch, loc.end_line)
        })).collect();
        if missing.is_empty() && !unmapped_thread { continue; }
        let mut index = existing;
        for part in crate::review_batches::hunk_fragments(file, 4096) {
            let Some(edit) = part.edits.first() else { continue };
            let first = edit.target_start;
            let end = first.saturating_add(edit.target_lines);
            if edit.target_lines == 0 || (!unmapped_thread &&
                !missing.iter().any(|loc| loc.start_line < end && first <= loc.end_line)) { continue; }
            if let Some(i) = index {
                let primary = &mut delta.files[i];
                if !missing.iter().any(|loc| loc.start_line < end && first <= loc.end_line)
                    && git::selected_lines(&primary.hunk_text, first, end - 1).is_some() { continue; }
                primary.edits.extend(part.edits);
                primary.hunk_text.push_str(&part.hunk_text);
            } else {
                index = Some(delta.files.len());
                delta.files.push(part);
            }
        }
    }
    delta
}

/// Verifies candidate chunks by reading them from the pinned head in the clone.
struct CloneVerifier<'a> {
    repo_dir: &'a Path,
    head_sha: &'a str,
    token: &'a str,
}

impl SourceVerifier for CloneVerifier<'_> {
    fn read(&self, path: &str, start: u32, end: u32) -> Result<Option<String>> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(git::read_range(
                self.repo_dir,
                self.head_sha,
                path,
                start,
                end,
                self.token,
            ))
        })
    }
}

/// Run the whole review for one job. Returns the final report.
///
/// `repo_dir_override`, when provided, points at an already-prepared bare clone
/// that contains both the base and head commits. It skips the sandbox clone,
/// which is useful for fast local iteration; production runs pass `None`.
pub async fn run(
    host: &HostConfig,
    job: &ReviewJob,
    repo_dir_override: Option<std::path::PathBuf>,
) -> Result<Report> {
    job.validate()?;
    if host.review_strategy != crate::config::ReviewStrategy::Current && !host.token_planned_review {
        return Err(crate::error::err(Code::QueueInvalid, "review strategy requires token planning"));
    }

    // Resolve credentials. Prefer the GitHub App's own identity (installation
    // token) so clones and PR comments are attributed to the App; fall back to
    // explicit read/write tokens from the environment.
    let (read_token, write_token) =
        match crate::github_app::installation_token(&job.owner, &job.repo).await? {
            Some(app) => {
                tracing::info!("using GitHub App installation token");
                let write = if app.can_write_pulls {
                    Some(app.token.clone())
                } else {
                    None
                };
                (app.token, write)
            }
            None => {
                let read = std::env::var("INKSPECT_GITHUB_READ_TOKEN")
                    .map_err(|_| crate::error::err(Code::GitHub, "missing read token"))?;
                let write = std::env::var("INKSPECT_GITHUB_WRITE_TOKEN").ok();
                (read, write)
            }
        };

    // Re-verify the PR snapshot against GitHub before doing any work.
    let gh = GitHub::with_tokens(read_token.clone(), write_token)?;
    crate::telemetry::record(serde_json::json!({"kind":"source.snapshot.started"}))?;
    let snapshot = gh.verify_snapshot(job).await?;
    if snapshot.merge_base_sha != job.base_sha || snapshot.head_sha != job.head_sha {
        return Err(crate::error::err(Code::GitHubChanged, "snapshot drifted"));
    }

    crate::telemetry::record(serde_json::json!({"kind":"source.snapshot.completed"}))?;
    crate::telemetry::record(serde_json::json!({"kind":"source.clone.started"}))?;
    // Step 1: clone into the sandbox (or reuse a prepared clone for iteration).
    let token = read_token;
    let _clone_guard;
    let repo_dir = match repo_dir_override {
        Some(dir) => {
            tracing::info!("using prepared clone directory, skipping sandbox clone");
            dir
        }
        None => {
            let clone = sandbox::clone_pr(&host.sandbox, job, &token).await?;
            let dir = clone.path().to_path_buf();
            _clone_guard = clone; // keep the temp dir alive for the whole run
            dir
        }
    };

    crate::telemetry::record(serde_json::json!({"kind":"source.clone.completed"}))?;
    let report = review_prepared(host, job, &snapshot, &repo_dir, ReviewSource::GitHub(&token)).await?;
    publish(&gh, job, &report).await;
    Ok(report)
}

pub(crate) enum ReviewSource<'a> {
    GitHub(&'a str),
    Mounted(&'a ReviewModel),
}

/// Both entry points pin their snapshot before entering the shared review.
/// Only the authenticated GitHub caller has a publishing capability.
pub(crate) async fn review_prepared(
    host: &HostConfig,
    job: &ReviewJob,
    snapshot: &crate::github::PrSnapshot,
    repo_dir: &Path,
    source: ReviewSource<'_>,
) -> Result<Report> {
    let token = match source {
        ReviewSource::GitHub(token) => token,
        ReviewSource::Mounted(_) => {
            if host.review_strategy != crate::config::ReviewStrategy::Agentic || !host.token_planned_review
                || job.publish_inline_comments || job.followup.is_some()
                || !job.prior_findings.is_empty() {
                return Err(crate::error::err(Code::QueueInvalid, "invalid mounted review configuration"));
            }
            ""
        }
    };
    // Step 2: diff between merge-base and head, scoped by the repository's
    // `.inkspectignore`. The policy comes from the trusted base, never from the
    // reviewed head, and an invalid one stops the run before any model call.
    let policy = ignore::load(repo_dir, &job.base_sha, token).await?;
    // The full diff, JSON envelopes and symbol index coexist while planning.
    // Bound raw source reads using the worker's configured memory allowance.
    let source_bytes = host.token_planned_review.then(|| u64::from(host.sandbox.memory_mib).saturating_mul(1024 * 1024) / 16);
    let mut review_job = job.clone();
    let (mut diff, excluded_files) = incremental::review_diff(repo_dir, &job.base_sha,
        &job.head_sha, token, policy.as_ref(), source_bytes, &mut review_job.followup).await?;
    if let Some(scope) = review_job.followup.as_ref().filter(|scope| scope.incremental) {
        let paths = scope.previous_findings.iter().filter_map(|f|
            f.current_location.as_ref().map(|loc| loc.path.as_str()))
            .chain(job.prior_findings.iter().map(|f| f.path.as_str())).collect::<std::collections::BTreeSet<_>>();
        if !paths.is_empty() {
            let (history, _) = git::scoped_diff_paths(repo_dir, &job.base_sha, &job.head_sha, token,
                policy.as_ref(), source_bytes, Some(&paths)).await?;
            diff = followup_diff(diff, &history, scope, &job.prior_findings);
        }
    }
    crate::telemetry::record(serde_json::json!({
        "kind":"review.scope", "head":job.head_sha, "base":job.base_sha,
        "previous_review_head":review_job.followup.as_ref().map(|scope| &scope.previous_head),
        "excluded_files":excluded_files,
        "files":diff.files.iter().map(|f| serde_json::json!({"path":f.path,"base_path":f.base_path,
            "kind":f.kind,"limited":f.unknown,"edits":f.edits.iter().map(|e| serde_json::json!({
            "start_line":e.target_start,"lines":e.target_lines})).collect::<Vec<_>>() })).collect::<Vec<_>>()
    }))?;
    if excluded_files > 0 {
        tracing::info!(excluded_files, "changed files excluded by .inkspectignore");
    }
    if diff.files.is_empty() {
        tracing::info!("no reviewable changes in diff");
    }

    // Step 3: RAG retrieval + rerank (best-effort; absence is non-fatal).
    let target = job.target_revision();
    let mut base = target.clone();
    base.revision_id = job.base_sha.clone();
    // Invariant: base and target must name the same repository.
    if !base.same_repository(&target) {
        return Err(crate::error::err(Code::Internal, "base/target repo mismatch"));
    }

    let exclusions = policy.as_ref().map(|p| ReviewExclusions {
        excluded_files,
        ignore: IgnoreSnapshot {
            revision: base.clone(),
            digest: p.digest.clone(),
        },
    });
    // The policy excluded every changed file, so nothing is left to review:
    // skip retrieval and the model. The journal entry lets the API settle the
    // run at zero cost.
    if diff.files.is_empty() {
        if let Some(all_excluded) = exclusions.clone().filter(|e| e.excluded_files > 0) {
            crate::telemetry::record(
                serde_json::json!({"kind": "model.skipped", "reason": "all_changes_excluded"}),
            )?;
            let mut report = review::excluded_report(
                &job.run_id,
                &target,
                &base,
                match source {
                    ReviewSource::Mounted(model) => model.provider(),
                    ReviewSource::GitHub(_) => "bedrock",
                },
                &host.model_id,
                all_excluded,
            );
            if host.review_language == crate::config::ReviewLanguage::PullRequest {
                // No model is called for an entirely excluded PR. Use the author's
                // own title and the policy/counts rather than infer a language here.
                report.locale = crate::review_locale::ReviewLocale::no_linguistic_content();
                report.summary = review::sanitize_text(&snapshot.title, 400);
                report.presentation_notes.clear();
            }
            report.run.review_notes = job.review_notes.clone();
            crate::render::attach_with_direction(&mut report, host.diagram_direction);
            crate::telemetry::record(serde_json::json!({"kind":"report.ready"}))?;
            return Ok(report);
        }
    }

    if let Some(policy) = &policy {
        review_job.finding_feedback.retain(|item| !policy.excluded(&item.finding.path)
            && item.current_location.as_ref().is_none_or(|loc| !policy.excluded(&loc.path)));
    }
    if let Some(scope) = &mut review_job.followup {
        if let Some(policy) = &policy {
            scope.ranges.retain(|loc| !policy.excluded(&loc.path));
            scope.previous_findings.retain(|old| !policy.excluded(&old.path)
                && old.current_location.as_ref().is_none_or(|loc| !policy.excluded(&loc.path)));
        }
    }
    review_job.followup = review_job.followup.filter(|scope| scope.incremental || scope.covered_by(&diff));
    review_job.review_rules = crate::review_rules::Rules::load(repo_dir, &job.base_sha, token, &diff.files, policy.as_ref()).await?;
    if matches!(source, ReviewSource::GitHub(_)) {
        review_job.knowledge_matches = crate::workspace_knowledge::retrieve(host, &diff.files, &mut review_job.workspace_knowledge).await?;
    }
    let job = &review_job;
    if host.token_planned_review {
        let context = match source {
            // Source tools read the pinned trees directly without an external index.
            ReviewSource::Mounted(_) if !host.require_indexed_context => Ok((Vec::new(), None)),
            _ => retrieve(host, job, &diff, &target, repo_dir, token, policy.as_ref()).await,
        };
        let (retrieved, scoped) = match context {
            Ok(context) => context,
            Err(e) => {
                crate::telemetry::record(serde_json::json!({"kind":"review.retrieval_failed"}))?;
                if host.require_indexed_context {
                    crate::telemetry::record(serde_json::json!({"kind":"model.skipped","reason":"required_context_unavailable"}))?;
                    return Err(e);
                }
                (Vec::new(), None)
            }
        };
        let sources = scoped.as_ref().map(|c| c.source_ranges()).unwrap_or_else(|| retrieved.iter().map(|r|
            serde_json::json!({"path":r.path,"start_line":r.start_line,"end_line":r.end_line})).collect());
        crate::telemetry::record(serde_json::json!({"kind":"review.context","revision":job.head_sha,"sources":sources}))?;
        let hosted_model;
        let model = match source {
            ReviewSource::Mounted(model) => model,
            ReviewSource::GitHub(_) => {
                hosted_model = ReviewModel::new(&host.model_region, &host.model_id, host.model_max_output_tokens).await?.with_review_cache(host);
                &hosted_model
            }
        };
        let contextual_documents = scoped.as_ref().map_or(0, |c| c.documents.len());
        if let Some(c) = &scoped {
            diff.files.retain(|f| !c.documents.contains(&f.path));
            crate::telemetry::record(serde_json::json!({"kind":"review.pr_index","document_paths":contextual_documents,"primary_paths":diff.files.len()}))?;
        }
        let mut report = crate::review_batches::run_with_context(model, host, job, &snapshot.title, &snapshot.body, &diff, &retrieved, &target, &base, scoped.as_ref(), Some(&crate::review_batches::priority::PinnedHead {dir: repo_dir, token, policy: policy.as_ref()})).await?;
        if contextual_documents > 0 {
            report.presentation_notes.push(crate::review_locale::fill(&report.locale.labels().documents, &[("count", &contextual_documents.to_string())]));
        }
        let mut report = review::with_exclusions(report, exclusions);
        report.run.review_notes = job.review_notes.clone();
        crate::render::attach_with_direction(&mut report, host.diagram_direction);
        crate::telemetry::record(serde_json::json!({"kind":"report.ready"}))?;
        return Ok(report);
    }

    // Reserve the diff, instructions and review notes before allocating RAG.
    // This is the existing host byte ceiling, not an estimated token count.
    let nonce = prompts::new_nonce();
    let system = prompts::review_system_prompt(&nonce, host.review_language);
    let notes_json = serde_json::to_value(&job.review_notes).unwrap_or(serde_json::Value::Null);
    let limit = host.best_effort_review_bytes.unwrap_or(host.model_max_request_bytes);
    let original_files = diff.files.len();
    let make_message = |files: &[git::ChangedFile], context: &[crate::retrieval::Retrieved], prior: &[crate::config::PriorFinding]| {
        prompts::user_message_with_links(&nonce, &snapshot.title, &snapshot.body, files, files, context, &notes_json, prior, None, None, Some(job))
    };
    let mut prior = job.prior_findings.as_slice();
    let mut without_context = make_message(&diff.files, &[], prior);
    while !prior.is_empty() && limit > 0 && system.len() + without_context.len() + 4096 > limit {
        prior = &prior[..prior.len() - 1];
        without_context = make_message(&diff.files, &[], prior);
    }
    if host.best_effort_review_bytes.is_some() && system.len() + without_context.len() + 4096 > limit {
        fit_changed_files(&mut diff.files, limit, |files| {
            system.len() + make_message(files, &[], &[]).len() + 4096
        });
        without_context = make_message(&diff.files, &[], prior);
        if original_files > 0 && diff.files.is_empty() {
            return Err(crate::error::err(Code::Model, "no changed file fits the review request"));
        }
    }
    let mut retrieval_host = host.clone();
    retrieval_host.retrieval.content_bytes = crate::retrieval::review::available_bytes(
        host.retrieval.content_bytes, limit, system.len() + without_context.len() + 4096,
    );
    let retrieved = match retrieve(&retrieval_host, job, &diff, &target, repo_dir, token, policy.as_ref())
        .await
    {
        Ok((r, _)) => r,
        Err(e) => {
            crate::telemetry::record(serde_json::json!({"kind":"review.retrieval_failed"}))?;
            if host.require_indexed_context { return Err(e); }
            // Optional retrieval preserves the existing best-effort behavior.
            tracing::warn!(error = %e, "retrieval skipped");
            Vec::new()
        }
    };

    crate::telemetry::record(serde_json::json!({"kind":"review.context", "revision":job.head_sha,
        "sources":retrieved.iter().map(|r| serde_json::json!({"path":r.path,"start_line":r.start_line,
            "end_line":r.end_line})).collect::<Vec<_>>() }))?;

    // Step 4: the single hardened model call.
    let model = ReviewModel::new(&host.model_region, &host.model_id, host.model_max_output_tokens)
        .await?;
    let user = make_message(&diff.files, &retrieved, prior);
    let request_bytes = system.len() + user.len() + 4096;
    let reserved = host.model_input_allowance as u128 * host.input_nano_usd as u128
        + host.model_max_output_tokens.max(0) as u128 * host.output_nano_usd as u128;
    if host.best_effort_review_bytes.is_some() {
        crate::telemetry::record(serde_json::json!({
            "kind": "review.estimate", "allowance_cost_nano_usd": reserved.to_string(),
            "budget_nano_usd": host.budget_nano_usd, "request_bytes": request_bytes,
            "request_limit_bytes": limit, "selected_files": diff.files.len(), "total_files": original_files,
        }))?;
        if request_bytes > limit {
            return Err(crate::error::err(Code::Model, "review request limit exceeded"));
        }
    } else if host.budget_nano_usd > 0 && reserved > host.budget_nano_usd as u128 {
        return Err(crate::error::err(Code::ReviewBudget, "review inference budget exceeded"));
    } else if host.budget_nano_usd > 0 && (host.model_input_allowance == 0
        || host.model_max_output_tokens <= 0
        || request_bytes > limit) {
        return Err(crate::error::err(Code::Model, "model budget or request limit exceeded"));
    }
    let raw = model.review(&system, &user, job, host.review_language, None).await?;
    let resolutions = review::verified_resolutions(prior, &diff, &raw);

    // Verify + assemble the report.
    let report = review::build_report(
        &job.run_id,
        &target,
        &base,
        model.provider(),
        model.model_id(),
        &diff,
        raw,
        Some(job),
    );
    let mut report = review::with_exclusions(report, exclusions);
    if diff.files.len() < original_files {
        crate::telemetry::record(serde_json::json!({"kind":"review.coverage_gap","reason":"omitted_files",
            "count":original_files - diff.files.len()}))?;
        report.run.coverage_complete = false;
        if matches!(report.decision, crate::domain::Decision::ReadyForReview) {
            report.decision = crate::domain::Decision::NeedsEvidence;
        }
        report.presentation_notes.push(crate::review_locale::fill(&report.locale.labels().limited, &[("reviewed", &diff.files.len().to_string()), ("total", &original_files.to_string())]));
    }
    crate::review_batches::priority::verify_single(&model, host, job, &mut report, &diff, &retrieved, reserved, Some((&snapshot.title, &snapshot.body)), Some(&crate::review_batches::priority::PinnedHead {dir: repo_dir, token, policy: policy.as_ref()})).await?;
    report.resolved_findings = resolutions;
    report.run.review_notes = job.review_notes.clone();
    crate::render::attach_with_direction(&mut report, host.diagram_direction);
    crate::telemetry::record(serde_json::json!({"kind":"report.ready"}))?;
    // Prompt provenance and the complete input are retained in the private
    // model-context capture, separate from the public report.

    Ok(report)
}

/// A file adds one entry to each of the changes and source arrays. Account
/// for both separators and keep looking when a large file does not fit.
fn fit_changed_files<T>(files: &mut Vec<T>, limit: usize, request_size: impl Fn(&[T]) -> usize) {
    let empty = request_size(&[]);
    let mut remaining = limit.saturating_sub(empty);
    let mut separators = 0;
    files.retain(|file| {
        let cost = request_size(std::slice::from_ref(file)) - empty + separators;
        if cost > remaining {
            return false;
        }
        remaining -= cost;
        separators = 2;
        true
    });
}

/// Optional step 5: publish the review to the PR. The summary body is the
/// full Markdown report, including the Mermaid diagram and the change-vs-PR
/// intent line; findings on changed lines also get inline comments. Runs
/// even with zero findings so the PR still gets the summary and diagram.
async fn publish(gh: &GitHub, job: &ReviewJob, report: &Report) {
    if !job.publish_inline_comments {
        return;
    }
    let Some(presentation) = &report.presentation else { return };
    match gh.publish_inline(job, &report.findings, presentation).await {
        Ok(n) => tracing::info!(comments = n, "posted review with {n} inline comment(s)"),
        Err(e) => tracing::warn!(error = %e, "inline publish failed"),
    }
}

fn index_start_receipt(target: &SourceRevision, indexed: Option<&SourceRevision>) -> serde_json::Value {
    serde_json::json!({
        "kind": "review.index.started", "target_revision": target.revision_id,
        "indexed_revision": indexed.filter(|r| r.same_repository(target)).map(|r| &r.revision_id),
    })
}

/// Build the retrieval pipeline and run it. Separated so its errors can be
/// caught and downgraded to a warning by the caller.
async fn retrieve(
    host: &HostConfig,
    job: &ReviewJob,
    diff: &DiffSummary,
    target: &crate::domain::SourceRevision,
    repo_dir: &Path,
    token: &str,
    policy: Option<&IgnorePolicy>,
) -> Result<(Vec<crate::retrieval::Retrieved>, Option<crate::retrieval::pull::Context>)> {
    let rc = &host.retrieval;
    if rc.content_bytes <= 2 || rc.max_files == 0 {
        if host.require_indexed_context { return Err(crate::error::err(Code::Retrieval, "retrieval is required")); }
        return Ok((Vec::new(), None));
    }
    let bedrock = Bedrock::new(
        &rc.region,
        &rc.embed_model,
        &rc.rerank_region,
        &rc.rerank_model,
        rc.dimensions,
        rc.adaptive_document_rate,
    )
    .await?;
    let bedrock = if host.token_planned_review && host.require_indexed_context && host.prepare_review_snapshot {
        bedrock.for_index(rc.index_concurrency, &rc.region)
    } else { bedrock };
    let qdrant = Qdrant::from_env()?;
    let schema = Schema::cohere(rc.dimensions);
    let namespace = crate::retrieval::Namespace::for_revision(target);

    let manifest = qdrant.manifest(&namespace, &schema)?;
    let record_index_start = || crate::telemetry::record(index_start_receipt(
        target, manifest.as_ref().and_then(|m| m.revision.as_ref()),
    ));
    if host.token_planned_review && (!host.require_indexed_context || host.prepare_review_snapshot) {
        let review_manifest = if host.require_indexed_context {
            let mut progress = crate::index_progress::IndexProgress::new();
            let archived = crate::retrieval::indexer::archived_review_base(&qdrant, manifest.as_ref(), target, &schema, &job.base_sha);
            let previous = archived.as_ref().or(manifest.as_ref());
            let delta = crate::retrieval::indexer::review_base(previous, target, &schema, &job.base_sha).is_some();
            crate::telemetry::record(index_start_receipt(
                target, previous.and_then(|m| m.revision.as_ref()),
            ))?;
            let prepared = crate::retrieval::indexer::review_snapshot(
                repo_dir, target, &schema, &bedrock, &qdrant, token, policy,
                &mut progress, host.index_max_input_bytes, previous, &job.base_sha,
            ).await?;
            crate::telemetry::record(serde_json::json!({"kind":"review.index",
                "revision":job.head_sha,"reused":progress.embedded == 0,"chunks":progress.chunks,
                "delta":delta,"files_processed":progress.scan.processed,"embedded":progress.embedded,"reused_chunks":progress.reused}))?;
            Some(prepared)
        } else {
            if let Some(m) = &manifest {
                crate::telemetry::record(serde_json::json!({"kind":"review.index",
                    "revision":m.revision.as_ref().map(|r| &r.revision_id),
                    "stale":m.revision.as_ref() != Some(target), "reused":true}))?;
            }
            None
        };
        if host.review_strategy == crate::config::ReviewStrategy::Agentic
            && rc.queries > 0 && rc.candidates > 0
        {
            let context = crate::retrieval::pull::semantic::prepare(
                job, &diff.files, rc, host.index_max_input_bytes, schema,
                review_manifest.or(manifest), qdrant, bedrock,
            ).await?;
            return Ok((Vec::new(), Some(context)));
        }
        let verifier = CloneVerifier { repo_dir, head_sha: &job.head_sha, token };
        let pipeline = Retrieval { config: rc, schema: schema.clone(), embedder: &bedrock,
            reranker: &bedrock, qdrant: &qdrant, verifier: &verifier, ignore: policy };
        if let Some(context) = crate::retrieval::pull::retrieve(&pipeline,&bedrock,job,&diff.files,
            review_manifest.as_ref().or(manifest.as_ref()),&review_focus(job),
            host.review_strategy.uses_reviewer(job),host.index_max_input_bytes).await? {
            return Ok((Vec::new(), Some(context)));
        }
        if let Some(prepared) = review_manifest {
            let snippets = pipeline.enrich_snapshot(target, &review_focus(job), &diff.files, &prepared)?;
            return Ok((snippets, None));
        }
    }
    let needs_index = manifest.as_ref().is_none_or(|m| host.require_indexed_context && m.revision.as_ref() != Some(target));
    if needs_index {
        if job.auto_review && (!host.token_planned_review || host.require_indexed_context) {
            tracing::info!("no index and auto-review enabled; indexing repository before review");
            let mut progress = crate::index_progress::IndexProgress::new();
            record_index_start()?;
            let indexed = crate::retrieval::indexer::index_repository(
                repo_dir,
                &job.head_sha,
                target,
                &schema,
                &bedrock,
                &qdrant,
                token,
                policy,
                &mut progress,
                host.index_max_input_bytes,
            )
            .await?;
            crate::telemetry::record(serde_json::json!({"kind":"review.index", "revision":job.head_sha,
                "reused":false, "chunks":indexed,"scan":progress.scan}))?;
            tracing::info!(chunks = indexed, "repository indexed");
        } else {
            if host.require_indexed_context { return Err(crate::error::err(Code::Retrieval, "current repository index required")); }
            tracing::info!("no index and auto-review disabled; reviewing without RAG");
            return Ok((Vec::new(), None));
        }
    }

    if !needs_index {
        crate::telemetry::record(serde_json::json!({"kind":"review.index", "revision":manifest.as_ref().and_then(|m|m.revision.as_ref()).map(|r|&r.revision_id), "reused":true}))?;
    }
    let verifier = CloneVerifier {
        repo_dir,
        head_sha: &job.head_sha,
        token,
    };
    let pipeline = Retrieval {
        config: rc,
        schema,
        embedder: &bedrock,
        reranker: &bedrock,
        qdrant: &qdrant,
        verifier: &verifier,
        ignore: policy,
    };
    let focus = review_focus(job);
    let context = if host.require_indexed_context { pipeline.enrich_current(target, &focus, &diff.files) }
    else { pipeline.enrich(target, &focus, &diff.files) }?;
    Ok((context, None))
}

/// A short, bounded focus string built from (untrusted but length-limited)
/// review notes. Used only to steer retrieval queries.
fn review_focus(job: &ReviewJob) -> String {
    let mut s = String::from("Review the pull request changes");
    for n in &job.review_notes {
        s.push('\n');
        s.push_str(&n.body);
    }
    crate::retrieval::bounded(&s, 1800)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_inputs_keep_new_patch_and_only_the_needed_historical_sites() {
        let changed = |path: &str, line: u32, value: &str| git::ChangedFile {
            kind: "modified".into(), path: path.into(), base_path: path.into(), unknown: false,
            hunk_text: format!("@@ -{line} +{line} @@\n-before\n+{value}\n"),
            excerpt: value.into(),
            edits: vec![git::LineEdit { base_start:line, base_lines:1, target_start:line, target_lines:1 }],
        };
        let mut old = changed("old.rs", 5, "known issue");
        old.hunk_text.push_str(&changed("old.rs", 100, "unrelated change").hunk_text);
        let cumulative = DiffSummary { files: vec![changed("unrelated.rs", 1, "old"), old,
            changed("active.rs", 1, "old hunk in the active file")] };
        let scope = serde_json::from_value(serde_json::json!({
            "incremental":true,"previous_head":"a".repeat(40),"ranges":[],
            "previous_findings":[{"path":"old.rs","title":"Known","reason":"Known reason",
                "current_location":{"path":"old.rs","start_line":5,"end_line":5}}]
        })).unwrap();
        let delta = DiffSummary {files:vec![changed("active.rs", 80, "new edit"),
            changed("reverted.rs", 6, "restored to the PR base")]};
        let scoped = followup_diff(delta, &cumulative, &scope, &[]);
        assert_eq!(scoped.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["active.rs", "reverted.rs", "old.rs"]);
        assert!(!scoped.files[0].hunk_text.contains("old hunk"));
        assert!(scoped.files[2].hunk_text.contains("known issue"));
        assert!(!scoped.files[2].hunk_text.contains("unrelated change"));
    }

    #[test]
    fn historical_site_in_delta_context_keeps_its_original_addition() {
        let file = |header: &str, body: &str| git::ChangedFile {
            kind:"modified".into(),path:"service.rs".into(),base_path:"service.rs".into(),
            unknown:false,edits:vec![git::parse_hunk_header(header).unwrap()],
            hunk_text:format!("@@ {header}\n{body}\n"),excerpt:String::new(),
        };
        let delta = DiffSummary {files:vec![file("-1,2 +1,2 @@"," pending()\n-old()\n+new()")]};
        let cumulative = DiffSummary {files:vec![file("-1 +1 @@","-before()\n+pending()")]};
        let scope = serde_json::from_value(serde_json::json!({
            "incremental":true,"previous_head":"a".repeat(40),
            "ranges":[{"path":"service.rs","start_line":2,"end_line":2}],
            "previous_findings":[{"path":"service.rs","title":"Known","reason":"Original issue",
                "current_location":{"path":"service.rs","start_line":1,"end_line":1}}]
        })).unwrap();
        let scoped = followup_diff(delta, &cumulative, &scope, &[]);
        let text = &scoped.files[0].hunk_text;
        assert!(review::visible_addition(text,1) && review::visible_addition(text,2));
        assert!(!scope.includes("service.rs",1));
    }

    #[test]
    fn indexing_receipt_only_identifies_a_manifest_from_the_target_repository() {
        let target = SourceRevision { tenant_id: "workspace".into(), repository_id: "17".into(),
            revision_id: "b".repeat(40), ..Default::default() };
        let prior = SourceRevision { revision_id: "a".repeat(40), ..target.clone() };
        let receipt = index_start_receipt(&target, Some(&prior));
        assert_eq!(receipt["target_revision"], target.revision_id);
        assert_eq!(receipt["indexed_revision"], prior.revision_id);
        let foreign = SourceRevision { repository_id: "18".into(), ..prior };
        assert!(index_start_receipt(&target, Some(&foreign))["indexed_revision"].is_null());
        assert!(index_start_receipt(&target, None)["indexed_revision"].is_null());
    }

    #[test]
    fn oversized_review_keeps_later_files_that_fit_the_serialized_prompt() {
        let file = |path: &str, hunk: String| git::ChangedFile {
            path: path.into(), base_path: path.into(), kind: "modified".into(),
            edits: vec![], unknown: false, hunk_text: hunk, excerpt: String::new(),
        };
        let first = file("first.rs", "\"\\\n".repeat(10));
        let last = file("last.rs", "é".repeat(10));
        let size = |files: &[git::ChangedFile]| {
            prompts::user_message("nonce", "title", "", files, files, &[], &serde_json::json!([]), &[]).len()
        };
        let exact = size(&[first.clone(), last.clone()]);
        let mut files = vec![first, file("huge.rs", "x".repeat(1_500_001)), last];
        fit_changed_files(&mut files, exact, size);
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["first.rs", "last.rs"]);
        assert_eq!(size(&files), exact);
        fit_changed_files(&mut files, exact - 1, size);
        assert_eq!(files.len(), 1);
    }
}
