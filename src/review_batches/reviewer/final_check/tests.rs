use super::*;
use sha2::{Digest, Sha256};
use std::{io::Write, net::TcpListener, path::Path};

const QUESTION: &str =
    "Does DocumentMut accept a leading UTF-8 BOM when strip_unit reads a staged manifest?";
const EDIT: &str = "0.25.21+spec-1.1.0";
const PARSER: &str = "1.1.7+spec-1.1.0";
const IMPORT: &str = "use toml_edit::{DocumentMut, Item as TomlItem, value};";

fn package(dir: &Path, name: &str, version: &str, body: &str) -> String {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(body.len() as u64);
    header.set_cksum();
    let id = format!("{name}-{version}");
    tar.append_data(&mut header, format!("{id}/src/lib.rs"), body.as_bytes())
        .unwrap();
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    std::fs::write(dir.join(format!("{id}.crate")), &bytes).unwrap();
    hex::encode(Sha256::digest(bytes))
}

fn lockfile(edit: &str, parser: &str) -> String {
    format!(
        r#"[[package]]
name = "toml_edit"
version = "{EDIT}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{edit}"
dependencies = ["toml_parser"]

[[package]]
name = "toml_parser"
version = "{PARSER}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{parser}"
"#
    )
}

fn fixtures(dir: &Path) -> String {
    let edit = package(
        dir,
        "toml_edit",
        EDIT,
        r#"impl FromStr for DocumentMut {
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let im = Document::parse(s)?;
        Ok(im.into_mut())
    }
}
impl Document {
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let source = toml_parser::Source::new(raw);
        parse(source.lex())
    }
}"#,
    );
    let parser = package(
        dir,
        "toml_parser",
        PARSER,
        r#"impl Source {
    pub fn lex(&self) -> Lexer {
        Lexer::new(self.input)
    }
}
impl Lexer {
    fn new(input: &str) -> Self {
        if input.as_bytes().starts_with(BOM) {
            skip(BOM.len());
        }
        finish()
    }
}"#,
    );
    lockfile(&edit, &parser)
}

#[test]
fn rust_anything_2714_rejects_bad_pins_and_unsupported_answers() {
    let cache = tempfile::tempdir().unwrap();
    let lock = fixtures(cache.path());
    let resolve = |lock: &str, import: &str| {
        contracts::parse::resolve(
            cache.path(),
            lock,
            "src/lift.rs",
            import,
            "DocumentMut",
            QUESTION,
        )
    };
    for invalid in [
        lock.replace("registry+", "git+"),
        format!("{lock}{lock}"),
        lock.replace("dependencies = [\"toml_parser\"]", ""),
        lock.replace("checksum = \"", "checksum = \"0"),
    ] {
        assert!(resolve(&invalid, IMPORT).is_none());
    }
    assert!(resolve(&lock, "use other::DocumentMut;").is_none());
    let (sources, start) = resolve(&lock, IMPORT).unwrap();
    let fresh = Evidence {
        sources,
        behavior_start: Some(start),
    };
    let entry = json!({"source":1,"quote":"Document::parse(s)?"});
    let implementation = json!({"source":start,"quote":"input.as_bytes().starts_with(BOM)"});
    for citations in [
        json!([]),
        json!([entry]),
        json!([implementation]),
        json!([entry,{"source":999,"quote":"made up code"}]),
        json!([entry,{"source":start,"quote":"reject(BOM)"}]),
        json!([entry,{"source":start,"quote":"fn new(input: &str)"}]),
    ] {
        let answer = json!({"status":"resolved","summary":"Checked.","evidence":citations});
        assert!(fresh
            .resolution(&answer.to_string(), QUESTION, "")
            .is_none());
    }
    for reply in [
        "invalid",
        r#"{"status":"unresolved"}"#,
        r#"{"decision":"ready"}"#,
    ] {
        assert!(fresh.resolution(reply, QUESTION, "").is_none());
    }
    std::fs::write(
        cache.path().join(format!("toml_parser-{PARSER}.crate")),
        b"wrong",
    )
    .unwrap();
    assert!(resolve(&lock, IMPORT).is_none());
}

#[test]
#[ignore = "requires both pinned crate archives in INKSPECT_CRATE_CACHE"]
fn rust_anything_2714_real_locked_parser_chain() {
    let lock = lockfile(
        "88497dab46de5bf343ec66b05c251e48c6213f3e9170c70a70a823f7abe886a4",
        "0bb28d6e049a9766c3bd91a8326e6179f5b132dec87906bb97018ef7a2f3431a",
    );
    // Optionally use the public PR head files instead of the reduced manifest.
    let (lock, source) = if let Some(dir) = std::env::var_os("INKSPECT_TEST_PR_2714") {
        let read = |file: &str, sha: &str| {
            let text = std::fs::read_to_string(Path::new(&dir).join(file)).unwrap();
            assert_eq!(hex::encode(Sha256::digest(text.as_bytes())), sha);
            assert!(!indexer::contains_secret(&text));
            text
        };
        (
            read(
                "Cargo.lock",
                "3fbfae3765601dd669476e3e94b4950f6e1d90a4cd0de1535995f186812cd1f4",
            ),
            read(
                "src/lift.rs",
                "37fb304c32af44ced90fe25d6cef5ee580661650084d8ca0932d05c83d91709d",
            ),
        )
    } else {
        (lock, IMPORT.to_owned())
    };
    let (sources, start) = contracts::parse::resolve(
        &contracts::cache_dir().unwrap(),
        &lock,
        "src/lift.rs",
        &source,
        "DocumentMut",
        QUESTION,
    )
    .unwrap();
    let context = sources
        .iter()
        .map(|s| s.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for term in [
        "impl FromStr for DocumentMut",
        "Document::parse(s)",
        "toml_parser::Source::new",
        "parser::parse_document",
        "source.lex()",
        "Lexer::new(self.input)",
        "starts_with(BOM)",
        "stream.next_slice(offset)",
        r#"b"\xEF\xBB\xBF""#,
    ] {
        assert!(context.contains(term), "missing {term} from {context}");
    }
    assert!(sources[start].path.contains("toml_parser-"));
    let fresh = Evidence {
        sources,
        behavior_start: Some(start),
    };
    let reply = json!({"status":"resolved","summary":"The lexer skips the leading BOM.",
        "evidence":[{"source":1,"quote":"Document::parse(s)?"},{"source":start,"quote":"input.as_bytes().starts_with(BOM)"}]});
    assert!(fresh.resolution(&reply.to_string(), QUESTION, "").is_some());
}

fn test_client(address: std::net::SocketAddr) -> aws_sdk_bedrockruntime::Client {
    use aws_sdk_bedrockruntime::{
        config::{Credentials, Region},
        Client, Config,
    };
    Client::from_conf(
        Config::builder()
            .behavior_version_latest()
            .region(Region::new("us-east-1"))
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .credentials_provider(Credentials::new("fixture", "fixture", None, None, "test"))
            .endpoint_url(format!("http://{address}"))
            .build(),
    )
}

fn mock_reviewer(
    respond: impl Fn(usize, &str) -> Value + Send + 'static,
) -> (ReviewModel, impl FnOnce() -> usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let model = ReviewModel::with_test_client(test_client(address));
    let server = std::thread::spawn(move || {
        let mut turns = 0;
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            if stream.peek(&mut [0]).unwrap() == 0 {
                break;
            }
            let (request, body) = crate::review_batches::tests::read_request(&stream);
            let response = if request.contains("/count-tokens ") {
                json!({"inputTokens":1000})
            } else {
                let user = body["messages"][0]["content"][0]["text"].as_str().unwrap();
                let reply = respond(turns, user);
                turns += 1;
                json!({"output":{"message":{"role":"assistant","content":[{"text":reply.to_string()}]}},
                    "stopReason":"end_turn","usage":{"inputTokens":50,"outputTokens":10,"totalTokens":60}})
            }.to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
        }
        turns
    });
    (model, move || {
        drop(std::net::TcpStream::connect(address));
        server.join().unwrap()
    })
}

// erkamyaman/rust-anything#2714. Both investigation rounds are spent on
// local code. A clean supplemental diff pass alone must not clear the gap.
#[tokio::test]
async fn rust_anything_2714_checks_staged_manifest_after_both_rounds() {
    for mode in [
        "verified",
        "last_slot",
        "all_used",
        "host_limit",
        "no_cache",
        "bad_quote",
        "unresolved",
        "limit",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let lock = fixtures(cache.path());
        let before = "let doc = text.parse::<DocumentMut>();";
        let after = "let doc = without_bom(&text).parse::<DocumentMut>();";
        let source=format!("{IMPORT}\n{after}\nfn strip_unit(staged: &str) {{\n    let doc: DocumentMut = staged.parse().unwrap();\n}}\n{}", "// padding to omit the full snapshot\n".repeat(3000));
        let path = "src/lift.rs";
        let job = crate::review_batches::source_fixture::trees(
            dir.path(),
            &[
                (path, before.as_bytes(), source.as_bytes()),
                ("Cargo.lock", lock.as_bytes(), lock.as_bytes()),
            ],
        );
        let head = PinnedHead {
            dir: dir.path(),
            token: "",
            policy: None,
        };
        let diff = DiffSummary {
            files: vec![ChangedFile {
                path: path.into(),
                base_path: path.into(),
                kind: "modified".into(),
                unknown: false,
                excerpt: String::new(),
                hunk_text: format!("@@ -2 +2 @@\n-{before}\n+{after}\n"),
                edits: vec![crate::git::parse_hunk_header("-2 +2 @@").unwrap()],
            }],
        };
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../../../../examples/host.example.json")).unwrap();
        host.review_strategy = ReviewStrategy::Agentic;
        // The two investigation rounds can use 12 slots, including initial
        // context. A larger host allowance should still fund the final read.
        host.retrieval.max_files = match mode {
            "last_slot" => 13,
            "all_used" => 14,
            _ => 12,
        };
        host.retrieval.content_bytes = 48_000;
        if mode == "limit" {
            host.input_nano_usd = 0;
            host.output_nano_usd = 1;
            host.budget_nano_usd = 3 * host.model_max_output_tokens as u64;
            host.model_input_allowance = 150_000;
            host.model_max_request_bytes = 180_000;
        }
        let mut limits = RequestLimits::new(None, &host);
        limits.crate_cache = (mode != "no_cache").then(|| cache.path().to_owned());
        let (model, finish_calls) = mock_reviewer(move |turns, user| match turns {
            0 | 1 => {
                let symbol = if turns == 0 {
                    "strip_unit"
                } else {
                    "without_bom"
                };
                let mut requests = vec![json!({"tool":"find_references","query":symbol})];
                if matches!(mode, "last_slot" | "all_used" | "host_limit") {
                    let count = if turns == 0 || mode == "all_used" {
                        6
                    } else {
                        5
                    };
                    for i in 1..count {
                        requests.push(
                            json!({"tool":"list_files","query":format!("module_{turns}_{i}")}),
                        );
                    }
                }
                json!({"requests":requests})
            }
            2 => {
                assert!(
                    user.contains("\"rounds_left\":0") && user.contains("staged.parse()"),
                    "{user}"
                );
                json!({"submit_review":{"summary":QUESTION,"decision":"needs_evidence","findings":[],"scores":{
                                "code_quality":{"score":5,"rationale":"Narrow change"},"security":{"score":5,"rationale":"No exposure"}}}})
            }
            3 => {
                assert!(user.contains("known_candidates"));
                json!({"summary":"Looks fine","decision":"ready","findings":[]})
            }
            4 => {
                let input: Value = serde_json::from_str(user.lines().last().unwrap()).unwrap();
                assert_eq!(input["question"], QUESTION);
                let sources = input["fresh_sources"].as_array().unwrap();
                assert_eq!(sources[0]["content"], IMPORT);
                let index = sources
                    .iter()
                    .position(|s| s["content"].as_str().unwrap().contains("starts_with(BOM)"))
                    .unwrap();
                let quote = if mode == "bad_quote" {
                    "reject(BOM)"
                } else {
                    "input.as_bytes().starts_with(BOM)"
                };
                if mode == "unresolved" {
                    json!({"status":"unresolved"})
                } else {
                    json!({"status":"resolved","summary":"Discovery strips the BOM. The staged parser already skips it.",
                                "evidence":[{"source":1,"quote":"Document::parse(s)?"},{"source":index,"quote":quote}]})
                }
            }
            _ => panic!("unexpected model turn"),
        });
        let result = super::super::run(
            &model,
            &host,
            &job,
            "Support BOM-prefixed manifests",
            "",
            &diff,
            &[],
            &job.target_revision(),
            &SourceRevision::default(),
            None,
            Some(&head),
            &mut limits,
        )
        .await;
        let calls = finish_calls();
        let report = result.unwrap();
        assert_eq!(
            calls,
            match mode {
                "limit" => 3,
                "no_cache" | "host_limit" => 4,
                _ => 5,
            },
            "{mode}"
        );
        assert!(report.findings.is_empty());
        if matches!(mode, "verified" | "last_slot" | "all_used") {
            assert_eq!(report.decision, Decision::ReadyForReview);
            assert!(report.run.coverage_complete && report.verification_gaps.is_empty());
            assert!(report.summary.contains("already skips"));
        } else {
            assert_eq!(report.summary, QUESTION);
            assert_eq!(report.decision, Decision::NeedsEvidence);
            assert!(!report.run.coverage_complete && report.verification_gaps[0].blocking);
        }
    }
}

#[tokio::test]
async fn local_check_only_cites_new_source_from_the_reviewed_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = "src/decoder.rs";
    let job = crate::review_batches::source_fixture::fixture(
        dir.path(),
        path,
        b"fn decode_value() { reject(); }",
        b"fn decode_value() { accept(); }",
    );
    let head = PinnedHead {
        dir: dir.path(),
        token: "",
        policy: None,
    };
    let diff = DiffSummary { files: vec![] };
    let mut repo = tools::Repository {
        head: Some(&head),
        job: &job,
        diff: &diff,
        related: vec![],
        index: None,
        queries_left: 0,
        searches: Default::default(),
        lookup: Default::default(),
        opened: Default::default(),
        opened_large: Default::default(),
        head_paths: None,
        base_paths: None,
    };
    let mut pending = Pending {
        question: "Check `decode_value` before deciding.".into(),
        user: String::new(),
        ledger: Ledger::new(),
        bytes_left: 4000,
        remaining_tools: 1,
        semantic_left: 0,
    };
    let fresh = collect(&mut repo, &mut pending, None).await.unwrap();
    let answer = |quote: &str| {
        json!({"status":"resolved","summary":"The decoder accepts the value.",
        "evidence":[{"source":0,"quote":quote}]})
        .to_string()
    };
    assert!(fresh
        .resolution(&answer("accept();"), &pending.question, &pending.user)
        .is_some());
    assert!(fresh
        .resolution(&answer("reject();"), &pending.question, &pending.user)
        .is_none());
    let earlier = json!({"content":"fn decode_value() { accept(); }\n"}).to_string();
    assert!(fresh
        .resolution(&answer("accept();"), &pending.question, &earlier)
        .is_none());
    assert!(collect(&mut repo, &mut pending, None).await.is_none());
    pending.ledger.clear();
    pending.user = earlier;
    assert!(collect(&mut repo, &mut pending, None).await.is_none());
}

#[tokio::test]
async fn final_check_keeps_verified_notes_and_explains_unresolved_questions() {
    const FACT: &str = "Does `codec.wire_size` store the length in bytes?";
    const PRODUCER: &str = "def wire_size(data): return len(data.encode())";
    let dir = tempfile::tempdir().unwrap();
    let job = crate::review_batches::source_fixture::trees(
        dir.path(),
        &[
            ("pkg/stream/send.py", b"send(1)", b"send(10, 10)"),
            (
                "pkg/stream/codec.py",
                PRODUCER.as_bytes(),
                PRODUCER.as_bytes(),
            ),
            ("pkg/another/codec.py", b"wire_size = 0", b"wire_size = 0"),
        ],
    );
    let head = PinnedHead {
        dir: dir.path(),
        token: "",
        policy: None,
    };
    let (diff, _) =
        crate::git::diff_with_policy(dir.path(), &job.base_sha, &job.head_sha, "", None)
            .await
            .unwrap();
    for mode in [
        "supplement",
        "primary",
        "unresolved",
        "no_budget",
        "blocking",
    ] {
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../../../../examples/host.example.json")).unwrap();
        host.review_strategy = ReviewStrategy::Agentic;
        host.retrieval.max_files = if mode == "no_budget" { 1 } else { 4 };
        host.retrieval.content_bytes = 48_000;
        let (model, finish) = mock_reviewer(move |turn, user| {
            let severity = if mode == "blocking" { "P2" } else { "P3" };
            let mut note = json!({"title":"Duplicated limit","severity":severity,
                "reason":"The limits can drift.","suggestion":"Share one value.","verification":"Check both limits."});
            match turn {
                0 => {
                    json!({"requests":[{"tool":"read_file","path":"pkg/stream/send.py","start":1}]})
                }
                1 => {
                    note["location"] = json!("A1");
                    let findings = if mode == "primary" {
                        vec![note]
                    } else {
                        vec![]
                    };
                    json!({"submit_review":{"summary":format!("Updates the limits. {FACT}"),
                        "decision":"needs_evidence","findings":findings}})
                }
                2 | 3 => {
                    assert!(user.contains("known_candidates"));
                    note["path"] = json!("pkg/stream/send.py");
                    note["start_line"] = json!(1);
                    note["end_line"] = json!(1);
                    let findings = if turn == 2 && mode != "primary" {
                        vec![note]
                    } else {
                        vec![]
                    };
                    json!({"summary":"Supplemental pass","decision":"ready","findings":findings})
                }
                4 => {
                    assert!(user.contains("Duplicated limit"), "{user}");
                    json!({"status":"confirmed","premise":"Duplicated limit","external_contract":false,
                        "evidence":[{"source":0,"quote":"send(10, 10)","role":"trigger"},
                                    {"source":0,"quote":"send(10, 10)","role":"premise"}]})
                }
                5 => {
                    assert!(user.contains("verified_findings"));
                    json!({"summary":"Updates both limits.","decision":"ready","findings":[],
                        "scores":{"code_quality":{"score":5,"rationale":"Narrow change"},
                                  "security":{"score":5,"rationale":"No exposure"}},
                        "change_alignment":{"level":"aligned","rationale":"Updates both limits."}})
                }
                6 => {
                    let extra: Value = serde_json::from_str(user.lines().last().unwrap()).unwrap();
                    assert!(extra["question"].as_str().unwrap().ends_with(FACT));
                    assert_eq!(extra["fresh_sources"][0]["content"], PRODUCER);
                    if mode == "unresolved" {
                        json!({"status":"unresolved"})
                    } else {
                        json!({"status":"resolved","summary":"The codec counts encoded bytes.",
                            "evidence":[{"source":0,"quote":"return len(data.encode())"}]})
                    }
                }
                _ => panic!("unexpected model turn"),
            }
        });
        let result = super::super::run(
            &model,
            &host,
            &job,
            "Adjust stream limits",
            "",
            &diff,
            &[],
            &job.target_revision(),
            &SourceRevision::default(),
            None,
            Some(&head),
            &mut RequestLimits::new(None, &host),
        )
        .await;
        let calls = finish();
        let mut report = result.unwrap();
        assert_eq!(
            calls,
            if matches!(mode, "no_budget" | "blocking") {
                6
            } else {
                7
            },
            "{mode}"
        );
        assert_eq!(report.findings.len(), 1);
        assert!(!report.findings[0].evidence_ids.is_empty());
        assert!(report.scores.is_some());
        crate::render::attach(&mut report);
        let presentation = report.presentation.as_ref().unwrap();
        let resolved = matches!(mode, "primary" | "supplement");
        assert_eq!(report.run.coverage_complete, resolved);
        assert_eq!(report.verification_gaps.is_empty(), resolved);
        if resolved {
            assert_eq!(report.decision, Decision::ReadyForReview);
            assert!(report.summary.contains("encoded bytes"));
        } else {
            assert_eq!(report.verification_gaps[0].reason, FACT);
            assert_eq!(
                report.decision,
                if mode == "blocking" {
                    Decision::NeedsChanges
                } else {
                    Decision::NeedsEvidence
                }
            );
        }
        for text in [&presentation.github_summary, &presentation.markdown] {
            assert_eq!(
                text.matches(FACT).count(),
                usize::from(!resolved),
                "{mode}: {text}"
            );
            assert!(text.contains("Duplicated limit"));
        }
    }
}

// PR #334, reduced to a documentation follow-up. The captured excerpt lacks
// a heading. Only a separate, pinned passage can tie the option to its profile.
#[tokio::test]
async fn wiki_334_checks_lowercase_profile_after_followup_without_closing_other_threads() {
    const GAP: &str = "The follow-up clarifies IDA support. Confirm whether the hexrays profile accepts the idat option.";
    const PASSAGE: &str = "The hexrays profile supports both idalib and idat backends.";
    const EXCERPT: &str = "This profile supports both idalib and idat backends.";
    const PAGE: &str = "The `hexrays` profile accepts `idat`.";
    for mode in [
        "verified",
        "prior_only",
        "scope_only",
        "missing",
        "exhausted",
        "bad_quote",
        "extra_thread",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let provider = if mode == "missing" { EXCERPT } else { PASSAGE };
        let mut job = crate::review_batches::source_fixture::trees(
            dir.path(),
            &[
                ("guide.md", b"Old text", PAGE.as_bytes()),
                ("excerpt.md", EXCERPT.as_bytes(), EXCERPT.as_bytes()),
                ("provider.md", PASSAGE.as_bytes(), provider.as_bytes()),
            ],
        );
        if mode != "prior_only" {
            job.followup = Some(
                serde_json::from_value(json!({
                    "incremental":true,"previous_head":"a".repeat(40),
                    "ranges":[{"path":"guide.md","start_line":1,"end_line":1}]
                }))
                .unwrap(),
            );
        }
        if mode != "scope_only" {
            for thread in ["fixed", "open"] {
                job.prior_findings.push(crate::config::PriorFinding {
                    thread: thread.into(),
                    path: "guide.md".into(),
                    title: "Profile".into(),
                    reason: "Ambiguous backend".into(),
                    suggestion: "Name the profile".into(),
                });
            }
        }
        let diff = DiffSummary {
            files: vec![ChangedFile {
                path: "guide.md".into(),
                base_path: "guide.md".into(),
                kind: "modified".into(),
                unknown: false,
                excerpt: String::new(),
                hunk_text: format!("@@ -1 +1 @@\n-Old text\n+{PAGE}\n"),
                edits: vec![crate::git::parse_hunk_header("-1 +1 @@").unwrap()],
            }],
        };
        let head = PinnedHead {
            dir: dir.path(),
            token: "",
            policy: None,
        };
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../../../../examples/host.example.json")).unwrap();
        host.review_strategy = ReviewStrategy::Agentic;
        host.retrieval.max_files = if mode == "exhausted" { 2 } else { 4 };
        host.retrieval.content_bytes = 48_000;
        let (model, finish_calls) = mock_reviewer(move |turn, user| match turn {
            0 => json!({"requests":[{"tool":"read_file","path":"guide.md","start":1}]}),
            1 => json!({"requests":[{"tool":"read_file","path":"excerpt.md","start":1}]}),
            2 => {
                assert!(user.contains(EXCERPT) && user.contains("\"rounds_left\":0"));
                let resolved = if mode == "scope_only" {
                    json!([])
                } else {
                    json!([{"thread":"fixed","location":"A1","explanation":"The guide names the profile."}])
                };
                json!({"submit_review":{"summary":GAP,"decision":"needs_evidence","findings":[],
                    "resolved_findings":resolved,"scores":{
                    "code_quality":{"score":5,"rationale":"Clearer wording"},
                    "security":{"score":5,"rationale":"No exposure"}}}})
            }
            3 => {
                let input: Value = serde_json::from_str(user.lines().last().unwrap()).unwrap();
                assert_eq!(input["question"], GAP);
                assert_eq!(input["fresh_sources"][0]["path"], "provider.md");
                assert_eq!(input["fresh_sources"][0]["content"], PASSAGE);
                let quote = if mode == "bad_quote" {
                    "idat is required"
                } else {
                    PASSAGE
                };
                let mut answer = json!({"status":"resolved","summary":"The provider confirms both backends.",
                    "evidence":[{"source":0,"quote":quote}]});
                if mode == "extra_thread" {
                    answer["resolved_findings"] = json!([{"thread":"open"}]);
                }
                answer
            }
            _ => panic!("unexpected model turn"),
        });
        let result = super::super::run(
            &model,
            &host,
            &job,
            "Clarify provider support",
            "",
            &diff,
            &[],
            &job.target_revision(),
            &SourceRevision::default(),
            None,
            Some(&head),
            &mut RequestLimits::new(None, &host),
        )
        .await;
        assert_eq!(
            finish_calls(),
            if matches!(mode, "missing" | "exhausted") {
                3
            } else {
                4
            },
            "{mode}"
        );
        let report = result.unwrap();
        assert!(report.findings.is_empty());
        assert_eq!(
            report.resolved_findings.len(),
            usize::from(mode != "scope_only")
        );
        if mode != "scope_only" {
            assert_eq!(report.resolved_findings[0].thread, "fixed");
        }
        if matches!(mode, "verified" | "prior_only" | "scope_only") {
            assert_eq!(report.decision, Decision::ReadyForReview);
            assert!(report.run.coverage_complete && report.verification_gaps.is_empty());
        } else {
            assert_eq!(report.decision, Decision::NeedsEvidence);
            assert_eq!(report.summary, GAP);
            assert!(!report.run.coverage_complete && report.verification_gaps[0].blocking);
        }
    }
}

mod semantic;
