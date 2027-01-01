use serde_json::json;
use std::{fs, process::Command};

#[test]
fn manifest_review_reads_only_filtered_trees() {
    let dir = tempfile::tempdir().unwrap();
    let request = dir.path().join("input");
    let out = dir.path().join("output");
    let job = json!({"run_id":"fixture","tenant_id":"org","repository_id":"123","pull_number":4,
        "owner":"example","repo":"lib","base_sha":"a".repeat(40),"head_sha":"b".repeat(40)});
    let data = json!({"job":job,"provider":"forgejo","instance":"test-server",
        "base":{"src/a.ts":"old\n","src/b.ts":"caller()\n"},"head":{"src/a.ts":"new\n","src/b.ts":"caller()\n"}});
    fs::write(&request, data.to_string()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_inkspect-engine"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .args(["prepared", "--mode", "inspect", "--request"])
        .arg(request)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&fs::read(out).unwrap()).unwrap();
    assert_eq!(report["target"]["provider"], "forgejo");
    assert_eq!(report["target"]["provider_instance"], "test-server");
    assert_eq!(report["target"]["revision_id"], "b".repeat(40));
    assert_eq!(report["changes"], json!(["src/a.ts"]));
    assert_eq!(report["files"], 2);
}
