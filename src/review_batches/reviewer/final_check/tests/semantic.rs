use super::*;
use crate::retrieval::{
    chunk_point_id,
    cohere::Bedrock,
    pull::semantic,
    qdrant::{Manifest, Qdrant},
    Chunk, Namespace, Schema,
};

const QUESTION: &str = "Does the `hexrays` profile allow the `idat` backend?";
const EXCERPT: &str = "This profile accepts two headless backends.";
// Neither literal identifier occurs in the evidence. Only semantic search
// can connect this passage to the question.
const PASSAGE: &str = "Official Hex-Rays profile: IDALIB and IDAT are supported.";
const LITERAL: &str = "Official hexrays profile: idalib and idat are supported.";

// Exercise the real document cache, grouped repository search, head validation
// and rerank with local endpoints. No external service or provider keys.
fn retrieval(
    job: &ReviewJob,
    indexed: &str,
    mode: &'static str,
) -> (Qdrant, Bedrock, impl FnOnce() -> (usize, usize)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let ns = Namespace::for_revision(&job.target_revision());
    let mut chunk = Chunk {
        key: String::new(),
        path: "manual.md".into(),
        start_line: 1,
        end_line: 1,
        file_sha256: String::new(),
        content: indexed.into(),
    };
    chunk.key = chunk.computed_key();
    let id = chunk_point_id(&ns, &Schema::cohere(3), "snapshot", &chunk.key);
    let point = json!({"id":id,"payload":{"kind":"chunk","chunk":chunk,"content":indexed}});
    let server = std::thread::spawn(move || {
        let (mut queries, mut ranks) = (0, 0);
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            if stream.peek(&mut [0]).unwrap() == 0 {
                break;
            }
            let (request, body) = crate::review_batches::tests::read_request(&stream);
            let path = request.split_whitespace().nth(1).unwrap();
            let response = if path.contains("mock-embed") {
                assert_eq!(body["input_type"], "search_query");
                let expected = if mode == "exhausted" {
                    "provider options"
                } else {
                    QUESTION
                };
                assert_eq!(body["texts"], json!([expected]));
                queries += 1;
                json!({"embeddings":{"float":[[1.,0.,0.]]}})
            } else if path.contains("mock-rerank") {
                ranks += 1;
                assert_eq!(body["query"], QUESTION);
                assert_eq!(body["documents"].as_array().unwrap().len(), 1);
                json!({"results":[{"index":0,"relevance_score":0.99}]})
            } else {
                let result = if request.starts_with("GET ") {
                    json!({"config":{"params":{"vectors":{"size":3,"distance":"Cosine"}}}})
                } else if path.ends_with("/points/delete?wait=true") {
                    json!({"status":"completed"})
                } else if path.ends_with("_review/points") {
                    let ids = body["ids"].as_array().unwrap();
                    assert_eq!(ids.len(), 1);
                    json!([{"id":ids[0],"payload":{"kind":"review_document_v1","expires":u64::MAX}}])
                } else if path.ends_with("_review/points/query") {
                    assert!(matches!(mode, "exhausted" | "duplicate"));
                    json!({"points":[]})
                } else if path.ends_with("/points/query/groups") {
                    assert_eq!(body["filter"]["must"][6]["match"]["value"], "snapshot");
                    match mode {
                        "exhausted" | "duplicate" => json!({"groups":[]}),
                        "fallback" => json!({"invalid":true}),
                        _ => json!({"groups":[{"id":"manual.md","hits":[point]}]}),
                    }
                } else {
                    panic!("unexpected retrieval request: {request}")
                };
                json!({"status":"ok","result":result})
            };
            let response = response.to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
        }
        (queries, ranks)
    });
    (
        Qdrant::test_server(format!("http://{address}")),
        Bedrock::with_test_client(test_client(address), 3),
        move || {
            drop(std::net::TcpStream::connect(address));
            server.join().unwrap()
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wiki_334_document_only_followup_checks_fresh_semantic_evidence() {
    for mode in [
        "verified",
        "stale",
        "repeated",
        "exhausted",
        "duplicate",
        "fallback",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let indexed = if mode == "repeated" { EXCERPT } else { PASSAGE };
        let actual = match mode {
            "stale" => "Different profile.",
            "fallback" => LITERAL,
            _ => indexed,
        };
        let page = "The `hexrays` profile allows `idat`.";
        let mut job = crate::review_batches::source_fixture::trees(
            dir.path(),
            &[
                ("guide.md", b"Old text", page.as_bytes()),
                ("excerpt.md", EXCERPT.as_bytes(), EXCERPT.as_bytes()),
                ("manual.md", actual.as_bytes(), actual.as_bytes()),
            ],
        );
        job.followup = Some(
            serde_json::from_value(json!({"incremental":true,"previous_head":"a".repeat(40),
            "ranges":[{"path":"guide.md","start_line":1,"end_line":1}]}))
            .unwrap(),
        );
        let (diff, _) =
            crate::git::diff_with_policy(dir.path(), &job.base_sha, &job.head_sha, "", None)
                .await
                .unwrap();
        let head = PinnedHead {
            dir: dir.path(),
            token: "",
            policy: None,
        };
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../../../../../examples/host.example.json"))
                .unwrap();
        host.review_strategy = ReviewStrategy::Agentic;
        host.retrieval.max_files = if mode == "fallback" { 4 } else { 3 };
        host.retrieval.content_bytes = 48_000;
        host.retrieval.queries = if mode == "duplicate" { 2 } else { 1 };
        let (db, provider, finish_search) = retrieval(&job, indexed, mode);
        let manifest = Manifest {
            snapshot: "snapshot".into(),
            revision: Some(job.target_revision()),
            files: None,
        };
        let context = semantic::prepare(
            &job,
            &diff.files,
            &host.retrieval,
            0,
            Schema::cohere(3),
            Some(manifest),
            db,
            provider,
        )
        .await
        .unwrap();
        assert!(
            context.documents.is_empty(),
            "the guide must remain in the primary review"
        );
        assert!(
            context.index.as_ref().is_some_and(|i| i.has_repository()),
            "docs need a searchable index"
        );
        let (model, finish_calls) = mock_reviewer(move |turn, user| match turn {
            0 => {
                assert!(user.contains("\"repository_index\":true") && user.contains(page));
                json!({"requests":[{"tool":"read_file","path":"guide.md","start":1}]})
            }
            1 if matches!(mode, "duplicate" | "exhausted") => {
                let query = if mode == "exhausted" {
                    "provider options"
                } else {
                    QUESTION
                };
                json!({"requests":[{"tool":"semantic_search","query":query}]})
            }
            1 => json!({"requests":[{"tool":"read_file","path":"excerpt.md","start":1}]}),
            2 => {
                assert!(user.contains("\"rounds_left\":0") && !user.contains(PASSAGE));
                if mode == "repeated" {
                    assert!(user.contains(EXCERPT));
                }
                json!({"submit_review":{"summary":QUESTION,"decision":"needs_evidence","findings":[],"scores":{
                    "code_quality":{"score":5,"rationale":"Clear wording"},"security":{"score":5,"rationale":"No exposure"}}}})
            }
            3 => {
                let input: Value = serde_json::from_str(user.lines().last().unwrap()).unwrap();
                assert_eq!(input["fresh_sources"][0]["path"], "manual.md");
                assert_eq!(input["fresh_sources"][0]["content"], actual);
                json!({"status":"resolved","summary":"The manual confirms both options.",
                    "evidence":[{"source":0,"quote":actual}]})
            }
            _ => panic!("unexpected turn"),
        });
        let result = super::super::super::run(
            &model,
            &host,
            &job,
            "Update guide",
            "",
            &diff,
            &[],
            &job.target_revision(),
            &SourceRevision::default(),
            Some(&context),
            Some(&head),
            &mut RequestLimits::new(None, &host),
        )
        .await;
        let calls = finish_calls();
        let search = finish_search();
        let report = result.unwrap();
        assert_eq!(
            search,
            match mode {
                "stale" | "exhausted" | "duplicate" | "fallback" => (1, 0),
                _ => (1, 1),
            },
            "{mode}"
        );
        let resolved = matches!(mode, "verified" | "fallback");
        assert_eq!(calls, if resolved { 4 } else { 3 }, "{mode}");
        assert_eq!(report.run.coverage_complete, resolved);
        if resolved {
            assert_eq!(report.decision, Decision::ReadyForReview);
            assert!(report.verification_gaps.is_empty());
        } else {
            assert_eq!(report.decision, Decision::NeedsEvidence);
            assert_eq!(report.summary, QUESTION);
        }
    }
}
