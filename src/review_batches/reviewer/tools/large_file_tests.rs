use super::*;
use crate::review_batches::source_fixture::fixture;

// Reproduce the two hunks and the hidden matcher without vendoring the repository.
const PATH: &str = "src/scripts/detect.js";
const MATCHER: &str =
    r#"      for (const m of matches(new RegExp(`<(?:${fieldNames})(?=[\\s/>])`), code)) {"#;

fn source(head: bool) -> String {
    let mut text =
        "// unrelated source padding for the placeholder rule regression fixture\n".repeat(7958);
    if head {
        text.push_str("// Vue components\nconst vue = 'q-input|InputText';\n");
    }
    text.push_str(if head {
        "const fieldNames = 'input|textarea|' + vue;\n"
    } else {
        "const fieldNames = 'input|textarea';\n"
    });
    text.push_str(&"// unchanged\n".repeat(79));
    text.push_str(MATCHER);
    text.push_str("\n  if (budget.exhausted) break;\n  const end = tagEnd(code, m.index);\n  const tag = code.slice(m.index, end);\n  if (!placeholder.test(tag)) continue;\n");
    text.push_str(if head {
        "  // Only native inputs lack label props.\n  const component = m[0] !== \"<input\" && m[0] !== \"<textarea\";\n"
    } else {
        "  // Previous check.\n  const component = /^<[IT]/.test(tag);\n"
    });
    text.push_str("}\n");
    assert!(text.len() > 512 * 1024);
    text
}

#[tokio::test]
async fn large_file_search_recovers_the_matcher_outside_the_diff() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let job = fixture(
        root,
        PATH,
        source(false).as_bytes(),
        source(true).as_bytes(),
    );
    let (diff, _) = crate::git::diff_with_policy(root, &job.base_sha, &job.head_sha, "", None)
        .await
        .unwrap();
    let patch = &diff.files[0].hunk_text;
    assert!(patch.contains("const fieldNames") && patch.contains("m[0] !=="));
    assert!(
        patch.contains("+8043,") && !patch.contains(MATCHER),
        "{patch}"
    );
    assert!(indexer::read_blob(root, &job.head_sha, PATH, "")
        .await
        .unwrap()
        .is_none());

    let exact = crate::git::read_range(root, &job.head_sha, PATH, 8041, 8041, "")
        .await
        .unwrap();
    assert_eq!(exact, Some(format!("{MATCHER}\n")));
    assert!(
        crate::git::read_range(root, &job.head_sha, PATH, 8048, 8049, "")
            .await
            .unwrap()
            .is_none()
    );

    let head = PinnedHead {
        dir: root,
        token: "",
        policy: None,
    };
    let mut repo = Repository {
        head: Some(&head),
        job: &job,
        diff: &diff,
        related: vec![],
        index: None,
        queries_left: 0,
        searches: HashMap::new(),
        lookup: Lookup::default(),
        opened: BTreeMap::new(),
        opened_large: Default::default(),
        head_paths: None,
        base_paths: None,
    };
    let mut ledger = Ledger::new();
    let read = |start| Tool::ReadFile {
        path: PATH.into(),
        start,
    };
    let result = repo.execute(&read(8041), &mut ledger, 5000).await.unwrap();
    assert_eq!(result["first"], 8041);
    assert_eq!(
        result["content"].as_str().unwrap().lines().next(),
        Some(MATCHER)
    );
    assert_eq!(ledger["S1"].location.end_line, 8048);
    assert!(!ledger["S1"].base);
    assert!(repo.opened.is_empty());
    assert!(repo.execute(&read(8049), &mut ledger, 5000).await.is_none());
    let base = Tool::ReadBase {
        path: PATH.into(),
        start: 8039,
    };
    let before = repo.execute(&base, &mut ledger, 5000).await.unwrap();
    assert!(before["content"].as_str().unwrap().starts_with(MATCHER));
    assert!(ledger["S2"].base);

    let refs = Tool::FindReferences {
        query: "fieldNames".into(),
    };
    let result = repo.execute(&refs, &mut Ledger::new(), 4800).await.unwrap();
    let hits = result["matches"].as_array().unwrap();
    assert!(hits.iter().any(|hit| {
        let first = hit["first"].as_u64().unwrap() as usize;
        first <= 8041 && hit["content"].as_str().unwrap().lines().nth(8041 - first) == Some(MATCHER)
    }));
    assert!(result.to_string().len() <= 4800);
}

#[tokio::test]
async fn large_file_checks_apply_even_outside_the_requested_lines() {
    for suffix in [b"\0".as_slice(), b"\xff", b"github_pat_synthetic"] {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = source(true).into_bytes();
        bytes.extend_from_slice(suffix);
        let job = fixture(dir.path(), PATH, b"plain", &bytes);
        assert!(
            crate::git::read_range(dir.path(), &job.head_sha, PATH, 8041, 8041, "")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn review_limit_is_separate_from_the_index_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = b"first\r\n".to_vec();
    bytes.resize(8 * 1024 * 1024 + 1, b'x');
    let job = fixture(dir.path(), PATH, &bytes[..bytes.len() - 1], &bytes);
    let at_limit = crate::git::read_range(dir.path(), &job.base_sha, PATH, 1, 1, "")
        .await
        .unwrap();
    assert_eq!(at_limit.as_deref(), Some("first\r\n"));
    assert!(
        crate::git::read_range(dir.path(), &job.head_sha, PATH, 1, 1, "")
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn literal_windows_preserve_offsets_across_long_lines_and_blank_lines() {
    let text = format!(
        "{}\r\n\n\r\nneedle\r\n{}\nlast needle",
        "x".repeat(6000),
        "y".repeat(6000)
    );
    assert_eq!(
        indexer::matching_windows(&text, "needle"),
        [(2, "\n\r\nneedle\r\n"), (6, "last needle")]
    );
}
