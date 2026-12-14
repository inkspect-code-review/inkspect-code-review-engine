//! Private, exact model inputs. Never put source context in application logs.
use std::io::Write;
use std::path::Path;

use crate::config::ReviewJob;
use crate::error::{err, Code, Result};

pub fn capture(part: usize, job: &ReviewJob, model: &str, region: &str, max_tokens: i32, prompt: (&str, &str), cache: (bool, Option<usize>)) -> Result<()> {
    let (system, user) = prompt;
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    let mut path = std::path::PathBuf::from(path);
    if part > 1 { path.set_file_name(format!("review-part-{part}-context.json")); }
    let mut doc = document(job, model, region, max_tokens, system, user);
    if let Some(at) = cache.1 {
        doc["request"]["messages"][0]["content"] = serde_json::json!([
            {"text":&user[..at]}, {"cachePoint":{"type":"default"}}, {"text":&user[at..]}
        ]);
    } else if cache.0 {
        doc["request"]["system"] = serde_json::json!([{"text":system},{"cachePoint":{"type":"default"}}]);
    }
    write_private(&path, &doc)
}

pub fn capture_fix_call(job: &ReviewJob, model: &str, region: &str, max_tokens: i32, system: &str, user: &str, attempt: usize, verification: bool) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    let phase = if verification { "verification" } else { "generation" };
    write_private(&Path::new(&path).with_file_name(format!("fix-attempt-{attempt}-{phase}-context.json")), &document(job, model, region, max_tokens, system, user))
}

pub fn capture_fix_verdict(raw: &str, attempt: usize) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    write_private(&Path::new(&path).with_file_name(format!("fix-attempt-{attempt}-verification-result.json")), &serde_json::json!({"response":raw}))
}

pub fn capture_fix_generation(raw: &str, attempt: usize) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    write_private(&Path::new(&path).with_file_name(format!("fix-attempt-{attempt}-generation-result.json")), &serde_json::json!({"response":raw}))
}

pub fn capture_fix_stop(attempt: usize, verification: bool, stop: &str) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    let phase = if verification { "verification" } else { "generation" };
    write_private(&Path::new(&path).with_file_name(format!("fix-attempt-{attempt}-{phase}-stop.json")), &serde_json::json!({"stop_reason":stop}))
}

pub fn capture_model_receipt(receipt: usize, value: &serde_json::Value) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    write_private(&Path::new(&path).with_file_name(format!("model-call-{receipt}-response.json")), value)
}

/// Keep the normalized, unverified claims in the same private run directory
/// as discovery. Never include these in the usage journal or published report.
pub fn capture_candidates(value: &serde_json::Value) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    write_private(&Path::new(&path).with_file_name("verification-candidates.json"), value)
}

pub fn capture_failure(error: &crate::error::EngineError) -> Result<()> {
    let Some(path) = std::env::var_os("INKSPECT_REVIEW_CONTEXT_FILE") else { return Ok(()); };
    // Restricted operator evidence, never part of the public job or usage log.
    let mut record = serde_json::json!({"code":error.code.as_str(),"diagnostic_code":error.diagnostic_code(),
        "reason":error.reason,"engine_file":error.origin.file(),"engine_line":error.origin.line()});
    if let Some(git) = &error.git { record["git"] = serde_json::json!(git); }
    write_private(&Path::new(&path).with_file_name("failure.json"), &record)
}

fn document(job: &ReviewJob, model: &str, region: &str, max_tokens: i32, system: &str, user: &str) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "stage": "prepared_before_send",
        "engine": "rust",
        "engine_version": crate::render::ENGINE_VERSION,
        "prompt_version": crate::prompts::PROMPT_VERSION,
        "run_id": job.run_id,
        "base": job.base_sha,
        "head": job.head_sha,
        "repository_id": job.repository_id,
        "tenant_id": job.tenant_id,
        "provider": "bedrock",
        "region": region,
        "request": {
            "modelId": model,
            "system": [{"text": system}],
            "messages": [{"role": "user", "content": [{"text": user}]}],
            "inferenceConfig": {"maxTokens": max_tokens}
        }
    })
}

fn write_private(path: &Path, value: &serde_json::Value) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let write = || -> std::io::Result<()> {
        // NamedTempFile is owner-only. Publish atomically and never replace an
        // earlier request if the same operation is accidentally replayed.
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut file, value)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|e| e.error)?;
        std::fs::File::open(parent)?.sync_all()
    };
    write().map_err(|_| err(Code::Internal, "review context could not be saved"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_the_complete_prompt_payload_and_model_parameters() {
        let job: ReviewJob = serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        let nonce = crate::prompts::new_nonce();
        let system = crate::prompts::system_prompt(&nonce);
        let rag = vec![crate::retrieval::Retrieved { path: "math.ts".into(), start_line: 3, end_line: 4, content: "// GİT\nexport const n = 42;".into() }];
        let notes = serde_json::to_value(&job.review_notes).unwrap();
        let user = crate::prompts::user_message(&nonce, "Add math", "PR intent", &[], &[], &rag, &notes, &[]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model-context.json");
        write_private(&path, &document(&job, "model-id", "eu-west-2", 2048, &system, &user)).unwrap();
        let captured: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(captured["request"]["system"][0]["text"], system);
        assert_eq!(captured["request"]["messages"][0]["content"][0]["text"], user);
        assert_eq!(captured["request"]["modelId"], "model-id");
        assert_eq!(captured["request"]["inferenceConfig"]["maxTokens"], 2048);
        assert_eq!(captured["run_id"], job.run_id);
        let payload: serde_json::Value = serde_json::from_str(user.lines().nth(1).unwrap()).unwrap();
        assert_eq!(payload["untrusted_retrieved_context"][0]["content"], rag[0].content);
        assert_eq!(payload["untrusted_review_notes"], notes);
    }

    #[test]
    fn preserves_exact_unicode_rag_and_nonce_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model-context.json");
        let user = "nonce\n{\"untrusted_retrieved_context\":[{\"content\":\"GİT\\n```code```\"}]}\nnonce";
        let value = serde_json::json!({"messages":[{"role":"user","content":[{"text":user}]}]});
        write_private(&path, &value).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["messages"][0]["content"][0]["text"], user);
        assert!(write_private(&path, &serde_json::json!({"replacement":true})).is_err());
        assert_eq!(saved, serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap());
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn missing_parent_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write_private(&dir.path().join("missing/context.json"), &serde_json::json!({})).is_err());
    }
}
