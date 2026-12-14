//! Validate a fully metered reply before it enters the CLI's immutable
//! history. Never expose a partial batch to the CLI or commit a partial turn.
use super::{verdict, Finding, HashMap, HashSet, Outcome, Repository, Value, MAX_TOOLS};

pub(super) type Requests = HashMap<String, (String, Value)>;

pub(super) enum Turn {
    Sources(Requests),
    Submission(Value, Vec<Outcome>),
}

pub(super) fn parallel_limit(event: &Value) -> usize {
    // Older CLI runners reject a seventeenth source request.
    event["max_parallel_tools"]
        .as_u64()
        .unwrap_or(16)
        .clamp(1, MAX_TOOLS as u64) as usize
}

// Match the MCP input schemas before the CLI sees the calls. A schema
// rejection inside the CLI cannot be recovered by the waiting model turn.
fn source_args(name: &str, args: &Value) -> bool {
    let Some(fields) = args.as_object() else {
        return false;
    };
    if !args["path"].is_string() {
        return false;
    }
    match name {
        "Read" => fields.iter().all(|(key, value)| {
            key == "path"
                || (matches!(key.as_str(), "start" | "end")
                    && value
                        .as_u64()
                        .is_some_and(|n| n > 0 && n <= u32::MAX as u64))
        }),
        "Grep" | "Glob" => {
            fields.len() == 2
                && args["query"]
                    .as_str()
                    .is_some_and(|q| !q.is_empty() && q.chars().count() <= 192)
        }
        _ => false,
    }
}

pub(super) fn check(
    response: &mut Value,
    ids: &HashSet<String>,
    parallel: usize,
    finish: bool,
    candidates: &[&Finding],
    repo: &Repository<'_>,
) -> Result<Turn, &'static str> {
    let calls = response["output"].as_array_mut().ok_or("missing_output")?;
    calls.retain(|item| item["type"] == "function_call");
    if calls.is_empty() {
        return Err("no_function_calls");
    }
    if calls.len() > parallel {
        return Err("parallel_limit");
    }
    let mut requests = HashMap::new();
    for call in calls.iter() {
        let id = call["call_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or("invalid_call_id")?;
        if ids.contains(id) || requests.contains_key(id) {
            return Err("duplicate_call_id");
        }
        let name = call["name"].as_str().ok_or("missing_function")?;
        let raw = call["arguments"].as_str().ok_or("missing_arguments")?;
        if name == "StructuredOutput" {
            if calls.len() != 1 {
                return Err("mixed_submission");
            }
            let outcomes =
                verdict::outcomes(raw, candidates, |base, loc| repo.observed(base, loc))?;
            let submission = serde_json::from_str(raw).map_err(|_| "invalid_submission")?;
            return Ok(Turn::Submission(submission, outcomes));
        }
        if finish {
            return Err("expected_submission");
        }
        if !matches!(name, "Read" | "Grep" | "Glob") {
            return Err("unknown_function");
        }
        if raw.len() > 4096 {
            return Err("arguments_too_large");
        }
        let args: Value = serde_json::from_str(raw).map_err(|_| "invalid_arguments")?;
        if !source_args(name, &args) {
            return Err("invalid_arguments");
        }
        requests.insert(id.to_owned(), (name.to_owned(), args));
    }
    Ok(Turn::Sources(requests))
}
