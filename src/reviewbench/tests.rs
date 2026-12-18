use super::*;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;

#[path = "fixture.rs"]
mod data;

fn fixture(root: &Path) -> Input {
    let (base, head) = data::checkout(root, false);
    Input {
        repo: root.to_owned(),
        out: root.join("findings.json"),
        agent: "try-agent".into(),
        pr: PullRequest {
            repo: "https://github.com/org/demo".into(),
            nwo: "org/demo".into(),
            pr_number: 7,
            base,
            head,
            title: Some("Update both limits".into()),
            body: None,
        },
    }
}

#[test]
fn rejects_mismatched_metadata_invalid_shas_and_untrusted_endpoints() {
    let root = tempfile::tempdir().unwrap();
    let mut pr = fixture(root.path()).pr;
    pr.check("org/demo", "7", &pr.base, &pr.head).unwrap();
    assert!(pr.check("org/demo", "8", &pr.base, &pr.head).is_err());
    assert!(pr.check("other/demo", "7", &pr.base, &pr.head).is_err());
    assert!(pr.check("org/demo", "7", &pr.head, &pr.base).is_err());
    pr.head = "HEAD".into();
    assert!(pr.job().is_err());
    assert!(provider("https://api.openai.com/v1/").is_ok());
    assert!(provider("https://api.openai.com.example.org/v1").is_err());
}

#[tokio::test]
async fn refuses_the_wrong_checkout_before_inference() {
    let root = tempfile::tempdir().unwrap();
    let input = fixture(root.path());
    fs::write(
        root.path().join(".git/HEAD"),
        format!("{}\n", input.pr.base),
    )
    .unwrap();
    assert!(pinned_objects(root.path(), &input.pr.job().unwrap())
        .await
        .is_err());
    assert!(!input.out.exists());
}

#[tokio::test]
async fn agentic_reads_the_pinned_tree_and_exports_only_verified_findings() {
    check_hybrid(false).await;
}

#[tokio::test]
async fn snapshot_only_candidate_requires_verification_and_reaches_export() {
    check_hybrid(true).await;
}

async fn check_hybrid(snapshot_only: bool) {
    let root = tempfile::tempdir().unwrap();
    let input = fixture(root.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut provider = crate::byok::Provider::decode(&serde_json::to_vec(&json!({
        "provider":"openai","model":"test-alias","api_key":"x".repeat(16),"max_output_tokens":OUTPUT_TOKENS
    })).unwrap()).unwrap();
    provider.test_port = Some(listener.local_addr().unwrap().port());
    let server = std::thread::spawn(move || {
        for turn in 0..if snapshot_only { 6 } else { 5 } {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut size = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(length) = line.to_lowercase().strip_prefix("content-length:") {
                    size = length.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let user = body["input"].as_str().unwrap();
            assert!(!user.contains("unrelated_base_change") && !user.contains("dirty_worktree"));
            let reply = match turn {
                0 => {
                    assert!(
                        user.contains("A1 +limits(10, 10)") && user.contains("Update both limits")
                    );
                    assert!(user.contains("rounds_left") && user.contains("limits(1, 2)"));
                    json!({"requests":[{"tool":"read_file","path":"helper.rs","start":1}]})
                }
                1 if snapshot_only => {
                    assert!(user.contains("check_limits()"));
                    json!({"submit_review":{"summary":"Updates both limits.","decision":"ready",
                        "scores":{"code_quality":{"score":5,"rationale":"Consistent limits."},
                        "security":{"score":5,"rationale":"No new exposure."}}, "findings":[]}})
                }
                1 => {
                    assert!(user.contains("check_limits()"));
                    json!({"submit_review":{"summary":"Updates both limits.","decision":"ready",
                        "scores":{"code_quality":{"score":4,"basis":"A1","rationale":"Repeated limit","to_improve":"Extract a constant."},
                        "security":{"score":5,"rationale":"No new exposure."}},
                        "findings":[{"severity":"P3","title":"Duplicated limit","reason":"Two limits must stay in sync.",
                        "suggestion":"Extract a constant.","verification":"Check both limits.","location":"A1"}]}})
                }
                2 | 3 => {
                    assert_eq!(user.contains("untrusted_snapshot"), turn == 2);
                    assert!(user.contains("known_candidates"));
                    assert_eq!(user.contains("Duplicated limit"), !snapshot_only || turn == 3);
                    if turn == 2 {
                        assert!(user.contains(r#""before":"limits(1, 2)"#));
                        assert!(user.contains(r#""after":"limits(10, 10)"#));
                    }
                    if snapshot_only && turn == 2 {
                        json!({"summary":"Updates limits.","decision":"ready","findings":[
                            {"severity":"P3","title":"Duplicated limit","reason":"Two limits must stay in sync.",
                            "suggestion":"Extract a constant.","verification":"Check both limits.",
                            "path":"limits.rs","start_line":1,"end_line":1}]})
                    } else {
                        json!({"summary":"Updates limits.","decision":"ready","findings":[]})
                    }
                }
                5 => {
                    assert!(user.contains("verified_findings") && user.contains("Duplicated limit"));
                    json!({"summary":"Updates both limits.","decision":"ready","findings":[],
                        "scores":{"code_quality":{"score":4,"basis":{"path":"limits.rs","line":1},"rationale":"Repeated limit","to_improve":"Extract a constant."},
                        "security":{"score":5,"rationale":"No new exposure."}},
                        "change_alignment":{"level":"aligned","rationale":"Updates both limits."}})
                }
                _ => {
                    let verdict: Value = serde_json::from_str(user).unwrap();
                    assert_eq!(verdict["candidate"]["title"], "Duplicated limit");
                    assert!(!user.contains("untrusted_history"));
                    json!({"status":"confirmed","external_contract":false,"premise":"Duplicated limit",
                        "evidence":[{"source":0,"quote":"limits(10, 10)","role":"trigger"},
                        {"source":0,"quote":"limits(10, 10)","role":"premise"}]})
                }
            };
            let answer =
                json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":reply.to_string()}]}]})
                .to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",answer.len()).unwrap();
        }
    });
    let (host, model) = direct(provider).unwrap();
    let mut report = review(&input, &host, &model).await.unwrap();
    server.join().unwrap();
    assert_ne!(report.run.base.revision_id, input.pr.base);
    input.write(&report).unwrap();
    let output: Value = serde_json::from_slice(&fs::read(&input.out).unwrap()).unwrap();
    assert_eq!(
        output,
        json!({"pr":{"repo":input.pr.repo,"pr_number":7,"base":input.pr.base,"head":input.pr.head},
        "agent":"try-agent","findings":[{"file":"limits.rs","start_line":1,"end_line":1,
        "message":"[P3] Duplicated limit\nTwo limits must stay in sync.","producer":"try-agent"}]})
    );
    report.findings[0].location.path = "./limits.rs".into();
    assert!(input.output(&report).is_err());
    report.findings.clear();
    assert_eq!(input.output(&report).unwrap()["findings"], json!([]));
    report.run.coverage_complete = false;
    assert!(input.output(&report).is_err());
}

#[test]
fn repository_namespace_is_stable_across_heads_and_separate_across_owners() {
    use crate::retrieval::Namespace;
    let root = tempfile::tempdir().unwrap();
    let mut pr = fixture(root.path()).pr;
    let key =
        |pr: &PullRequest| Namespace::for_revision(&pr.job().unwrap().target_revision()).repository;
    let original = key(&pr);
    pr.head = "a".repeat(40);
    pr.pr_number += 1;
    pr.nwo = "ORG/Demo".into();
    assert_eq!(original, key(&pr));
    pr.nwo = "other/demo".into();
    assert_ne!(original, key(&pr));
}

#[test]
fn indexed_mode_requires_semantic_search_and_verification() {
    let mut host: HostConfig =
        serde_json::from_str(include_str!("../../examples/host.example.json")).unwrap();
    host.review_strategy = ReviewStrategy::Agentic;
    host.token_planned_review = true;
    host.retrieval = RetrievalConfig::default();
    host.require_indexed_context = true;
    host.prepare_review_snapshot = true;
    assert!(validate_indexed(&host, &host.model_id).is_err());
    let rates = json!({"input":1,"output":2,"read":1,"write":1});
    host.agentic_verifier = Some(
        serde_json::from_value(
            json!({"model_id":"fixture","region":"test","start_nano_usd":1000,
        "pricing":{"model":"fixture","long_after":100,"standard":rates,"long":rates}}),
        )
        .unwrap(),
    );
    assert!(validate_indexed(&host, &host.model_id).is_ok());
    host.retrieval.queries = 0;
    assert!(validate_indexed(&host, &host.model_id).is_err());
}
