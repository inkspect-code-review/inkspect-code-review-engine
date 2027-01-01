//! Trusted engine configuration and the per-job review request.
//!
//! Two trust tiers, mirroring the Go engine:
//!   * `HostConfig` is operator-owned (sandbox image, resource limits, model
//!     profile, AWS region, Qdrant endpoint). It is never influenced by a job.
//!   * `ReviewJob` is the per-PR request. Repository-derived strings inside it
//!     (owner, repo, review notes) are treated as UNTRUSTED data downstream.
//!
//! Credentials (GitHub installation token, AWS credentials, Qdrant api-key)
//! live in the process environment / AWS credential chain, never in a job
//! payload and never echoed into logs or errors.

use serde::{Deserialize, Serialize};

use crate::error::{err, Code, Result};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewLanguage {
    #[default]
    English,
    PullRequest,
}

/// Strategies for pull-request reviews. Never read from the PR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStrategy {
    #[default]
    Current,
    Classic,
    Agentic,
}

impl ReviewStrategy {
    /// The agentic protocol carries historical diagnoses and resolution evidence.
    /// The classic baseline still delegates those jobs to the standard pipeline.
    pub(crate) fn uses_reviewer(self, job: &ReviewJob) -> bool {
        match self {
            Self::Agentic => true,
            Self::Classic => job.followup.is_none() && job.prior_findings.is_empty(),
            Self::Current => false,
        }
    }
}

/// Operator-selected Responses model for independent verification. Only
/// available through a worker's authenticated loopback model transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgenticVerifier {
    pub model_id: String,
    pub region: String,
    pub pricing: crate::review_focus::Pricing,
    /// Alternate routes identified by the local broker's request ID tags.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub receipt_pricing: std::collections::BTreeMap<String, crate::review_focus::Pricing>,
    /// Stop starting calls after this much verifier spend across the entire PR.
    pub start_nano_usd: u64,
}

impl AgenticVerifier {
    pub(crate) fn pricing_for(&self, request_id: Option<&str>) -> &crate::review_focus::Pricing {
        let Some(id) = request_id else { return &self.pricing };
        // A broker can tag a route and a model. Prefer the most specific
        // complete tag, leaving ordinary untagged receipts on the default.
        id.rmatch_indices(':')
            .filter(|(at, _)| *at > 0 && *at + 1 < id.len())
            .find_map(|(at, _)| self.receipt_pricing.get(&id[..at]))
            .unwrap_or(&self.pricing)
    }

    pub(crate) fn tariffs(&self) -> impl Iterator<Item = &crate::review_focus::Pricing> {
        std::iter::once(&self.pricing).chain(self.receipt_pricing.values())
    }
}

/// Operator-owned configuration. Loaded once at startup from a trusted file
/// and/or environment; a job can never override any of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    #[serde(default)]
    pub review_strategy: ReviewStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agentic_verifier: Option<AgenticVerifier>,
    #[serde(default)]
    pub review_language: ReviewLanguage,
    #[serde(default)]
    pub diagram_direction: crate::domain::DiagramDirection,
    /// AWS region for the review model (Bedrock Converse).
    pub model_region: String,
    /// Inference-profile model id for the single review call, e.g.
    /// "global.openai.gpt-6-sol" or "eu.anthropic.claude-sonnet-...".
    pub model_id: String,
    /// Hard cap on output tokens for the single review call.
    pub model_max_output_tokens: i32,
    /// Overall deadline (seconds) for the whole job.
    pub timeout_seconds: u64,
    /// Let the supervising worker time out stalled operations using durable progress.
    #[serde(default)]
    pub progress_based_timeout: bool,
    #[serde(default)]
    pub model_input_allowance: u64,
    #[serde(default)]
    pub model_max_request_bytes: usize,
    #[serde(default)]
    pub input_nano_usd: u64,
    #[serde(default)]
    pub output_nano_usd: u64,
    #[serde(default)]
    pub budget_nano_usd: u64,
    /// Continue metered review batches beyond the operation budget. Per-request limits still apply.
    #[serde(default)]
    pub allow_review_overage: bool,
    /// For PR reviews, fit changed files to this request size and record the
    /// estimated cost without enforcing the monetary budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_effort_review_bytes: Option<usize>,
    /// Plan PR review requests against the selected model and combine all parts.
    #[serde(default)]
    pub token_planned_review: bool,
    /// Start optional focused PR inference only below this cumulative model spend.
    #[serde(default)]
    pub focus_start_nano_usd: u64,
    #[serde(default)]
    pub focus_pricing: Option<crate::review_focus::Pricing>,
    /// Require a current index and successful retrieval; never silently fall back.
    #[serde(default)]
    pub require_indexed_context: bool,
    /// For strict batched reviews, build an index of the pinned PR tree without
    /// publishing it as the active repository index.
    #[serde(default)]
    pub prepare_review_snapshot: bool,
    /// Operator ceiling on embedding input bytes, checked before any index call.
    /// Zero preserves the normal repository limits.
    #[serde(default)]
    pub index_max_input_bytes: usize,
    /// Retrieval (RAG) configuration. Matches the Go `retrieval.Config`.
    pub retrieval: RetrievalConfig,
    /// Sandbox resource limits for the clone container.
    pub sandbox: SandboxConfig,
}

/// Retrieval configuration. Field names and defaults mirror the Go
/// `retrieval.Config` so the Rust engine targets the same Qdrant collection
/// and embedding space.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalConfig {
    /// The embedding gateway tries alternate capacity on throttling. Honor its backoff
    /// without reserving a fixed local token allowance for every successful batch.
    #[serde(default)]
    pub adaptive_document_rate: bool,
    /// Optional parallelism for repository and review indexing. Zero keeps serial execution.
    #[serde(default)]
    pub index_concurrency: usize,
    pub region: String,
    /// Inference-profile embed model, e.g. "eu.cohere.embed-v4:0". The schema
    /// model stored in Qdrant is always the base id "cohere.embed-v4:0".
    pub embed_model: String,
    pub rerank_region: String,
    pub rerank_model: String,
    pub dimensions: u32,
    /// Qdrant vector-search candidates per query (<= 50 in the Go engine).
    pub candidates: usize,
    /// Chat result limit. Reviews rank all candidates and use the global byte budget.
    pub top_n: usize,
    /// Max number of per-changed-file queries.
    pub queries: usize,
    /// Byte budget for the serialized retrieved-context array (including metadata).
    pub content_bytes: usize,
    /// Max retrieved chunks appended to the prompt.
    pub max_files: usize,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        // Matches engine DefaultConfig() + review-bedrock-rag.example.json.
        Self {
            adaptive_document_rate: false,
            index_concurrency: 0,
            region: "eu-west-2".into(),
            embed_model: "eu.cohere.embed-v4:0".into(),
            rerank_region: "eu-central-1".into(),
            rerank_model: "cohere.rerank-v3-5:0".into(),
            dimensions: 1024,
            candidates: 40,
            top_n: 8,
            queries: 8,
            content_bytes: 512_000,
            max_files: 100,
        }
    }
}

/// Sandbox limits for the clone container.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxConfig {
    /// `docker`/`podman` executable path.
    pub runtime: String,
    /// Immutable image id (sha256:...) used to run git inside the sandbox.
    pub image: String,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub pids: u32,
    /// Max on-disk clone size in MiB. Zero disables the per-clone size ceiling.
    pub clone_mib: u64,
    /// Whether to run the clone inside a container (true) or in a hardened
    /// host-side temp dir (false). Both disable hooks, submodules and non-https
    /// protocols; the container additionally removes ambient network access.
    pub containerize: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            runtime: "docker".into(),
            image: String::new(),
            cpu_millis: 2000,
            memory_mib: 2048,
            pids: 256,
            clone_mib: 500,
            containerize: false,
        }
    }
}

/// Per-job review request. Built by the dispatching API from a webhook or a
/// manual dashboard action and handed to the worker.
///
/// `owner`, `repo` and `review_notes` are untrusted strings. The SHAs are
/// validated to be 40-hex before any git operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewJob {
    /// Bound only by the prepared-source entry point. Ordinary jobs cannot
    /// substitute an external namespace through their serialized input.
    #[serde(skip)]
    pub source_origin: Option<(String, String)>,
    /// Review run id; also used as the finding-comment dedup key on GitHub.
    pub run_id: String,
    pub owner: String,
    pub repo: String,
    /// Numeric GitHub repository id, as a decimal string, for namespace hashing.
    pub repository_id: String,
    /// Tenant / organization id for namespace hashing.
    pub tenant_id: String,
    pub pull_number: u64,
    /// Merge-base SHA (review base) — resolved by the API via the compare API.
    pub base_sha: String,
    /// Head SHA (review target).
    pub head_sha: String,
    /// Head branch name, used only for logging/diagnostics (never trusted).
    #[serde(default)]
    pub head_ref: String,
    /// Optional high-level instructions the review should focus on. Untrusted.
    #[serde(default)]
    pub review_notes: Vec<ReviewNote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_findings: Vec<PriorFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed_findings: Vec<DismissedFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finding_feedback: Vec<FindingFeedback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followup: Option<FollowupScope>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_knowledge: Vec<KnowledgePassage>,
    // Populated by the engine from verified Git objects, never from the job input.
    #[serde(skip)]
    pub review_rules: crate::review_rules::Rules,
    #[serde(skip)]
    pub knowledge_matches: crate::workspace_knowledge::Matches,
    /// When true, the engine posts inline comments on the PR (the capability
    /// the Go engine lacks). When false it only returns the report.
    #[serde(default)]
    pub publish_inline_comments: bool,
    /// The organization's automatic-review setting. When true and the
    /// repository has no RAG index yet, the engine indexes it before reviewing.
    /// When false, a missing index just means the review runs without RAG.
    #[serde(default)]
    pub auto_review: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriorFinding {
    pub thread: String,
    pub path: String,
    pub title: String,
    pub reason: String,
    pub suggestion: String,
}

/// A prior dismissal verified by the host for this PR and mapped to this head.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DismissedFinding {
    pub thread: String,
    pub path: String,
    pub start: u32,
    pub end: u32,
    pub title: String,
    pub reason: String,
    pub feedback: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_code: Option<String>,
}

impl DismissedFinding {
    fn valid(&self) -> bool {
        !self.thread.is_empty() && self.thread.len() <= 20 && self.thread.bytes().all(|b| b.is_ascii_digit())
            && !self.path.is_empty() && self.path.len() <= 1024 && self.start > 0 && self.end >= self.start
            && self.title.len() + self.reason.len() <= 6144 && self.feedback.len() <= 8192
            && self.previous_code.as_ref().is_none_or(|s| s.len() <= 4000)
    }
}

/// Target-side edits since the last complete review with the same PR base.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowupScope {
    /// The host verified this revision as a complete review and an ancestor of the target.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incremental: bool,
    pub previous_head: String,
    /// Paths whose target ranges must come from the pinned previous-head diff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derive_ranges_for: Vec<String>,
    #[serde(default)]
    pub previous_findings: Vec<PreviousDiagnosis>,
    pub ranges: Vec<crate::domain::Location>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviousDiagnosis {
    /// Complete original review advice for a historical-only confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<PublishedAdvice>,
    /// Verified target location of the previously reported site, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_location: Option<crate::domain::Location>,
    pub path: String,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedAdvice {
    pub severity: crate::domain::Severity,
    pub suggestion: String,
    pub verification: String,
}

impl FollowupScope {
    pub fn valid(&self) -> bool {
        valid_sha(&self.previous_head)
            && (self.derive_ranges_for.is_empty() || (self.incremental
                && self.derive_ranges_for.len() <= 512
                && self.derive_ranges_for.iter().all(|p| !p.is_empty() && p.len() <= 1024)))
            && self.ranges.len() <= 512 && self.previous_findings.len() <= 200
            && self.previous_findings.iter().all(|f| !f.path.is_empty() && f.path.len() <= 1024
                && f.title.len() + f.reason.len() <= 6144
                && f.published.as_ref().is_none_or(|a| !a.suggestion.is_empty() && !a.verification.is_empty()
                    && a.suggestion.len() + a.verification.len() <= 8192)
                && f.current_location.as_ref().is_none_or(|loc| loc.valid() && loc.path.len() <= 1024))
            && serde_json::to_vec(self).is_ok_and(|bytes| bytes.len() <= 32_768)
            && self.ranges.iter().all(|r|
            !r.path.is_empty() && r.path.len() <= 1024 && r.start_line > 0 && r.end_line >= r.start_line)
    }

    // A previous-head edit may have restored a file to its PR base. If the
    // cumulative diff cannot verify a witness, review the full permitted diff.
    pub fn covered_by(&self, diff: &crate::git::DiffSummary) -> bool {
        self.ranges.iter().all(|range| diff.files.iter().any(|file|
            file.path == range.path && !file.unknown && crate::git::selected_lines(
                &file.hunk_text, range.start_line, range.end_line).is_some()))
    }

    pub fn includes(&self, path: &str, line: u32) -> bool {
        self.ranges.iter().any(|r| r.path == path && r.start_line <= line && line <= r.end_line)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackIntent {
    FalsePositive,
    Fixed,
    Deferred,
    AcceptedRisk,
}

/// Participant feedback about an original revision. Older jobs omit intent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingFeedback {
    pub original_head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<FeedbackIntent>,
    #[serde(flatten)]
    pub finding: DismissedFinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_location: Option<crate::domain::Location>,
}

pub fn valid_feedback(items: &[FindingFeedback]) -> bool {
    items.len() <= 512 && items.iter().all(FindingFeedback::valid)
        && serde_json::to_vec(items).is_ok_and(|bytes| bytes.len() <= 65_536)
}

impl FindingFeedback {
    pub fn valid(&self) -> bool {
        valid_sha(&self.original_head) && self.finding.valid()
            && self.current_location.as_ref().is_none_or(|loc| !loc.path.is_empty() && loc.path.len() <= 1024
                && loc.start_line > 0 && loc.end_line >= loc.start_line)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgePassage {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always_include: bool,
    pub title: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewNote {
    pub author: String,
    pub body: String,
}

fn valid_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s == s.to_ascii_lowercase()
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

impl ReviewJob {
    /// Validate the untrusted fields before any side effect. Fails closed.
    pub fn validate(&self) -> Result<()> {
        if self.run_id.is_empty() || self.run_id.len() > 200 {
            return Err(err(Code::QueueInvalid, "invalid run id"));
        }
        if !valid_name(&self.owner) || !valid_name(&self.repo) {
            return Err(err(Code::QueueInvalid, "invalid repository reference"));
        }
        if self.repository_id.is_empty()
            || !self.repository_id.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(err(Code::QueueInvalid, "invalid repository id"));
        }
        if self.tenant_id.is_empty() || self.tenant_id.len() > 200 {
            return Err(err(Code::QueueInvalid, "invalid tenant id"));
        }
        if self.pull_number < 1 || self.pull_number > 2_147_483_647 {
            return Err(err(Code::QueueInvalid, "invalid pull number"));
        }
        if !valid_sha(&self.base_sha) || !valid_sha(&self.head_sha) {
            return Err(err(Code::QueueInvalid, "invalid commit sha"));
        }
        if self.prior_findings.len() > 20 || self.prior_findings.iter().any(|f|
            f.thread.is_empty() || f.thread.len() > 20 || !f.thread.bytes().all(|b| b.is_ascii_digit())
            || f.path.len() > 1024 || f.title.len() + f.reason.len() + f.suggestion.len() > 4096) {
            return Err(err(Code::QueueInvalid, "invalid prior findings"));
        }
        if self.followup.as_ref().is_some_and(|scope| !scope.valid()) {
            return Err(err(Code::QueueInvalid, "invalid follow-up scope"));
        }
        if self.dismissed_findings.len() > 20 || self.dismissed_findings.iter().any(|f| !f.valid())
            || !valid_feedback(&self.finding_feedback) {
            return Err(err(Code::QueueInvalid, "invalid finding feedback"));
        }
        if self.workspace_knowledge.len() > 100 || self.workspace_knowledge.iter().any(|d| d.title.len() > 500)
            || self.workspace_knowledge.iter().map(|d| d.content.len()).sum::<usize>() > 96_000 {
            return Err(err(Code::QueueInvalid, "workspace knowledge exceeds review limits"));
        }
        if self.review_notes.len() > 5 {
            return Err(err(Code::QueueInvalid, "too many review notes"));
        }
        let mut note_bytes = 0usize;
        for n in &self.review_notes {
            if !valid_name(&n.author) {
                return Err(err(Code::QueueInvalid, "invalid review note author"));
            }
            note_bytes += n.body.len();
            if n.body.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
                return Err(err(Code::QueueInvalid, "invalid review note body"));
            }
        }
        if note_bytes > 2000 {
            return Err(err(Code::QueueInvalid, "review notes too long"));
        }
        Ok(())
    }

    /// The immutable review-target revision identity used for namespace and
    /// chunk hashing. Provider/instance literals match the Go engine.
    pub fn target_revision(&self) -> crate::domain::SourceRevision {
        crate::domain::SourceRevision {
            tenant_id: self.tenant_id.clone(),
            provider: self.source_origin.as_ref().map_or_else(|| "github".into(), |s| s.0.clone()),
            provider_instance: self.source_origin.as_ref().map_or_else(|| "github.com".into(), |s| s.1.clone()),
            repository_id: self.repository_id.clone(),
            revision_id: self.head_sha.clone(),
        }
    }
}
