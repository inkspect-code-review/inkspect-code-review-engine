//! Claude Code owns each independent verification session. The engine
//! provides metered model access and read-only tools for pinned revisions.
//! Every candidate from one PR shares the same CLI process and source history.
mod tools;
mod transport;
mod verdict;

use super::{Finding, Outcome, PinnedHead, RequestLimits};
use crate::{
    config::{AgenticVerifier, HostConfig, ReviewJob},
    error::{err, Code, Result},
    git::DiffSummary,
    telemetry,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use tools::Repository;

const MAX_CALLS: usize = 10;
const MAX_TOOLS: usize = 64;
// Leave room for reasoning plus one compact verdict per candidate. This
// limits the response, never the number of claims sent to the CLI.
fn output_allowance(count: usize) -> usize {
    2200usize
        .saturating_add(count.saturating_mul(200))
        .clamp(3400, 32_768)
}

#[derive(Default)]
struct Ledger {
    spent: u128,
    calls: usize,
    tools: usize,
}

fn budget_error() -> crate::error::EngineError {
    err(Code::ReviewBudget, "verification limit reached")
}

fn invalid() -> crate::error::EngineError {
    err(Code::Model, "invalid verification response")
}

impl Ledger {
    fn can_start(&self, config: &AgenticVerifier) -> bool {
        self.calls < MAX_CALLS
            && crate::review_focus::can_start(Some(self.spent), config.start_nano_usd)
    }

    // Reserve using this verifier's rates, even when discovery uses a
    // different provider. A hard review budget always takes precedence.
    fn reserve(
        &self,
        config: &AgenticVerifier,
        limits: &mut RequestLimits<'_>,
        size: usize,
        output_tokens: usize,
    ) -> Result<()> {
        if !self.can_start(config) || size > request_limit(limits) {
            return Err(budget_error());
        }
        let Some(host) = limits.budget.filter(|host| !host.allow_review_overage) else {
            return Ok(());
        };
        if size as u64 > host.model_input_allowance || size > host.model_max_request_bytes {
            return Err(budget_error());
        }
        let price = &config.pricing;
        let maximum = [&price.standard, &price.long]
            .into_iter()
            .map(|r| {
                size as u128 * u128::from(r.input.max(r.read).max(r.write))
                    + output_tokens as u128 * u128::from(r.output)
            })
            .max()
            .unwrap();
        limits.remaining = limits
            .remaining
            .checked_sub(maximum)
            .ok_or_else(budget_error)?;
        Ok(())
    }
}

fn request_limit(limits: &RequestLimits<'_>) -> usize {
    limits
        .byte_limit
        .into_iter()
        .chain(limits.window)
        .fold(transport::MAX_REQUEST, usize::min)
}

pub(super) async fn verify(
    config: &AgenticVerifier,
    host: &HostConfig,
    job: &ReviewJob,
    findings: &[Finding],
    diff: &DiffSummary,
    limits: &mut RequestLimits<'_>,
    head: Option<&PinnedHead<'_>>,
) -> Result<Vec<Outcome>> {
    let unavailable = |why| {
        findings
            .iter()
            .map(|f| verdict::unavailable(f, why))
            .collect()
    };
    let Some(head) =
        head.filter(|_| host.retrieval.max_files > 0 && host.retrieval.content_bytes > 0)
    else {
        return Ok(unavailable("input_unavailable"));
    };
    if config.pricing.model != config.model_id
        || config.model_id.is_empty()
        || config.region.is_empty()
        || [&config.pricing.standard, &config.pricing.long]
            .iter()
            .any(|r| r.input == 0 || r.output == 0)
    {
        return Err(err(Code::QueueInvalid, "invalid verification profile"));
    }
    let Ok(client) = transport::Transport::new(config) else {
        return Ok(unavailable("verifier_unavailable"));
    };
    let mut repo = Repository::new(head, job, diff, &host.retrieval);
    run(
        config,
        findings,
        diff,
        limits,
        &mut repo,
        async |body| {
            let _slot = super::verification_slot().await?;
            client.send(body).await
        },
        async |message| client.cli(message).await,
    )
    .await
}

async fn run(
    config: &AgenticVerifier,
    findings: &[Finding],
    diff: &DiffSummary,
    limits: &mut RequestLimits<'_>,
    repo: &mut Repository<'_>,
    mut send: impl AsyncFnMut(Vec<u8>) -> Result<(Value, u128)>,
    mut cli: impl AsyncFnMut(Value) -> Result<Value>,
) -> Result<Vec<Outcome>> {
    if findings.is_empty() {
        return Ok(vec![]);
    }
    let mut ledger = Ledger::default();
    let mut order: Vec<_> = (0..findings.len()).collect();
    order.sort_by_key(|&i| findings[i].severity);
    let candidates: Vec<_> = order.iter().map(|&i| &findings[i]).collect();
    let result = if ledger.can_start(config) {
        session(
            config,
            &candidates,
            diff,
            limits,
            repo,
            &mut ledger,
            &mut send,
            &mut cli,
        )
        .await
    } else {
        Err(budget_error())
    };
    let outcomes = match result {
        Ok(results) => {
            // Restore discovery order after matching the verdicts by candidate id.
            let mut ordered: Vec<_> = order.into_iter().zip(results).collect();
            ordered.sort_unstable_by_key(|(index, _)| *index);
            ordered.into_iter().map(|(_, result)| result).collect()
        }
        Err(e) if e.code == Code::Internal => return Err(e),
        Err(e) => {
            // Never split or retry a failed CLI session with a subset of claims.
            let reason = match e.code {
                Code::Container => "verifier_cli_unavailable",
                _ => e.code.as_str(),
            };
            findings
                .iter()
                .map(|f| verdict::unavailable(f, reason))
                .collect()
        }
    };
    telemetry::record(
        json!({"kind":"review.verification_session","runner":"claude_code","requests":ledger.calls,
        "tools":ledger.tools,"candidates":findings.len()}),
    )?;
    Ok(outcomes)
}

#[allow(clippy::too_many_arguments)]
async fn session(
    config: &AgenticVerifier,
    candidates: &[&Finding],
    diff: &DiffSummary,
    limits: &mut RequestLimits<'_>,
    repo: &mut Repository<'_>,
    ledger: &mut Ledger,
    send: &mut impl AsyncFnMut(Vec<u8>) -> Result<(Value, u128)>,
    cli: &mut impl AsyncFnMut(Value) -> Result<Value>,
) -> Result<Vec<Outcome>> {
    let mut tools = tools::definitions();
    tools.push(verdict::definition(candidates.len()));
    let prompt = verdict::prompt(candidates, diff);
    let instructions = verdict::instructions();
    let output_tokens = output_allowance(candidates.len());
    let mut reply = json!({"type":"start","model":config.model_id,"instructions":instructions,
        "prompt":prompt["content"],"tools":tools,"max_output_tokens":output_tokens});
    if reply.to_string().len() > request_limit(limits) {
        return Err(budget_error());
    }
    let mut ids = HashSet::new();
    let mut pending = HashMap::new();
    let mut submitted: Option<String> = None;
    let mut space = request_limit(limits);
    let mut finish = false;
    loop {
        let mut event = cli(reply).await?;
        match event["type"].as_str() {
            Some("model") if pending.is_empty() && submitted.is_none() => {
                let mut body = event["body"].take();
                if body["model"] != config.model_id
                    || body["reasoning"]["effort"] != "high"
                    || body["tools"].as_array() != Some(&tools)
                    || body["instructions"] != instructions
                    || body["input"][0] != prompt
                    || body["max_output_tokens"] != output_tokens
                {
                    return Err(invalid());
                }
                finish |= ledger.calls + 1 >= MAX_CALLS || ledger.tools >= MAX_TOOLS;
                if finish {
                    body["tool_choice"] = json!({"type":"function","name":"StructuredOutput"});
                }
                let bytes = serde_json::to_vec(&body).map_err(|_| invalid())?;
                space = request_limit(limits).saturating_sub(bytes.len() + 128);
                ledger.reserve(config, limits, bytes.len(), output_tokens)?;
                ledger.calls += 1;
                let (mut response, cost) = send(bytes).await?;
                ledger.spent = ledger.spent.saturating_add(cost);
                let calls = response["output"].as_array_mut().ok_or_else(invalid)?;
                // Only return tool requests to the CLI, never opaque model state.
                calls.retain(|item| item["type"] == "function_call");
                if calls.len() == 1 && calls[0]["name"] == "StructuredOutput" {
                    submitted = Some(
                        calls[0]["arguments"]
                            .as_str()
                            .ok_or_else(invalid)?
                            .to_owned(),
                    );
                } else {
                    if finish || !ledger.can_start(config) {
                        return Err(budget_error());
                    }
                    if calls.is_empty() || calls.len() > 16 {
                        return Err(invalid());
                    }
                    for call in calls.iter() {
                        let id = call["call_id"].as_str().ok_or_else(invalid)?;
                        let name = call["name"].as_str().ok_or_else(invalid)?;
                        let raw = call["arguments"].as_str().ok_or_else(invalid)?;
                        if id.is_empty()
                            || id.len() > 256
                            || !ids.insert(id.to_owned())
                            || !matches!(name, "Read" | "Grep" | "Glob")
                            || raw.len() > 4096
                        {
                            return Err(invalid());
                        }
                        space = space.saturating_sub(call.to_string().len() + 1);
                        let args: Value = serde_json::from_str(raw).map_err(|_| invalid())?;
                        pending.insert(id.to_owned(), (name.to_owned(), args));
                    }
                }
                reply = json!({"type":"model_result","body":response});
            }
            Some("tool") => {
                // Only serve the particular invocation requested on the metered
                // turn. Parallel MCP calls can arrive in a different order.
                let id = event["call_id"].as_str().ok_or_else(invalid)?;
                let count = pending.len();
                let (name, args) = pending.remove(id).ok_or_else(invalid)?;
                if event["name"] != name || event["arguments"] != args {
                    return Err(invalid());
                }
                let share = space.saturating_sub(512 * count) / (2 * count);
                let result = if ledger.tools < MAX_TOOLS && share >= 128 {
                    ledger.tools += 1;
                    // Keep each MCP result below the CLI's output truncation limit.
                    repo.execute(&name, &args, share.min(16_384)).await?
                } else {
                    finish = true;
                    json!({"error":"source allowance exhausted"})
                };
                space = space.saturating_sub(
                    serde_json::to_string(&result.to_string())
                        .map_err(|_| invalid())?
                        .len()
                        + id.len()
                        + 128,
                );
                finish |= space < 4096;
                reply = json!({"type":"tool_result","body":result});
            }
            Some("result") => {
                let raw = submitted.ok_or_else(invalid)?;
                if serde_json::from_str::<Value>(&raw).map_err(|_| invalid())? != event["body"] {
                    return Err(invalid());
                }
                return verdict::outcomes(&raw, candidates, |base, loc| repo.observed(base, loc))
                    .ok_or_else(invalid);
            }
            _ => return Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests;
