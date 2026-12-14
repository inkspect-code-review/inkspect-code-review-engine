//! Review model transport, input counting and strict response parsing.
//!
//! Each inference receives a system prompt and a bounded untrusted payload,
//! and returns a JSON object with findings and presentation data.
//!
//! The system message carries all instructions; the user message carries all
//! untrusted data wrapped in a per-call nonce (see `crate::prompts`). The
//! response is decoded strictly: unknown fields are rejected, the shape is
//! validated, and a malformed response is NOT re-fed to the model (no repair
//! loop that could amplify an injection).

use aws_sdk_bedrockruntime::operation::RequestId;
use aws_sdk_bedrockruntime::types::{
    ContentBlock, ConversationRole, InferenceConfiguration, Message, StopReason,
    SystemContentBlock,
};
use aws_sdk_bedrockruntime::Client;
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use serde::Deserialize;

use crate::domain::Severity;
use crate::error::{err, Code, Result};

/// A raw finding exactly as the model emits it (before engine verification).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawFinding {
    pub title: String,
    pub severity: Severity,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub reason: String,
    pub suggestion: String,
    pub verification: String,
    #[serde(default, deserialize_with = "optional_field")]
    pub code_fix: Option<RawCodeFix>,
    #[serde(default, deserialize_with = "optional_field")]
    pub rule_source: Option<crate::review_rules::RuleCitation>,
    #[serde(default, deserialize_with = "optional_field")]
    #[serde(rename = "dismissed_thread")]
    pub _dismissed_thread: Option<String>,
    #[serde(default, deserialize_with = "optional_field")]
    pub continuing_diagnosis: Option<usize>,
    #[serde(default, deserialize_with = "optional_field")]
    pub change_evidence: Option<ChangeEvidence>,
    #[serde(default, deserialize_with = "optional_field")]
    pub evidence_terms: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeEvidence {
    pub path: String,
    pub line: u32,
    pub quote: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawCodeFix {
    /// If omitted, original must cover the exact finding location.
    pub start_line: Option<u32>,
    pub original: Vec<String>,
    pub replacement: Vec<String>,
}

// Malformed optional presentation data must not discard an otherwise valid review.
pub(crate) fn optional_field<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(de: D) -> std::result::Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(de)?;
    Ok(serde_json::from_value(value).ok())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawDiagram {
    pub meaningful: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub view: Option<String>,
    #[serde(default)]
    pub nodes: Vec<RawNode>,
    #[serde(default)]
    pub edges: Vec<RawEdge>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawNode {
    #[serde(default)]
    pub decision: bool,
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub issue: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEdge {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub missing: bool,
}

/// How well the diff matches the PR's stated intent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawAlignment {
    pub level: String,
    pub rationale: String,
}

/// One scored dimension: a 1-5 score, why, and how to reach 5/5.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawScore {
    pub score: u8,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub to_improve: Improvement,
    #[serde(default)]
    pub basis: Option<ScoreBasis>,
}

/// Some final assessments put a separate basis on each improvement.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Improvement {
    Text(String),
    Located(Vec<LocatedImprovement>),
}

impl Default for Improvement {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocatedImprovement {
    pub note: String,
    pub basis: ScoreBasis,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreBasis {
    pub path: String,
    pub line: u32,
}

/// Quality scores for the changed code.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawScores {
    pub code_quality: RawScore,
    pub security: RawScore,
}

/// The single model response.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawReview {
    #[serde(default)]
    pub localization: Option<crate::review_locale::RawLocale>,
    // Populated only by a PR model call with a trusted language preference.
    #[serde(skip)]
    pub locale: crate::review_locale::ReviewLocale,
    pub summary: String,
    /// The model's suggested decision. Advisory only: the engine derives the
    /// authoritative decision from verified findings, so a prompt-injected
    /// value here cannot change the outcome.
    #[allow(dead_code)]
    pub decision: String,
    /// How well the change delivers the PR's stated intent. Optional so an
    /// older prompt/model still parses.
    #[serde(default)]
    pub change_alignment: Option<RawAlignment>,
    /// Code-quality and security scores (1-5) for the changed code.
    #[serde(default, deserialize_with = "optional_field")]
    pub scores: Option<RawScores>,
    pub findings: Vec<RawFinding>,
    #[serde(default)]
    pub resolved_findings: Vec<crate::domain::FindingResolution>,
    #[serde(default, deserialize_with = "optional_field")]
    pub diagram: Option<RawDiagram>,
}

pub struct ReviewModel {
    client: Option<Client>,
    byok: Option<crate::byok::Provider>,
    model_id: String,
    region: String,
    max_output_tokens: i32,
    max_response_bytes: usize,
    review_calls: std::cell::Cell<usize>,
    cache_repeated_system: bool,
    previous_system: std::cell::RefCell<String>,
}

fn response_byte_limit(output_tokens: i32) -> usize {
    // Allow verbose UTF-8/JSON output while bounding the retained provider text.
    (output_tokens.max(0) as usize).saturating_mul(16).clamp(256 * 1024, 8 * 1024 * 1024)
}

impl ReviewModel {
    pub async fn new(region: &str, model_id: &str, max_output_tokens: i32) -> Result<ReviewModel> {
        if let Some(provider) = crate::byok::Provider::from_pipe()? {
            return Ok(Self::from_provider(provider, max_output_tokens));
        }
        let cfg = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.to_string()))
            // An ambiguous paid request must not be automatically replayed.
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .load()
            .await;
        Ok(ReviewModel {
            client: Some(Client::new(&cfg)),
            review_calls: 0.into(),
            cache_repeated_system: false,
            previous_system: Default::default(),
            byok: None,
            model_id: model_id.to_string(),
            region: region.to_string(),
            max_output_tokens,
            max_response_bytes: response_byte_limit(max_output_tokens),
        })
    }

    pub(crate) fn from_provider(provider: crate::byok::Provider, max_output_tokens: i32) -> Self {
        Self {
            client: None,
            model_id: provider.model.clone(),
            region: provider.provider.clone(),
            review_calls: 0.into(),
            cache_repeated_system: false,
            previous_system: Default::default(),
            max_output_tokens: max_output_tokens.min(provider.max_output_tokens),
            max_response_bytes: response_byte_limit(max_output_tokens),
            byok: Some(provider),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_client(client: Client) -> Self {
        Self { client:Some(client),byok:None,model_id:"global.openai.gpt-6.1-sol".into(),
            region:"us-east-1".into(),max_output_tokens:4096,max_response_bytes:256*1024,review_calls:0.into(),cache_repeated_system:false,previous_system:Default::default() }
    }

    // A write can cost more than an uncached token. Only use the checkpoint
    // with an explicitly priced, overage-enabled Bedrock review. Each PR
    // gets its own nonce. Current mode caches only repeated instructions.
    pub fn with_review_cache(mut self, host: &crate::config::HostConfig) -> Self {
        self.cache_repeated_system = self.byok.is_none()
            && self.model_id == "anthropic.claude-sonnet-4-6"
            && host.allow_review_overage
            && host.focus_pricing.as_ref().is_some_and(|p| {
                p.model == self.model_id && p.standard.write > 0 && p.standard.read < p.standard.input
            });
        self
    }

    fn repeat_checkpoint(&self, system: &str) -> bool {
        if !self.cache_repeated_system || system.len() < 5000 {
            return false;
        }
        let mut previous = self.previous_system.borrow_mut();
        if previous.as_str() == system {
            return true;
        }
        system.clone_into(&mut previous);
        false
    }

    pub fn provider(&self) -> &str { self.byok.as_ref().map(|p| p.provider.as_str()).unwrap_or("bedrock") }
    pub fn model_id(&self) -> &str { &self.model_id }

    /// A deployment may expose a model alias without publishing its window. In
    /// that case the provider validates the whole request before inference.
    pub async fn input_limit(&self) -> Result<Option<usize>> {
        let id = self.model_id.split("openai.").last().unwrap_or(&self.model_id);
        let (window, max_input): (usize, usize) = match id {
            "gpt-5.4-mini" => (400_000, 272_000),
            "gpt-5.4" | "gpt-5.5" => (1_050_000, 1_050_000),
            "gpt-6-sol" | "gpt-6-astra" | "gpt-6-luna"
            | "gpt-6.1-sol" | "gpt-6.1-terra" | "gpt-6.2-sol" => (1_050_000, 922_000),
            _ => {
                if let Some(provider) = &self.byok {
                    return provider.input_limit(self.max_output_tokens).await;
                }
                return Ok(None);
            }
        };
        Ok(Some(window.saturating_sub(self.max_output_tokens as usize).min(max_input)))
    }

    pub async fn count_input(&self, system: &str, user: &str) -> Result<Option<usize>> {
        if let Some(provider) = &self.byok { return provider.count_input(system, user).await.map(Some); }
        let message = Message::builder().role(ConversationRole::User)
            .content(ContentBlock::Text(user.into())).build().map_err(|_| err(Code::Model,"invalid count request"))?;
        let input = aws_sdk_bedrockruntime::types::ConverseTokensRequest::builder()
            .system(SystemContentBlock::Text(system.into())).messages(message).build();
        let result = self.client.as_ref().ok_or_else(|| err(Code::Model,"missing token counter"))?
            .count_tokens().model_id(&self.model_id)
            .input(aws_sdk_bedrockruntime::types::CountTokensInput::Converse(input)).send().await;
        match result {
            Ok(out) if out.input_tokens() > 0 => Ok(Some(out.input_tokens() as usize)),
            // Some inference profiles support Converse but have no CountTokens
            // endpoint. The inference endpoint can still validate the exact input.
            Err(e) if matches!(e.raw_response().map(|r| r.status().as_u16()), Some(400 | 403 | 404 | 501)) => Ok(None),
            Err(e) if e.raw_response().is_some_and(|r| r.status().as_u16()==413) => Ok(Some(usize::MAX)),
            _ => Err(err(Code::Model, "model token count unavailable")),
        }
    }

    /// Make a Converse call and return the parsed review.
    pub async fn review(&self, system: &str, user: &str, job: &crate::config::ReviewJob, language: crate::config::ReviewLanguage, pinned: Option<&crate::review_locale::ReviewLocale>) -> Result<RawReview> {
        let mut raw = parse_review(&self.complete(system, user, job).await?)?;
        if let Some(locale) = pinned {
            if raw.localization.as_ref().is_some_and(|other| !other.language.eq_ignore_ascii_case(&locale.language)) {
                return Err(err(Code::Model, "inconsistent language across review parts"));
            }
            raw.locale = locale.clone();
        } else if language == crate::config::ReviewLanguage::PullRequest {
            let supplied = raw.localization.take().ok_or_else(|| err(Code::Model, "missing review localization"))?;
            raw.locale = supplied.into_review_locale().map_err(|_| err(Code::Model, "invalid review localization"))?;
        }
        Ok(raw)
    }

    pub async fn complete(&self, system: &str, user: &str, job: &crate::config::ReviewJob) -> Result<String> {
        self.complete_captured(system, user, job, None, "generation", None, None).await
    }

    pub async fn verify_finding(&self, system: &str, user: &str, job: &crate::config::ReviewJob, finding_id: &str) -> Result<String> {
        // Keep the receipt phase compatible with workers settling earlier reviews.
        self.complete_captured(system, user, job, None, "priority_verification", Some(finding_id), None).await
    }

    // A fresh, stateless call: no generator conversation or claimed verdict is
    // forwarded. Reuse only the authenticated transport (including BYOK).
    pub async fn complete_fix(&self, system: &str, user: &str, job: &crate::config::ReviewJob, attempt: usize, verification: bool) -> Result<String> {
        self.complete_captured(system, user, job, Some(attempt), if verification { "fix_verification" } else { "generation" }, None, None).await
    }

    /// Reuse only the immutable prefix for this review. Changed bytes stay in
    /// the user role, never in the trusted instructions.
    pub(crate) async fn reviewer_turn(&self, system: &str, user: &str,
        job: &crate::config::ReviewJob, prefix: usize) -> Result<String> {
        let checkpoint = (self.cache_repeated_system && prefix > 0 && prefix < user.len()
            && user.is_char_boundary(prefix)).then_some(prefix);
        self.complete_captured(system, user, job, None, "generation", None, checkpoint).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_captured(&self, system: &str, user: &str, job: &crate::config::ReviewJob, attempt: Option<usize>, phase: &'static str, finding_id: Option<&str>, prefix: Option<usize>) -> Result<String> {
        let checkpoint = prefix.is_none() && attempt.is_none() && phase == "generation" && self.repeat_checkpoint(system);
        if let Some(attempt) = attempt { crate::audit::capture_fix_call(job, &self.model_id, &self.region, self.max_output_tokens, system, user, attempt, phase == "fix_verification")?; }
        else { let part = self.review_calls.get() + 1; self.review_calls.set(part); crate::audit::capture(part, job, &self.model_id, &self.region, self.max_output_tokens, (system, user), (checkpoint, prefix))?; }
        let receipt = crate::telemetry::next_id();
        let mut event = serde_json::json!({"kind":"model.started", "id":receipt, "attempt":attempt, "phase":phase});
        if let Some(id) = finding_id { event["finding_id"] = serde_json::json!(id); }
        crate::telemetry::record(event)?;
        if let Some(provider) = &self.byok { return provider.complete(system,user,self.max_output_tokens,receipt).await; }
        let mut blocks = vec![SystemContentBlock::Text(system.to_owned())];
        use aws_sdk_bedrockruntime::types::{CachePointBlock, CachePointType};
        let point = || CachePointBlock::builder().r#type(CachePointType::Default)
            .build().map_err(|_| err(Code::Model, "invalid cache checkpoint"));
        if checkpoint {
            blocks.push(SystemContentBlock::CachePoint(point()?));
        }
        let message = Message::builder().role(ConversationRole::User);
        let message = if let Some(at) = prefix {
            message.content(ContentBlock::Text(user[..at].into()))
                .content(ContentBlock::CachePoint(point()?))
                .content(ContentBlock::Text(user[at..].into()))
        } else {
            message.content(ContentBlock::Text(user.into()))
        }.build().map_err(|_| err(Code::Model, "message build failed"))?;
        let out = self
            .client.as_ref().ok_or_else(||err(Code::Model,"model client unavailable"))?
            .converse()
            .model_id(&self.model_id)
            .set_system(Some(blocks))
            .messages(message)
            .inference_config(
                // Only max_tokens is set. Some Bedrock models (e.g. the GPT
                // inference profiles) reject the temperature field, and the Go
                // engine likewise sends only MaxTokens.
                InferenceConfiguration::builder()
                    .max_tokens(self.max_output_tokens)
                    .build(),
            )
            .send()
            .await
            .map_err(|e| {
                let _ = crate::audit::capture_model_receipt(receipt, &serde_json::json!({
                    "provider":"bedrock", "attempt":attempt, "phase":phase,
                    "outcome":"request_failed", "http_status":e.raw_response().map(|r| r.status().as_u16()),
                    "provider_error_code":e.as_service_error().and_then(|s|s.code())
                }));
                let service = e.as_service_error();
                let status = e.raw_response().map(|r| r.status().as_u16());
                if status == Some(413) || (status == Some(400)
                    && service.and_then(|s| s.code()) == Some("ValidationException")
                    && service.and_then(|s|s.message()).is_some_and(is_context_rejection)) {
                    return context_rejection(receipt);
                }
                err(Code::Model, "converse call failed")
            })?;

        if let Some(usage) = out.usage() {
            crate::telemetry::record(serde_json::json!({"kind":"model.usage", "id":receipt, "request_id":out.request_id(), "measurement_source":"bedrock_converse", "input_tokens":i64::from(usage.input_tokens()) + i64::from(usage.cache_read_input_tokens().unwrap_or(0)) + i64::from(usage.cache_write_input_tokens().unwrap_or(0)), "output_tokens":usage.output_tokens(), "cached_input_tokens":usage.cache_read_input_tokens().unwrap_or(0), "cache_write_input_tokens":usage.cache_write_input_tokens().unwrap_or(0), "uncached_input_tokens":usage.input_tokens()}))?;
        }
        // Retain provider text and stop metadata BEFORE any rejection or JSON
        // parsing, including truncated/refused and otherwise malformed replies.
        let message = match out.output() {
            Some(aws_sdk_bedrockruntime::types::ConverseOutput::Message(m)) => Some(m),
            _ => None,
        };
        let mut text = String::new();
        let mut oversized = false;
        if let Some(message) = message {
            for block in message.content() {
                if let ContentBlock::Text(t) = block {
                    if text.len() + t.len() > self.max_response_bytes { oversized = true; break; }
                    text.push_str(t);
                }
                // Reasoning is not part of the repair response and is not retained.
            }
        }
        crate::audit::capture_model_receipt(receipt, &serde_json::json!({
            "provider":"bedrock", "attempt":attempt, "phase":phase,
            "request_id":out.request_id(), "stop_reason":out.stop_reason().as_str(),
            "output_role":message.map(|m|m.role().as_str()),"response":text,"capture_truncated":oversized,
            "usage":out.usage().map(|u|serde_json::json!({"input_tokens":u.input_tokens(),"output_tokens":u.output_tokens()}))
        }))?;
        if let Some(attempt) = attempt { crate::audit::capture_fix_stop(attempt, phase == "fix_verification", out.stop_reason().as_str())?; }
        if out.stop_reason() != &StopReason::EndTurn { return Err(err(Code::Model, "model response was truncated or refused")); }
        let message = message.ok_or_else(||err(Code::Model,"malformed model output"))?;
        if message.role() != &ConversationRole::Assistant { return Err(err(Code::Model,"unexpected response role")); }
        if oversized { return Err(err(Code::Model,"model response too large")); }

        Ok(text)
    }
}

pub(crate) const CONTEXT_LIMIT: &str = "model rejected input length before inference";
pub(crate) fn is_context_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["input is too long", "input too long", "too many input tokens", "input length exceeds",
     "maximum context length", "context length exceeded", "prompt is too long",
     "input token count exceeds", "exceeds the model context", "input is too large",
     "input is longer than", "too many tokens in the input"].iter().any(|s| lower.contains(s))
}
pub(crate) fn context_rejection(receipt: usize) -> crate::error::EngineError {
    if let Err(e) = crate::telemetry::record(serde_json::json!({"kind":"model.input_rejected","id":receipt})) { return e; }
    err(Code::Model, CONTEXT_LIMIT)
}

/// Decode the entire document, including the end-of-input check. Never
/// resubmit a malformed completion to the provider.
pub fn parse_review(text: &str) -> Result<RawReview> {
    let raw = text.trim();
    let body = fence_body(raw).unwrap_or(raw);
    let invalid = || err(Code::Model, "response did not match review schema");
    if let Ok(review) = serde_json::from_str::<RawReview>(body) {
        return Ok(review);
    }
    // A follow-up can include an explanation before the final fenced review.
    // Never choose between payloads or combine this with a structural repair.
    if let Some((intro, rest)) = raw.split_once("\n```json\n") {
        if !intro.contains(['{', '}', '[', ']']) && !intro.contains("```") && !intro.contains("~~~") {
            let json = rest.strip_suffix("\n```").ok_or_else(invalid)?;
            let review = serde_json::from_str::<RawReview>(json).map_err(|_| invalid())?;
            crate::telemetry::record(serde_json::json!({
                "kind":"review.response_repaired","reason":"review_preamble","count":1
            }))?;
            return Ok(review);
        }
    }
    let (fixed, count) = repair_fix_boundary(body).ok_or_else(invalid)?;
    let review = serde_json::from_str::<RawReview>(&fixed).map_err(|_| invalid())?;
    crate::telemetry::record(serde_json::json!({
        "kind":"review.response_repaired","reason":"extra_brace_after_code_fix","count":count
    }))?;
    Ok(review)
}

/// A complete code_fix may be followed by one surplus brace before
/// verification or before the end of the finding.
/// Skip whole JSON strings, including quoted code and escaped delimiters.
/// Every other byte must pass the original strict decoder unchanged.
fn repair_fix_boundary(body: &str) -> Option<(String, usize)> {
    let mut rest = body;
    let mut stack = Vec::new();
    let mut output = String::new();
    let mut copied = 0;
    let mut count = 0;
    while !rest.is_empty() {
        let start = rest;
        match rest.as_bytes()[0] {
            b'"' => {
                let mut string =
                    serde_json::Deserializer::from_str(rest).into_iter::<serde::de::IgnoredAny>();
                string.next()?.ok()?;
                rest = &rest[string.byte_offset()..];
                let Some(tail) = rest.trim_start().strip_prefix(':') else {
                    continue;
                };
                if stack == b"{" && start.starts_with("\"findings\"") {
                    let array = tail.trim_start();
                    rest = array.strip_prefix('[')?;
                    stack.push(b'f');
                } else if stack == b"{f{" && start.starts_with("\"code_fix\"") {
                    let fix = tail.trim_start();
                    if !fix.starts_with('{') {
                        continue;
                    }
                    let mut value =
                        serde_json::Deserializer::from_str(fix).into_iter::<RawCodeFix>();
                    value.next()?.ok()?;
                    rest = &fix[value.byte_offset()..];
                    let boundary = rest.trim_start();
                    if let Some(after) = boundary.strip_prefix('}') {
                        let before_verification = after.trim_start().strip_prefix(',').is_some_and(|s| {
                            s.trim_start()
                                .strip_prefix("\"verification\"")
                                .is_some_and(|s| s.trim_start().starts_with(':'))
                        });
                        let before_end = after.trim_start().strip_prefix('}').is_some_and(|s| {
                            let next = s.trim_start();
                            next.starts_with(']') || next.strip_prefix(',')
                                .is_some_and(|tail| tail.trim_start().starts_with('{'))
                        });
                        if before_verification || before_end {
                            let end = body.len() - boundary.len();
                            output.push_str(&body[copied..end]);
                            copied = end + 1;
                            rest = after;
                            count += 1;
                        }
                    }
                }
                continue;
            }
            b'{' | b'[' if stack.len() >= 128 => return None,
            b'{' | b'[' => stack.push(rest.as_bytes()[0]),
            b'}' if stack.pop()? != b'{' => return None,
            b']' if !matches!(stack.pop()?, b'[' | b'f') => return None,
            _ => {}
        }
        rest = &rest[rest.chars().next()?.len_utf8()..];
    }
    if count == 0 || !stack.is_empty() {
        return None;
    }
    output.push_str(&body[copied..]);
    Some((output, count))
}

fn fence_body(raw: &str) -> Option<&str> {
    raw.strip_prefix("```json\n")
        .or_else(|| raw.strip_prefix("```\n"))?
        .strip_suffix("\n```")
        .map(str::trim)
}

/// Unwrap exactly one ```json ... ``` or ``` ... ``` fence if the whole string
/// is fenced; otherwise return it unchanged.
pub(crate) fn unwrap_fence(raw: &str) -> &str {
    fence_body(raw)
        .filter(|inner| serde_json::from_str::<serde::de::IgnoredAny>(inner).is_ok())
        .unwrap_or(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_only_repeated_large_system_prompts_in_one_review() {
        let mut model = ReviewModel::with_test_client(
            Client::from_conf(aws_sdk_bedrockruntime::Config::builder()
                .behavior_version_latest().region(aws_config::Region::new("us-east-1")).build()));
        let system = "A".repeat(9000);
        assert!(!model.repeat_checkpoint(&system));
        model.cache_repeated_system = true;
        assert!(!model.repeat_checkpoint(&system));
        assert!(model.repeat_checkpoint(&system));
        assert!(!model.repeat_checkpoint(&format!("{system}!")));
        assert!(!model.repeat_checkpoint("short"));
        assert!(!model.repeat_checkpoint("short"));
    }

    #[test]
    fn large_output_allowances_accept_larger_responses_with_a_bounded_buffer() {
        assert_eq!(response_byte_limit(4096), 256 * 1024);
        assert_eq!(response_byte_limit(128_000), 2_048_000);
        assert_eq!(response_byte_limit(i32::MAX), 8 * 1024 * 1024);
    }

    #[test]
    fn repairs_only_extra_finding_closures_after_complete_code_fixes() {
        let finding = r#"{"title":"Missing branch","severity":"P2","path":"src/lib.rs","start_line":7,"end_line":7,"reason":"Input is ignored","suggestion":"Handle input","code_fix":{"original":["take(x)"],"replacement":["take(y)","// ]}},\"verification\": literal"]}},"verification":"Check both inputs"}"#;
        let body = format!(
            r#"{{"summary":"Özet","decision":"needs_changes","findings":[{finding},{finding}]}}"#
        );
        assert!(serde_json::from_str::<RawReview>(&body).is_err());
        let (fixed, count) = repair_fix_boundary(&body).unwrap();
        assert_eq!(count, 2);
        assert_eq!(fixed.len() + count, body.len());
        let response = parse_review(&body).unwrap();
        assert_eq!(response.findings.len(), 2);
        assert_eq!(
            response.findings[0].code_fix.as_ref().unwrap().replacement[1],
            "// ]}},\"verification\": literal"
        );
        let wrapped = format!("```json\n{body}\n```");
        assert!(parse_review(&wrapped).is_ok());
        assert!(repair_fix_boundary(&fixed).is_none());
        for malformed in [
            format!("{body} trailing"),
            body.replace("\"P2\"", "\"P9\""),
            body.replace(
                "\"verification\":\"Check",
                "\"verification\":\"first\",\"verification\":\"Check",
            ),
            body.replace("\"verification\":\"Check", "\"unknown\":\"Check"),
            body.replace("]}}", "]}}}"),
            body.replace("\"replacement\":", "\"unexpected\":"),
            body.replace(
                "\"verification\":\"Check",
                "\"title\":\"duplicate\",\"verification\":\"Check",
            ),
            body.replace("\"summary\":", "\"extra\":0,\"summary\":"),
            body[..body.len() - 1].to_owned(),
        ] {
            assert!(parse_review(&malformed).is_err());
        }
    }

    #[test]
    fn repairs_trailing_fix_before_next_finding_and_end_of_list() {
        let finding = r#"{"title":"Missing branch","severity":"P2","path":"src/lib.rs","start_line":7,"end_line":7,"reason":"Input is ignored","suggestion":"Handle input","verification":"Check both inputs","code_fix":{"original":["take(x)"],"replacement":["take(y)"]}}}"#;
        let body = format!(
            r#"{{"summary":"ok","decision":"needs_changes","findings":[{finding}, {finding} ]}}"#
        );
        assert_eq!(repair_fix_boundary(&body).unwrap().1, 2);
        assert_eq!(parse_review(&body).unwrap().findings.len(), 2);
        assert!(parse_review(&body.replace("]}}}", "]}}}}")).is_err());
        assert!(parse_review(&body.replace("\"replacement\"", "\"wrong\"")).is_err());
        assert!(parse_review(&body.replace("]}}}", "]}}")).is_ok());
    }

    #[test]
    fn rejects_unknown_fields() {
        let bad = r#"{"summary":"s","decision":"ready_for_human","findings":[],"extra":1}"#;
        let error = parse_review(bad).unwrap_err();
        assert_eq!(error.code, Code::Model);
        assert_eq!(error.diagnostic_code(), "model.invalid_response");
    }

    #[test]
    fn accepts_minimal_valid() {
        let ok = r#"{"summary":"s","decision":"ready_for_human","findings":[]}"#;
        let r = parse_review(ok).unwrap();
        assert_eq!(r.decision, "ready_for_human");
        assert!(r.findings.is_empty());
    }

    #[test]
    fn unwraps_json_fence() {
        let fenced =
            "```json\n{\"summary\":\"s\",\"decision\":\"ready_for_human\",\"findings\":[]}\n```";
        assert!(parse_review(fenced).is_ok());
    }

    #[test]
    fn reads_only_one_terminal_fenced_review_after_prose() {
        let body = r#"{"summary":"Updated","decision":"ready_for_human","findings":[],"resolved_findings":[{"thread":"t","path":"lib.rs","line":3,"explanation":"Handled"}],"localization":{"language":"en"}}"#;
        let framed = format!("Notes about the new commit.\n\n```json\n{body}\n```");
        let review = parse_review(&framed).unwrap();
        assert_eq!(review.resolved_findings[0].thread, "t");
        for bad in [
            format!("{body}\n{framed}"),
            format!("[]\n{framed}"),
            format!("```text\nfirst\n```\n{framed}"),
            format!("{framed}\n{framed}"),
            format!("{framed} trailing"),
            format!("Notes\n{body}"),
            framed.replace(body, &format!("{body}{body}")),
            framed.replace("\"summary\"", "\"unexpected\""),
            framed.replace("\"findings\":[]", "\"findings\":[{}]"),
            framed.trim_end_matches('`').to_owned(),
        ] {
            assert!(parse_review(&bad).is_err());
        }
    }

    #[test]
    fn rejects_trailing_data() {
        let bad = r#"{"summary":"s","decision":"ready_for_human","findings":[]} trailing"#;
        assert!(parse_review(bad).is_err());
    }
}
