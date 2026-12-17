//! Claude Code owns each independent verification session. The engine
//! provides metered model access and read-only tools for pinned revisions.
//! Every candidate from one PR shares the same CLI process and source history.
mod tools;
mod transport;
mod turn;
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

#[derive(Default)]
struct Ledger {
    spent: u128,
    calls: usize,
    tools: usize,
    output_cutoffs: usize,
    corrections: usize,
}

fn budget_error() -> crate::error::EngineError {
    err(Code::ReviewBudget, "verification limit reached")
}

#[track_caller]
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
        // The broker can change routes after admission. Bound hard reservations
        // by the most expensive available route until the receipt arrives.
        let maximum = config
            .tariffs()
            .flat_map(|price| [&price.standard, &price.long])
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
    // Archival is best-effort. A failed extra snapshot must not turn a
    // verifiable review into a failure. The original discovery receipts remain.
    let snapshot = json!({"schema_version":1,"run_id":job.run_id,"head":job.head_sha,
        "base":job.base_sha,"stage":"unverified","candidates":findings});
    if crate::audit::capture_candidates(&snapshot).is_err() {
        telemetry::record(json!({"kind":"review.candidate_snapshot_failed"}))?;
    }
    let Some(head) =
        head.filter(|_| host.retrieval.max_files > 0 && host.retrieval.content_bytes > 0)
    else {
        return Err(err(Code::Source, "verification source unavailable"));
    };
    if config.pricing.model != config.model_id
        || config.model_id.is_empty()
        || config.region.is_empty()
        || config.receipt_pricing.keys().any(String::is_empty)
        || config.tariffs().any(|price| {
            price.model.is_empty()
                || [&price.standard, &price.long]
                    .iter()
                    .any(|r| r.input == 0 || r.output == 0)
        })
    {
        return Err(err(Code::QueueInvalid, "invalid verification profile"));
    }
    let client = transport::Transport::new(config)?;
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
    // Keep discovery's priority ordering out of the independent assessment.
    order.sort_by_key(|&i| {
        let f = &findings[i];
        (&f.location.path, f.location.start_line, f.location.end_line, &f.id)
    });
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
    // A broken session is an operational failure, never a set of uncertain verdicts.
    telemetry::record(
        json!({"kind":"review.verification_session","runner":"claude_code","requests":ledger.calls,
        "tools":ledger.tools,"candidates":findings.len(),"completed":result.is_ok(),
        "output_cutoffs":ledger.output_cutoffs,"corrections":ledger.corrections,
        "error":result.as_ref().err().map(|e| e.diagnostic_code())}),
    )?;
    let mut ordered: Vec<_> = order.into_iter().zip(result?).collect();
    ordered.sort_unstable_by_key(|(index, _)| *index);
    Ok(ordered.into_iter().map(|(_, result)| result).collect())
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
    let mut reply = json!({"type":"start","model":config.model_id,"instructions":instructions,
        "prompt":prompt["content"],"tools":tools});
    if reply.to_string().len() > request_limit(limits) {
        return Err(budget_error());
    }
    let mut ids = HashSet::new();
    let mut pending = HashMap::new();
    let mut submitted = None;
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
                    || body.get("max_output_tokens").is_some()
                {
                    return Err(invalid());
                }
                finish |= ledger.tools >= MAX_TOOLS;
                // Let the provider allocate reasoning and output for the whole batch.
                // Only an operator's hard monetary budget needs a per-call reservation.
                let output_tokens =
                    if let Some(host) = limits.budget.filter(|h| !h.allow_review_overage) {
                        let cap = usize::try_from(host.model_max_output_tokens)
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or_else(budget_error)?;
                        body["max_output_tokens"] = json!(cap);
                        cap
                    } else {
                        0
                    };
                let parallel = turn::parallel_limit(&event);
                let (response, checked) = loop {
                    // Corrections use the same paid-call counter as regular turns.
                    finish |= ledger.calls + 1 >= MAX_CALLS;
                    if finish {
                        body["tool_choice"] = json!({"type":"function","name":"StructuredOutput"});
                    }
                    let bytes = serde_json::to_vec(&body).map_err(|_| invalid())?;
                    space = request_limit(limits).saturating_sub(bytes.len() + 128);
                    ledger.reserve(config, limits, bytes.len(), output_tokens)?;
                    ledger.calls += 1;
                    let (mut response, cost) = send(bytes).await?;
                    ledger.spent = ledger.spent.saturating_add(cost);
                    if response["status"] == "incomplete" {
                        if response["incomplete_details"]["reason"] != "max_output_tokens" {
                            return Err(invalid());
                        }
                        ledger.output_cutoffs += 1;
                        if ledger.output_cutoffs > 1 || !ledger.can_start(config) {
                            return Err(err(Code::Model, "verification output truncated"));
                        }
                        finish = true;
                        body["instructions"] = json!(format!("{instructions}\nThe previous response hit its output limit. Submit all verdicts now using the evidence already collected. Include the final severity, one short reason and only decisive source ranges per candidate. Omit optional fixes and narrowing. Mark unresolved claims uncertain."));
                        continue;
                    }
                    match turn::check(&mut response, &ids, parallel, finish, candidates, repo) {
                        Ok(checked) => break (response, checked),
                        Err(reason) => {
                            // Only retry a known, metered format failure, while the
                            // CLI is still waiting. Never replay a transport error,
                            // forward an invalid call or fabricate a missing verdict.
                            let retry = ledger.corrections == 0 && ledger.can_start(config);
                            telemetry::record(json!({"kind":"review.verification_rejected",
                                "request":ledger.calls,"reason":reason,"retry":retry,
                                "parallel_limit":parallel,"function_calls":response["output"].as_array().map(Vec::len)}))?;
                            if !retry {
                                return Err(invalid());
                            }
                            ledger.corrections += 1;
                            finish |= response["output"].as_array().is_some_and(|calls|
                                calls.len() == 1 && calls[0]["name"] == "StructuredOutput");
                            let action = if finish {
                                "Submit all verdicts now using only collected evidence. Use uncertain where necessary."
                            } else {
                                "Request at most 16 independent source calls with unique call ids and valid JSON arguments, or submit StructuredOutput alone."
                            };
                            body["instructions"] = json!(format!("{instructions}\nThe last response was discarded ({reason}). {action} A final submission must include exactly one result per original id, with P0-P3 severity for every confirmation. Omit optional fixes."));
                        }
                    }
                };
                match checked {
                    turn::Turn::Submission(value, outcomes) => submitted = Some((value, outcomes)),
                    turn::Turn::Sources(requests) => {
                        if !ledger.can_start(config) {
                            return Err(budget_error());
                        }
                        ids.extend(requests.keys().cloned());
                        pending = requests;
                        space = space.saturating_sub(response["output"].to_string().len());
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
                let (expected, outcomes) = submitted.ok_or_else(invalid)?;
                if expected != event["body"] {
                    return Err(invalid());
                }
                return Ok(outcomes);
            }
            _ => return Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests;
