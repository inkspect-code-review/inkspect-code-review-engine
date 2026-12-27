use super::*;
use std::io::Write;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_cannot_consume_the_entire_literal_lookup_budget() {
    let dir = tempfile::tempdir().unwrap();
    let metadata: Vec<_> = (0..26).map(|i| format!("a/snapshot-{i}.json")).collect();
    let mut files: Vec<(&str, &[u8], &[u8])> = metadata
        .iter()
        .map(|s| (s.as_str(), b"wire_size".as_slice(), b"wire_size".as_slice()))
        .collect();
    const PRODUCER: &str = "pkg/stream/codec.py";
    const BODY: &[u8] = b"def wire_size(data): return len(data.encode())";
    files.push((PRODUCER, BODY, BODY));
    files.push(("pkg/stream/send.py", b"before", b"after"));
    let job = crate::review_batches::source_fixture::trees(dir.path(), &files);
    let (diff, _) =
        crate::git::diff_with_policy(dir.path(), &job.base_sha, &job.head_sha, "", None)
            .await
            .unwrap();
    let head = PinnedHead {
        dir: dir.path(),
        token: "",
        policy: None,
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let index =
        Index::literal_fixture(dir.path(), &job, Some(listener.local_addr().unwrap())).await;
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (_, body) = crate::review_batches::tests::read_request(&stream);
        assert_eq!(body["filter"]["must"][0]["has_id"], json!([PRODUCER]));
        let reply = json!({"status":"ok","result":{"points":[{"id":PRODUCER}]}}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
    });
    for partial in [false, true] {
        let lookup = if partial {
            let mut local = metadata.clone();
            local.push("pkg/stream/send.py".into());
            Lookup::partial_inventory(local)
        } else {
            Lookup::default()
        };
        let mut repo = Repository {
            head: Some(&head),
            job: &job,
            diff: &diff,
            related: vec![],
            index: Some(&index),
            queries_left: 0,
            searches: HashMap::new(),
            lookup,
            opened: BTreeMap::new(),
            opened_large: BTreeSet::new(),
            head_paths: None,
            base_paths: None,
        };
        let request = Tool::FindReferences {
            query: "wire_size".into(),
        };
        let result = repo
            .execute(&request, &mut Ledger::new(), 4800)
            .await
            .unwrap();
        assert_eq!(
            result["matches"][0]["path"], PRODUCER,
            "{partial}: {result}"
        );
        assert!(result["matches"][0]["content"]
            .as_str()
            .unwrap()
            .contains("data.encode()"));
    }
    server.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rustjx_88_finds_both_bootstrap_producers_after_reading_the_consumer() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for term in ["props_json:", "props_json"] {
            let (mut stream, _) = listener.accept().unwrap();
            let (request, body) = crate::review_batches::tests::read_request(&stream);
            assert!(request.contains("/points/scroll "));
            assert_eq!(body["with_payload"], false);
            assert_eq!(body["with_vector"], false);
            let filters = body["filter"]["must"].as_array().unwrap();
            assert!(filters.contains(&json!({"key":"content","match":{"text":term}})));
            let mut ids = filters[0]["has_id"].as_array().unwrap().clone();
            ids.sort_by_key(Value::to_string);
            assert_eq!(
                ids,
                ["src/lib.rs", "src/unrelated.rs", "src/v8_renderer.rs"]
            );
            // Return a false positive along with legitimate hits. Only real
            // matches read from the pinned tree can become evidence.
            let points: Vec<_> = ids.iter().map(|id| json!({"id":id})).collect();
            let reply = json!({"status":"ok","result":{"points":points}}).to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).unwrap();
        }
    });
    check_bootstrap_sources(Some(address)).await;
    server.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable Qdrant server"]
async fn rustjx_88_literal_search_with_qdrant() {
    check_bootstrap_sources(None).await;
}

// RustJX/rustjx#88. Model the inventory after incremental indexing: the
// consumer is open, but both unchanged renderers were reused from the index.
// The disposable tree supplies lazy reads without a remote or a model call.
async fn check_bootstrap_sources(stub: Option<std::net::SocketAddr>) {
    let dir = tempfile::tempdir().unwrap();
    let setter = "pub fn lang(mut self, tag: &str) -> Self { self.locale = tag.into(); self }\n";
    let app = format!(
        "{}{setter}{}let page = worker.render(&input);\nrender_script(page.props_json);\n",
        "\n".repeat(648),
        "\n".repeat(170)
    );
    let boa = format!(
        "pub props_json: String,\n{}{}\n{}\n",
        "\n".repeat(104),
        r#"props_json: serde_json::to_string(&data)?.replace('<', "\\u003c"),"#,
        "assert!(!page.props_json.contains('<'));"
    );
    let v8 = format!(
        "{}{}\n",
        "\n".repeat(261),
        r#"props_json: json.replace('<', "\\u003c"),"#
    );
    let mut job = crate::review_batches::source_fixture::trees(
        dir.path(),
        &[
            (
                "src/app.rs",
                app.replace(setter, "").as_bytes(),
                app.as_bytes(),
            ),
            (
                "tests/assets.rs",
                b"",
                br#"let page = page.lang("ru\"><script>");"#,
            ),
            ("src/lib.rs", boa.as_bytes(), boa.as_bytes()),
            ("src/v8_renderer.rs", v8.as_bytes(), v8.as_bytes()),
            ("src/unrelated.rs", b"unrelated", b"unrelated"),
            (
                "src/ignored.rs",
                b"props_json: ignored",
                b"props_json: ignored",
            ),
        ],
    );
    job.repository_id = rand::random::<u64>().to_string();
    let (diff, _) =
        crate::git::diff_with_policy(dir.path(), &job.base_sha, &job.head_sha, "", None)
            .await
            .unwrap();
    assert_eq!(diff.files.len(), 2);
    assert!(diff
        .files
        .iter()
        .all(|f| !f.hunk_text.contains("props_json")));
    let index = Index::literal_fixture(dir.path(), &job, stub).await;
    let mut stale = job.clone();
    stale.head_sha = job.base_sha.clone();
    assert!(index
        .literal_paths(&stale, "props_json", 6, &SourceOrder::default(), |_| true)
        .await
        .unwrap()
        .is_empty());
    let policy = crate::ignore::IgnorePolicy::parse(b"src/ignored.rs\n").unwrap();
    let head = PinnedHead {
        dir: dir.path(),
        token: "",
        policy: Some(&policy),
    };
    let mut repo = Repository {
        head: Some(&head),
        job: &job,
        diff: &diff,
        related: vec![],
        index: None,
        queries_left: 0,
        searches: HashMap::new(),
        lookup: Lookup::partial_inventory(vec!["src/app.rs".into(), "tests/assets.rs".into()]),
        opened: BTreeMap::new(),
        opened_large: BTreeSet::new(),
        head_paths: None,
        base_paths: None,
    };
    let mut ledger = Ledger::new();
    let read = Tool::ReadFile {
        path: "src/app.rs".into(),
        start: 800,
    };
    let consumer = repo.execute(&read, &mut ledger, 4800).await.unwrap();
    assert!(consumer["content"]
        .as_str()
        .unwrap()
        .contains("page.props_json"));
    let query = Tool::SearchCode {
        query: "props_json:".into(),
    };
    let local = repo.execute(&query, &mut ledger, 4800).await.unwrap();
    assert_eq!(local["lookup_unavailable"], true);
    assert_eq!(local["matches"], json!([]));
    repo.index = Some(&index);
    for tool in [
        query,
        Tool::FindReferences {
            query: "props_json".into(),
        },
    ] {
        let mut sources = ledger.clone();
        let response = repo.execute(&tool, &mut sources, 4800).await.unwrap();
        assert_eq!(response["exhaustive"], false);
        assert!(response.to_string().len() <= 4800);
        let matches = response["matches"].as_array().unwrap();
        for (path, line) in [("src/lib.rs", 106), ("src/v8_renderer.rs", 262)] {
            assert!(
                matches.iter().any(|m| {
                    let loc = &sources[m["source"].as_str().unwrap()].location;
                    loc.path == path
                        && (loc.start_line..=loc.end_line).contains(&line)
                        && m["content"]
                            .as_str()
                            .unwrap()
                            .contains(r#".replace('<', "\\u003c")"#)
                }),
                "missing {path}:{line} in {response}"
            );
        }
        assert!(!response.to_string().contains("ignored"));
        assert!(!response.to_string().contains("unrelated"));
    }
    for tool in [
        Tool::ReadTests {
            query: "props_json".into(),
        },
        Tool::RelatedCode {
            query: "props_json".into(),
        },
    ] {
        assert_eq!(
            repo.execute(&tool, &mut ledger, 4800).await.unwrap()["matches"],
            json!([])
        );
    }
}
