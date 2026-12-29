use super::super::{apply_outcomes, tests::candidate, Severity, Status, VerificationMode};
use super::*;
use crate::{
    domain::{Decision, SourceRevision},
    git::ChangedFile,
    review_focus::{Pricing, TokenRates},
};

fn profile() -> AgenticVerifier {
    let rates = TokenRates {
        input: 3,
        output: 4,
        read: 1,
        write: 5,
    };
    AgenticVerifier {
        model_id: "verifier".into(),
        region: "test".into(),
        start_nano_usd: 1000,
        receipt_pricing: Default::default(),
        pricing: Pricing {
            model: "verifier".into(),
            standard: rates.clone(),
            long_after: 100,
            long: rates,
        },
    }
}

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"type":"function_call","call_id":id,"name":name,"arguments":args.to_string()})
}

fn answer(id: &str, verdict: &str, path: &str) -> Value {
    json!({"id":id,"verdict":verdict,"severity":(verdict == "confirmed").then_some("P1"),"external_contract":false,"reason":"Observed the handler",
        "evidence":[{"path":path,"start":1,"end":1}]})
}

fn finding(path: &str) -> Finding {
    let mut f = candidate();
    f.id = path.to_owned();
    f.location.path = path.into();
    f.location.start_line = 1;
    f.location.end_line = 1;
    f.revision.revision_id = "head".into();
    f
}

struct Setup {
    host: HostConfig,
    job: ReviewJob,
    diff: DiffSummary,
    head: PinnedHead<'static>,
}

impl Setup {
    fn new() -> Self {
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../../../../examples/host.example.json")).unwrap();
        assert!(host.agentic_verifier.is_none());
        host.retrieval.max_files = 16;
        host.retrieval.content_bytes = 20_000;
        let job =
            serde_json::from_str(include_str!("../../../../examples/job.example.json")).unwrap();
        let diff = DiffSummary {
            files: ["first.rs", "second.rs"]
                .map(|path| ChangedFile {
                    path: path.to_owned(),
                    base_path: path.to_owned(),
                    kind: "modified".into(),
                    unknown: false,
                    excerpt: String::new(),
                    edits: vec![],
                    hunk_text: "@@ -1 +1 @@\n-preserve()\n+discard()\n".into(),
                })
                .to_vec(),
        };
        Self {
            host,
            job,
            diff,
            head: PinnedHead {
                dir: std::path::Path::new(""),
                token: "",
                policy: None,
            },
        }
    }

    fn repo(&self) -> Repository<'_> {
        let mut repo = Repository::new(&self.head, &self.job, &self.diff, &self.host.retrieval);
        repo.seed(false, "first.rs", "discard()\n");
        repo.seed(false, "second.rs", "guard()\n");
        repo.seed(true, "first.rs", "preserve()\n");
        repo
    }

    fn report(&self, findings: Vec<Finding>) -> crate::domain::Report {
        let mut report = crate::review::build_report(
            "run",
            &SourceRevision {
                revision_id: "head".into(),
                ..Default::default()
            },
            &SourceRevision {
                revision_id: "base".into(),
                ..Default::default()
            },
            "primary",
            "discovery",
            &self.diff,
            serde_json::from_value(
                json!({"summary":"placeholder","decision":"ready","findings":[]}),
            )
            .unwrap(),
            None,
        );
        report.findings = findings;
        report
    }
}

async fn first_turn(start: Value) -> Result<Value> {
    assert_eq!(start["type"], "start");
    assert!(start.get("max_output_tokens").is_none());
    Ok(json!({"type":"model","body":{
        "model":start["model"],"instructions":start["instructions"],"tools":start["tools"],
        "input":[{"role":"user","content":start["prompt"]}],"reasoning":{"effort":"high"},
        "store":false,"stream":false,"tool_choice":"required"
    }}))
}

#[tokio::test]
async fn cli_must_start_and_complete_the_same_metered_submission() {
    let setup = Setup::new();
    for case in [
        "unavailable",
        "invented",
        "altered",
        "forged_tool",
        "wrong_effort",
    ] {
        let mut calls = 0;
        let findings = [finding("first.rs")];
        let results = run(&profile(), &findings, &setup.diff, &mut RequestLimits::new(None, &setup.host),
            &mut setup.repo(), async |_| {
                calls += 1;
                let response = if case == "forged_tool" {
                    call("r", "Read", json!({"path":"head/first.rs"}))
                } else {
                    call("final", "StructuredOutput", json!({"results":[answer("A","confirmed","head/first.rs")]}))
                };
                Ok((json!({"output":[response]}),10))
            }, async |msg| {
                if case == "unavailable" { return Err(err(Code::Container, "test")); }
                if msg["type"] == "start" && case != "invented" {
                    let mut turn = first_turn(msg).await?;
                    if case == "wrong_effort" { turn["body"]["reasoning"]["effort"] = json!("low"); }
                    return Ok(turn);
                }
                if case == "forged_tool" {
                    return Ok(json!({"type":"tool","name":"Read","call_id":"r","arguments":{"path":"head/second.rs"}}));
                }
                Ok(json!({"type":"result","body":{"results":[answer("A","false_positive","head/first.rs")]}}))
            }).await.err().expect("broken CLI must fail the review");
        assert_eq!(
            calls,
            usize::from(matches!(case, "altered" | "forged_tool"))
        );
        assert_eq!(
            results.code,
            if case == "unavailable" {
                Code::Container
            } else {
                Code::Model
            }
        );
    }
}

#[tokio::test]
async fn one_session_checks_two_claims_and_only_publishes_the_verified_fix() {
    let setup = Setup::new();
    let mut limits = RequestLimits::new(None, &setup.host);
    let mut report = setup.report(vec![finding("first.rs"), finding("second.rs")]);
    let mut sent = 0;
    let mut turn = Value::Null;
    let mut outputs = Vec::new();
    let mut pending = Vec::new();
    let results = run(&profile(),&report.findings,&setup.diff,&mut limits,&mut setup.repo(),async |body| {
        sent += 1;
        let body:Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"],"verifier");
        assert_eq!(body["reasoning"]["effort"],"high");
        assert_eq!(body["store"],false);
        let input = body["input"].as_array().unwrap();
        let initial:Value = serde_json::from_str(input[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(initial["candidates"].as_array().unwrap().len(),2);
        assert_eq!(body["tools"].as_array().unwrap().len(),4);
        if sent == 1 {
            assert_eq!(input.len(),1);
            assert_eq!(body["tool_choice"],"required");
            Ok((json!({"output":[
                {"type":"reasoning","text":"not part of the transcript"},
                call("h","Read",json!({"path":"head/first.rs"})),
                call("b","Read",json!({"path":"base/first.rs"})),
                call("g","Grep",json!({"path":"head","query":"guard"}))
            ]}),840))
        } else {
            assert_eq!(body["tool_choice"],"required");
            assert_eq!(input.len(),7);
            for (index,line) in ["discard()","preserve()","guard()"].into_iter().enumerate() {
                assert_eq!(input[1+index]["call_id"],input[4+index]["call_id"]);
                assert!(input[4+index]["output"].as_str().unwrap().contains(line));
            }
            let mut first = answer("A","confirmed","head/first.rs");
            first["evidence"].as_array_mut().unwrap().push(json!({"path":"base/first.rs","start":1,"end":1}));
            first["code_fix"] = json!({"original":["discard()"],"replacement":["preserve()"]});
            let second = answer("B","false_positive","head/second.rs");
            Ok((json!({"output":[call("final","StructuredOutput",json!({"results":[second,first]}))]}),210))
        }
    },async |frame| {
        match frame["type"].as_str().unwrap() {
            "start" => {
                turn = first_turn(frame).await?;
                return Ok(turn.clone());
            }
            "model_result" => {
                pending = frame["body"]["output"].as_array().unwrap().clone();
                if pending[0]["name"] == "StructuredOutput" {
                    let submission:Value = serde_json::from_str(pending[0]["arguments"].as_str().unwrap()).unwrap();
                    return Ok(json!({"type":"result","body":submission}));
                }
                assert_eq!(pending.len(),3);
                turn["body"]["input"].as_array_mut().unwrap().extend(pending.clone());
            }
            "tool_result" => {
                let tool = pending.pop().unwrap();
                outputs.push(json!({"type":"function_call_output","call_id":tool["call_id"],
                    "output":frame["body"].to_string()}));
                if pending.is_empty() {
                    turn["body"]["input"].as_array_mut().unwrap().extend(outputs.drain(..).rev());
                    return Ok(turn.clone());
                }
            }
            _ => panic!("unexpected frame"),
        }
        let tool = pending.last().unwrap();
        let args:Value = serde_json::from_str(tool["arguments"].as_str().unwrap()).unwrap();
        Ok(json!({"type":"tool","name":tool["name"],"call_id":tool["call_id"],"arguments":args}))
    }).await.unwrap();
    assert_eq!(sent, 2);
    assert_eq!(results[1].status, Status::Contradicted);
    apply_outcomes(
        &setup.job,
        &mut report,
        &setup.diff,
        VerificationMode::AgenticCli,
        results,
    )
    .unwrap();
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].location.path, "first.rs");
    assert_eq!(
        report.findings[0].replacement_lines.as_ref().unwrap(),
        &["preserve()"]
    );
    assert_eq!(report.evidence.len(), 2);
    assert!(report
        .evidence
        .iter()
        .any(|e| e.revision.revision_id == "base"));
    assert!(report
        .evidence
        .iter()
        .any(|e| e.revision.revision_id == "head"));
    assert!(report.run.coverage_complete && report.verification_gaps.is_empty());
    assert_eq!(report.decision, Decision::NeedsChanges);
}

#[test]
fn invalid_ids_cannot_swap_or_silently_drop_a_candidate() {
    let first = finding("first.rs");
    let second = finding("second.rs");
    let a = answer("A", "confirmed", "head/first.rs");
    for invalid in [
        json!([a]),
        json!([a, a]),
        json!([a, answer("C", "confirmed", "head/second.rs")]),
        json!([a, answer("B", "unknown", "head/second.rs")]),
        json!([a, {"id":"B"}]),
    ] {
        assert!(verdict::outcomes(
            &json!({"results":invalid}).to_string(),
            &[&first, &second],
            |_, _| true
        )
        .is_err());
    }
}

fn apply_cli(setup: &Setup, findings: Vec<Finding>, results: Value) -> crate::domain::Report {
    let mut report = setup.report(findings);
    let candidates: Vec<_> = report.findings.iter().collect();
    let raw = json!({"results":results}).to_string();
    let outcomes = verdict::outcomes(&raw, &candidates, |base, loc| {
        !base && loc.path == "first.rs" && loc.end_line == 1
    })
    .unwrap();
    apply_outcomes(
        &setup.job,
        &mut report,
        &setup.diff,
        VerificationMode::AgenticCli,
        outcomes,
    )
    .unwrap();
    report
}

#[test]
fn cli_can_expand_the_edit_but_cannot_replace_unrelated_lines() {
    let mut setup = Setup::new();
    setup.diff.files[0].hunk_text = "@@ -1 +1,2 @@\n-preserve()\n+discard()\n+finish()\n".into();
    for (start, original) in [(1, vec!["discard()", "finish()"]), (2, vec!["finish()"])] {
        let mut item = answer("A", "confirmed", "head/first.rs");
        item["code_fix"] = json!({"start_line":start,"original":original,"replacement":["preserve()"]});
        let report = apply_cli(&setup, vec![finding("first.rs")], json!([item]));
        let f = &report.findings[0];
        assert_eq!(f.location.end_line, 1);
        assert_eq!(f.replacement_lines.is_some(), start == 1);
        assert_eq!(f.suggestion_location.as_ref().map(|loc| loc.end_line), (start == 1).then_some(2));
    }
}

#[test]
fn independent_ratings_are_required_only_for_confirmed_claims() {
    let candidate = finding("first.rs");
    let schema = verdict::definition(1);
    let item = &schema["parameters"]["properties"]["results"]["items"];
    assert!(item["required"].as_array().unwrap().contains(&json!("severity")));
    assert!(verdict::instructions().contains(crate::review_batches::IMPACT_GUIDE));
    for rating in [None, Some(Value::Null), Some(json!("P4")), Some(json!(2))] {
        let mut result = json!({"id":"A","verdict":"confirmed"});
        if let Some(value) = rating {
            result["severity"] = value;
        }
        let raw = json!({"results":[result]}).to_string();
        assert!(verdict::outcomes(&raw, &[&candidate], |_, _| true).is_err());
    }
}

#[test]
fn four_medium_candidates_take_independent_ratings_by_id() {
    let setup = Setup::new();
    let claims = [
        "Noncanonical input selects a different fallback",
        "Unexpected dispatch terminates a worker",
        "Error response omits required metadata",
        "Undocumented receiver binding changed",
    ];
    let findings = claims.iter().enumerate().map(|(i, title)| {
        let mut f = finding("first.rs");
        f.id = format!("F-{i}");
        f.title = title.to_string();
        f.severity = Severity::Medium;
        f
    }).collect();
    let mut report = apply_cli(&setup, findings, json!([
        {"id":"D","verdict":"confirmed","severity":"P3"},
        {"id":"C","verdict":"confirmed","severity":"P3"},
        {"id":"A","verdict":"confirmed","severity":"P3"},
        {"id":"B","verdict":"confirmed","severity":"P2"}
    ]));
    assert_eq!(report.decision, Decision::NeedsChanges);
    assert_eq!(report.findings.len(), 4);
    assert_eq!(report.findings[0].id, "F-1");
    assert_eq!(report.findings[0].severity, Severity::Medium);
    assert!(report.findings[1..].iter().all(|f| f.severity == Severity::Low));
    crate::render::attach(&mut report);
    let p = report.presentation.unwrap();
    assert!(p.github_findings["F-1"].starts_with("**P2"));
    assert!(p.github_findings["F-0"].starts_with("**P3"));
    assert_eq!(p.github_summary.matches("#### P3").count(), 3);
}

#[test]
fn continuing_priority_requires_a_verified_impact_change_at_the_causal_edit() {
    for case in [
        "unrelated test", "recited test", "narrowed", "downgrade", "missing citation",
        "base citation", "no impact", "invalid quote", "proven", "direct", "new", "rejected",
    ] {
        let mut setup = Setup::new();
        for file in &mut setup.diff.files {
            file.edits.push(crate::git::LineEdit {
                base_start: 1, base_lines: 1, target_start: 1, target_lines: 1,
            });
        }
        let direct = matches!(case, "direct" | "new");
        let edited = if direct { "first.rs" } else { "second.rs" };
        let old = if case == "downgrade" { "P2" } else { "P3" };
        let mut claim = json!({"title":"Retry loses data","reason":"A retry discards one record",
            "path":"first.rs","start_line":1,"end_line":1,"severity":"P2",
            "suggestion":"Preserve it","verification":"Retry the request","continuing_diagnosis":1});
        setup.job.followup = Some(serde_json::from_value(json!({
            "previous_head":"a".repeat(40),"incremental":true,
            "ranges":[{"path":edited,"start_line":1,"end_line":1}],
            "previous_findings":[{"title":claim["title"],"reason":claim["reason"],"path":"first.rs",
                "published":{"severity":old,"suggestion":"Preserve it","verification":"Retry the request"},
                "current_location":{"path":"first.rs","start_line":1,"end_line":1}}]
        })).unwrap());
        if case == "new" {
            claim.as_object_mut().unwrap().remove("continuing_diagnosis");
            claim["reason"] = json!("Another failure at this site");
        } else if matches!(case, "unrelated test" | "narrowed" | "downgrade" | "rejected") {
            claim["reason"] = json!("A rephrased diagnosis");
        } else {
            if case != "recited test" {
                claim["reason"] = json!("The new batch operation discards every record on retry");
            }
            claim["change_evidence"] = json!({"path":edited,"line":1,
                "quote":if case == "invalid quote" {"other()"} else {"discard()"}});
        }
        let mut report = crate::review::build_report("run", &SourceRevision::default(),
            &SourceRevision::default(), "test", "test", &setup.diff,
            serde_json::from_value(json!({"summary":"Review","decision":"needs_changes",
                "findings":[claim]})).unwrap(), Some(&setup.job));
        let candidates: Vec<_> = report.findings.iter().collect();
        assert_eq!(candidates.len(), 1, "{case}");
        let prompt = verdict::prompt(&candidates, &setup.diff);
        assert!(!prompt["content"].as_str().unwrap().contains("previous_severity"));
        assert_eq!(prompt["content"].as_str().unwrap().contains("impact_change"),
            matches!(case, "proven" | "direct" | "no impact" | "missing citation" | "base citation"), "{case}");
        let mut item = answer("A", "confirmed", &format!("head/{edited}"));
        item["severity"] = json!(if case == "downgrade" { "P3" } else { "P2" });
        if case != "no impact" {
            item["impact_changed"] = json!(true);
        }
        match case {
            "missing citation" => item["evidence"][0]["path"] = json!("head/first.rs"),
            "base citation" => item["evidence"][0]["path"] = json!("base/second.rs"),
            "rejected" => item["verdict"] = json!("false_positive"),
            "narrowed" => item["narrowed"] = json!({"title":"Retry","reason":"One lost record",
                "suggestion":"Keep it","verification":"Check it"}),
            _ => {}
        }
        let raw = json!({"results":[item]}).to_string();
        let outcomes = verdict::outcomes(&raw, &candidates, |_, _| true).unwrap();
        apply_outcomes(&setup.job, &mut report, &setup.diff, VerificationMode::AgenticCli, outcomes).unwrap();
        if case == "rejected" {
            assert!(report.findings.is_empty());
            continue;
        }
        let f = &report.findings[0];
        let saved = json!(f);
        if case == "new" {
            assert!(saved.get("continuation").is_none());
        } else {
            assert_eq!(saved["continuation"], json!({"previous_severity":old}), "{case}");
        }
        let blocking = matches!(case, "proven" | "direct" | "new" | "downgrade");
        assert_eq!(f.severity, if blocking { Severity::Medium } else { Severity::Low }, "{case}");
        assert_eq!(report.decision, if blocking { Decision::NeedsChanges } else { Decision::ReadyForReview }, "{case}");
    }
}

#[test]
fn rating_alone_updates_decision_without_losing_fix_or_assessment() {
    let setup = Setup::new();
    for (before, after, decision) in [
        (Severity::Medium, Severity::Low, Decision::ReadyForReview),
        (Severity::Low, Severity::High, Decision::NeedsChanges),
        (Severity::Medium, Severity::Critical, Decision::NeedsChanges),
    ] {
        let mut f = finding("first.rs");
        f.severity = before;
        let mut report = setup.report(vec![f]);
        report.decision = if before == Severity::Low { Decision::ReadyForReview } else { Decision::NeedsChanges };
        report.scores = Some(serde_json::from_value(json!({"code_quality":{"score":4},"security":{"score":5}})).unwrap());
        report.diagram = Some(serde_json::from_value(json!({"title":"Flow","view":"current","nodes":[],"edges":[]})).unwrap());
        let mut item = answer("A", "confirmed", "head/first.rs");
        item["severity"] = json!(after);
        item["code_fix"] = json!({"original":["discard()"],"replacement":["preserve()"]});
        let raw = json!({"results":[item]}).to_string();
        let outcomes = verdict::outcomes(&raw, &[&report.findings[0]], |_, _| true).unwrap();
        apply_outcomes(&setup.job, &mut report, &setup.diff, VerificationMode::AgenticCli, outcomes).unwrap();
        assert_eq!(report.decision, decision);
        assert_eq!(report.findings[0].severity, after);
        assert_eq!(report.findings[0].id, "first.rs");
        assert_eq!(report.findings[0].evidence_ids.len(), 1);
        assert!(report.findings[0].replacement_lines.is_some());
        assert_eq!(report.summary, "placeholder");
        assert_eq!(report.scores.unwrap().code_quality.score, 4);
        assert_eq!(report.diagram.unwrap().title, "Flow");
    }
}

#[test]
fn bad_citations_never_change_verdicts_or_publish_unobserved_links() {
    let setup = Setup::new();
    for severity in [
        Severity::Critical,
        Severity::High,
        Severity::Medium,
        Severity::Low,
    ] {
        let mut first = finding("first.rs");
        first.severity = severity;
        let mut item = answer("A", "confirmed", "head/first.rs");
        item["severity"] = json!(severity);
        item["external_contract"] = json!(true);
        item["code_fix"] = json!({"original":["stale()"], "replacement":["rewrite()"]});
        item["evidence"] = json!([
            {"path":"base/first.rs","start":1,"end":1},
            {"path":"head/second.rs","start":1,"end":1},
            {"path":"head/../first.rs","start":1,"end":1},
            {"path":"head/first.rs","start":-1,"end":1},
            {"path":"head/first.rs","start":1,"end":2},
            {"path":"head/first.rs","start":1,"end":4294967295u32},
            {"path":"head/first.rs","start":2,"end":1},
            {"path":"first.rs"}, null
        ]);
        let mut report = apply_cli(
            &setup,
            vec![first, finding("second.rs")],
            json!([
                {"id":"B","verdict":"false_positive","evidence":false},item
            ]),
        );
        assert_eq!(report.findings.len(), 1);
        let f = &report.findings[0];
        assert_eq!(f.severity, severity);
        assert_eq!(f.location.path, "first.rs");
        assert!(f.evidence_ids.is_empty() && report.evidence.is_empty());
        assert!(f.replacement_lines.is_none());
        assert!(report.run.coverage_complete && report.verification_gaps.is_empty());
        assert_eq!(
            report.decision,
            if severity == Severity::Low {
                Decision::ReadyForReview
            } else {
                Decision::NeedsChanges
            }
        );
        crate::render::attach(&mut report);
        let comments = report.presentation.unwrap().github_findings;
        assert_eq!(comments.len(), 1);
        assert!(comments["first.rs"].contains("Data loss"));
        assert!(!comments["first.rs"].contains("suggestion\n"));
    }
}

#[test]
fn retain_valid_links_individually_without_requiring_anchor_or_contract_overlap() {
    let setup = Setup::new();
    let mut item = answer("A", "confirmed", "head/first.rs");
    item["external_contract"] = json!(true);
    let valid = item["evidence"][0].clone();
    item["evidence"] = json!([{}, valid, valid, {"path":"head/second.rs","start":1,"end":1}]);
    for _ in 0..25 {
        item["evidence"].as_array_mut().unwrap().push(json!(null));
    }
    let report = apply_cli(&setup, vec![finding("second.rs")], json!([item]));
    assert_eq!(report.findings[0].location.path, "second.rs");
    assert_eq!(report.findings[0].evidence_ids.len(), 1);
    assert_eq!(report.evidence.len(), 1);
    assert_eq!(
        report.evidence[0].location.as_ref().unwrap().path,
        "first.rs"
    );
    assert!(report.run.coverage_complete && report.verification_gaps.is_empty());
}

#[test]
fn explicit_uncertainty_remains_a_nonblocking_gap() {
    let setup = Setup::new();
    let report = apply_cli(
        &setup,
        vec![finding("first.rs")],
        json!([answer("A", "uncertain", "head/unavailable.rs")]),
    );
    assert!(report.run.coverage_complete && report.findings.is_empty());
    assert_eq!(report.verification_gaps.len(), 1);
    assert!(!report.verification_gaps[0].blocking);
}

#[test]
fn similar_confirmed_findings_are_not_merged_by_rust() {
    let setup = Setup::new();
    let mut first = finding("first.rs");
    first.title = "Worker retry drops pending records after timeout".into();
    first.reason = "Worker retry drops pending records whenever the callback runs after shutdown and the timer expires.".into();
    first.suggestion = "Preserve pending records before starting the next worker retry.".into();
    let mut other = first.clone();
    other.title = "Worker retry drops pending records after cancellation".into();
    other.id = "other".into();
    let results = json!([
        answer("A", "confirmed", "head/first.rs"),
        answer("B", "confirmed", "head/first.rs")
    ]);
    let report = apply_cli(&setup, vec![first, other], results);
    assert_eq!(report.findings.len(), 2);
    assert_eq!(report.evidence.len(), 1);
}

#[test]
fn narrowing_keeps_the_confirmed_claim_even_if_its_new_id_was_rejected() {
    let setup = Setup::new();
    let first = finding("first.rs");
    let mut rejected = first.clone();
    rejected.id = crate::review::finding_id(
        &first.revision,
        &first.location,
        "Delayed retry",
        "Timer is stale",
    );
    let mut item = answer("A", "confirmed", "head/first.rs");
    item["severity"] = json!("P2");
    item["narrowed"] = json!({"title":"Delayed retry","reason":"Timer is stale",
        "suggestion":"Reset the timer","verification":"Simulate expiry"});
    item["code_fix"] = json!({"original":["discard()"],"replacement":["preserve()"]});
    let report = apply_cli(
        &setup,
        vec![first, rejected],
        json!([item, answer("B", "false_positive", "head/first.rs")]),
    );
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].title, "Delayed retry");
    assert_eq!(report.findings[0].severity, Severity::Medium);
    assert!(report.findings[0].replacement_lines.is_none());
}

#[tokio::test]
async fn failures_are_not_retried_or_reported_as_clean() {
    let setup = Setup::new();
    let mut limits = RequestLimits::new(None, &setup.host);
    let mut optional = finding("second.rs");
    optional.severity = Severity::Low;
    let report = setup.report(vec![optional, finding("first.rs")]);
    let mut calls = 0;
    let results = run(
        &profile(),
        &report.findings,
        &setup.diff,
        &mut limits,
        &mut setup.repo(),
        async |body| {
            calls += 1;
            let body: Value = serde_json::from_slice(&body).unwrap();
            let payload: Value =
                serde_json::from_str(body["input"][0]["content"].as_str().unwrap()).unwrap();
            assert_eq!(payload["candidates"][0]["path"], "first.rs");
            Err(invalid())
        },
        first_turn,
    )
    .await
    .err()
    .expect("a failed request must stop publication");
    assert_eq!(calls, 1);
    assert_eq!(
        results.diagnostic_code(),
        "review.verifier_invalid_response"
    );
}

#[tokio::test]
async fn all_candidates_share_one_cli_prompt_even_across_large_prs() {
    let setup = Setup::new();
    for count in [0, 1, 5, 7, 27, 161, 300] {
        let mut findings = vec![finding("first.rs"); count];
        for (index, f) in findings.iter_mut().enumerate() {
            f.title = format!("claim {index}");
            if index % 2 == 0 {
                f.severity = Severity::Low;
            }
        }
        let mut starts = 0;
        let mut calls = 0;
        let results = run(
            &profile(),
            &findings,
            &setup.diff,
            &mut RequestLimits::new(None, &setup.host),
            &mut setup.repo(),
            async |body| {
                calls += 1;
                let request: Value = serde_json::from_slice(&body).unwrap();
                let input: Value =
                    serde_json::from_str(request["input"][0]["content"].as_str().unwrap()).unwrap();
                let claims = input["candidates"].as_array().unwrap();
                assert_eq!(claims.len(), count);
                assert!(request.get("max_output_tokens").is_none());
                let results: Vec<_> = claims
                    .iter()
                    .rev()
                    .map(|claim| {
                        assert!(claim.get("severity").is_none());
                        assert!(claim["remedy"].is_string());
                        let index: usize = claim["claim"].as_str().unwrap().strip_prefix("claim ").unwrap().parse().unwrap();
                        let verdict = if index % 2 == 0 {
                            "false_positive"
                        } else {
                            "confirmed"
                        };
                        answer(claim["id"].as_str().unwrap(), verdict, "head/first.rs")
                    })
                    .collect();
                Ok((
                    json!({"output":[call("final","StructuredOutput",json!({"results":results}))]}),
                    50,
                ))
            },
            async |message| {
                if message["type"] == "start" {
                    starts += 1;
                    return first_turn(message).await;
                }
                let result: Value = serde_json::from_str(
                    message["body"]["output"][0]["arguments"].as_str().unwrap(),
                )
                .unwrap();
                Ok(json!({"type":"result","body":result}))
            },
        )
        .await
        .unwrap();
        assert_eq!(starts, usize::from(count > 0));
        assert_eq!(calls, starts);
        assert_eq!(results.len(), count);
        for (index, result) in results.iter().enumerate() {
            assert_eq!(
                result.status,
                if index % 2 == 0 {
                    Status::Contradicted
                } else {
                    Status::Confirmed
                }
            );
        }
    }
}

#[tokio::test]
async fn oversized_candidate_list_is_never_split_or_silently_truncated() {
    let setup = Setup::new();
    let mut limits = RequestLimits::new(None, &setup.host);
    limits.byte_limit = Some(12_000);
    let mut findings = vec![finding("first.rs"); 30];
    for f in &mut findings {
        f.reason = "detail ".repeat(100);
    }
    let results = run(
        &profile(),
        &findings,
        &setup.diff,
        &mut limits,
        &mut setup.repo(),
        async |_| panic!("unexpected provider call"),
        async |_| panic!("unexpected partial CLI session"),
    )
    .await
    .err()
    .expect("oversized requests must stop publication");
    assert_eq!(results.code, Code::ReviewBudget);
}

#[tokio::test]
async fn budgets_apply_to_the_whole_pr_even_when_only_optional_notes_remain() {
    let mut setup = Setup::new();
    let c = profile();
    let mut calls = 0;
    let mut findings = vec![finding("first.rs"); 8];
    findings[7].severity = Severity::Low;
    let results = run(
        &c,
        &findings,
        &setup.diff,
        &mut RequestLimits::new(None, &setup.host),
        &mut setup.repo(),
        async |_| {
            calls += 1;
            Ok((
                json!({"output":[call("read","Read",json!({"path":"head/first.rs"}))]}),
                1000,
            ))
        },
        first_turn,
    )
    .await
    .err()
    .expect("cannot continue an exhausted session");
    assert_eq!(calls, 1);
    assert_eq!(results.code, Code::ReviewBudget);
    setup.host.budget_nano_usd = 100;
    setup.host.model_input_allowance = 50_000;
    setup.host.model_max_request_bytes = 50_000;
    let mut limits = RequestLimits::new(None, &setup.host);
    let mut repo = setup.repo();
    for entries in [&findings[..], &findings[..0]] {
        let results = run(
            &c,
            entries,
            &setup.diff,
            &mut limits,
            &mut repo,
            async |_| panic!("unapproved call"),
            first_turn,
        )
        .await;
        if entries.is_empty() {
            assert!(results.unwrap().is_empty());
        } else {
            assert_eq!(results.err().unwrap().code, Code::ReviewBudget);
        }
    }
    assert_eq!(limits.remaining, 100);
}

#[tokio::test]
async fn managed_review_omits_output_limit_but_hard_budget_reserves_operator_limit() {
    for overage in [true, false] {
        let mut setup = Setup::new();
        setup.host.allow_review_overage = overage;
        setup.host.budget_nano_usd = 10_000_000;
        setup.host.model_input_allowance = 100_000;
        setup.host.model_max_request_bytes = 100_000;
        setup.host.model_max_output_tokens = 10_000;
        let mut limits = RequestLimits::new(None, &setup.host);
        let mut called = false;
        let result = run(
            &profile(),
            &[finding("first.rs")],
            &setup.diff,
            &mut limits,
            &mut setup.repo(),
            async |raw| {
                called = true;
                let body: Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(
                    body.get("max_output_tokens").and_then(Value::as_u64),
                    (!overage).then_some(10_000)
                );
                Err(err(Code::Model, "verification output truncated"))
            },
            first_turn,
        )
        .await;
        assert!(called);
        assert_eq!(limits.remaining < 10_000_000, !overage);
        assert_eq!(
            result.err().unwrap().diagnostic_code(),
            "review.verifier_output_truncated"
        );
    }
}

#[test]
fn hard_reservation_covers_the_most_expensive_route_before_dispatch() {
    let mut setup = Setup::new();
    setup.host.budget_nano_usd = 1000;
    setup.host.model_input_allowance = 100;
    setup.host.model_max_request_bytes = 100;
    setup.host.model_max_output_tokens = 10;
    let mut limits = RequestLimits::new(None, &setup.host);
    let mut config = profile();
    let mut extra = config.pricing.clone();
    extra.long.output = 80;
    config.receipt_pricing.insert("alternate".into(), extra);
    let ledger = Ledger::default();
    ledger.reserve(&config, &mut limits, 10, 10).unwrap();
    assert_eq!(limits.remaining, 150);
    assert!(ledger.reserve(&config, &mut limits, 10, 10).is_err());
}

#[tokio::test]
async fn five_claims_survive_a_metered_cutoff_in_one_cli_session() {
    let setup = Setup::new();
    let findings = vec![finding("first.rs"); 5];
    let mut repo = setup.repo();
    let mut starts = 0;
    let mut calls = 0;
    let results = run(&profile(), &findings, &setup.diff,
        &mut RequestLimits::new(None, &setup.host), &mut repo,
        async |raw| {
            let req: Value = serde_json::from_slice(&raw).unwrap();
            assert!(req.get("max_output_tokens").is_none());
            let prompt: Value = serde_json::from_str(req["input"][0]["content"].as_str().unwrap()).unwrap();
            let candidates = prompt["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(),5);
            calls += 1;
            if calls == 1 {
                return Ok((json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
                    "output":[call("bad","Read",json!({}))]}),100));
            }
            assert_eq!(req["tool_choice"]["name"], "StructuredOutput");
            assert!(req["instructions"].as_str().unwrap().contains("Submit all verdicts"));
            let results = candidates.iter().map(|c| answer(c["id"].as_str().unwrap(), "confirmed","head/first.rs")).collect::<Vec<_>>();
            Ok((json!({"output":[call("final","StructuredOutput",json!({"results":results}))]}),100))
        }, async |msg| {
            if msg["type"]=="start" {
                starts += 1;
                return first_turn(msg).await;
            }
            assert_eq!(msg["body"]["output"][0]["call_id"],"final");
            let body:Value=serde_json::from_str(msg["body"]["output"][0]["arguments"].as_str().unwrap()).unwrap();
            Ok(json!({"type":"result","body":body}))
        }).await.unwrap();
    assert_eq!((calls, starts, results.len()), (2, 1, 5));
    assert!(results.iter().all(|r| r.status == Status::Confirmed));
}

#[tokio::test]
async fn repeated_or_unfunded_cutoff_never_becomes_a_report() {
    let setup = Setup::new();
    for (cost, expected) in [(100, 2), (1000, 1)] {
        let mut calls = 0;
        let result = run(&profile(), &[finding("first.rs")], &setup.diff,
            &mut RequestLimits::new(None, &setup.host), &mut setup.repo(),
            async |_| {
                calls += 1;
                Ok((json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}),cost))
            },first_turn).await;
        assert_eq!(calls, expected);
        assert_eq!(
            result.err().unwrap().diagnostic_code(),
            "review.verifier_output_truncated"
        );
    }
}

#[test]
fn parallel_batches_respect_the_runner_and_never_partially_accept_a_bad_turn() {
    let setup = Setup::new();
    let repo = setup.repo();
    let calls = (0..17)
        .map(|i| call(&format!("r{i}"), "Read", json!({"path":"head/first.rs"})))
        .collect::<Vec<_>>();
    let mut response = json!({"output":calls});
    let ids = HashSet::new();
    let legacy = turn::parallel_limit(&json!({}));
    let current = turn::parallel_limit(&json!({"max_parallel_tools":64}));
    assert_eq!(
        turn::parallel_limit(&json!({"max_parallel_tools":1000})),
        MAX_TOOLS
    );
    assert_eq!(
        turn::check(&mut response, &ids, legacy, false, &[], &repo).err(),
        Some("parallel_limit")
    );
    let turn::Turn::Sources(batch) =
        turn::check(&mut response, &ids, current, false, &[], &repo).unwrap()
    else {
        panic!("expected source requests")
    };
    assert_eq!(batch.len(), 17);
    for (field, invalid, expected) in [
        ("call_id", "r0", "duplicate_call_id"),
        ("name", "StructuredOutput", "mixed_submission"),
        ("name", "Write", "unknown_function"),
        ("arguments", "[", "invalid_arguments"),
        ("arguments", "{}", "invalid_arguments"),
        (
            "arguments",
            r#"{"path":"head/first.rs","start":0}"#,
            "invalid_arguments",
        ),
    ] {
        let mut bad = response.clone();
        bad["output"][16][field] = json!(invalid);
        assert_eq!(
            turn::check(&mut bad, &ids, current, false, &[], &repo).err(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn incomplete_or_invalid_turn_is_corrected_once_in_the_same_cli_session() {
    let setup = Setup::new();
    let findings = vec![finding("first.rs"); 15];
    let answers = ('A'..='O')
        .map(|id| answer(&id.to_string(), "confirmed", "head/first.rs"))
        .collect::<Vec<_>>();
    let complete = json!({"results":answers});
    let mut repeated = complete.clone();
    repeated["results"][14]["id"] = json!("A");
    let mut missing = complete.clone();
    missing["results"][1]["severity"] = Value::Null;
    let legacy_batch = (0..17)
        .map(|i| call(&format!("r{i}"), "Read", json!({"path":"head/first.rs"})))
        .collect::<Vec<_>>();
    for (bad, expected, final_only) in [
        (
            json!([call(
                "x",
                "StructuredOutput",
                json!({"results":&answers[..14]})
            )]),
            "verdict_count",
            true,
        ),
        (
            json!([call("x", "StructuredOutput", repeated)]),
            "duplicate_verdict",
            true,
        ),
        (
            json!([call("x", "StructuredOutput", missing)]),
            "missing_severity",
            true,
        ),
        (json!(legacy_batch), "parallel_limit", false),
        (json!([]), "no_function_calls", false),
    ] {
        let mut calls = 0;
        let mut starts = 0;
        let mut deliveries = 0;
        let results = run(
            &profile(),
            &findings,
            &setup.diff,
            &mut RequestLimits::new(None, &setup.host),
            &mut setup.repo(),
            async |raw| {
                calls += 1;
                if calls == 1 {
                    return Ok((json!({"output":bad}), 100));
                }
                let body: Value = serde_json::from_slice(&raw).unwrap();
                assert!(body["instructions"].as_str().unwrap().contains(expected));
                assert_eq!(
                    body["tool_choice"]["name"] == "StructuredOutput",
                    final_only
                );
                assert_eq!(body["input"].as_array().unwrap().len(), 1);
                Ok((
                    json!({"output":[call("final","StructuredOutput",complete.clone())]}),
                    100,
                ))
            },
            async |msg| {
                if msg["type"] == "start" {
                    starts += 1;
                    return first_turn(msg).await;
                }
                deliveries += 1;
                assert_eq!(msg["body"]["output"][0]["call_id"], "final");
                Ok(json!({"type":"result","body":complete}))
            },
        )
        .await
        .unwrap();
        assert_eq!((calls, starts, deliveries, results.len()), (2, 1, 1, 15));
    }
}

#[tokio::test]
async fn repeated_or_unfunded_malformed_turn_fails_without_forwarding_it() {
    let setup = Setup::new();
    for (cost, expected) in [(100, 2), (1000, 1)] {
        let mut calls = 0;
        let result = run(
            &profile(),
            &[finding("first.rs")],
            &setup.diff,
            &mut RequestLimits::new(None, &setup.host),
            &mut setup.repo(),
            async |_| {
                calls += 1;
                Ok((
                    json!({"output":[call("a","StructuredOutput",json!({"results":[]}))]}),
                    cost,
                ))
            },
            first_turn,
        )
        .await;
        assert_eq!(calls, expected);
        assert_eq!(
            result.err().unwrap().diagnostic_code(),
            "review.verifier_invalid_response"
        );
    }
}
