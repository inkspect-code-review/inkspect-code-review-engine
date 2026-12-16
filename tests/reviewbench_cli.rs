use serde_json::{json, Value};
use std::{fs, process::Command};

#[path = "../src/reviewbench/fixture.rs"]
mod data;

// An excluded-only change exercises the complete launcher and output contract
// without inference. Opt into the same test against a built image with Docker.
#[test]
fn mounted_pr_contract() {
    let image = std::env::var_os("INKSPECT_TEST_REVIEWBENCH_IMAGE");
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let repo = temp.path().join("repo");
    let pr_dir = temp.path().join("pr");
    let out = temp.path().join("out");
    fs::create_dir(&pr_dir).unwrap();
    fs::create_dir(&out).unwrap();
    let (base, head) = data::checkout(&repo, true);
    let pr = json!({"repo":"https://github.com/org/demo","nwo":"org/demo","pr_number":7,
        "base":base,"head":head,"title":"Change generated limits","body":null});
    fs::write(pr_dir.join("pr.json"), pr.to_string()).unwrap();
    let key = format!("fixture-{:032x}", rand::random::<u128>());
    let output = out.join("findings.json");
    for number in ["8", "7"] {
        let vars = [
            ("RB_AGENT", "try-agent"),
            ("RB_MODEL_BASE_URL", "https://api.openai.com/v1"),
            ("RB_CONFIG_MODEL", "test-alias"),
            ("OPENAI_API_KEY", &key),
            ("RB_BASE", &base),
            ("RB_HEAD", &head),
            ("RB_NWO", "org/demo"),
            ("RB_PR_NUMBER", number),
        ];
        let mut cmd = if let Some(tag) = &image {
            let mut docker = Command::new("docker");
            docker.args([
                "run",
                "--rm",
                "--network=none",
                "--platform=linux/amd64",
                "--pull=never",
            ]);
            for (name, _) in vars {
                docker.args(["-e", name]);
            }
            docker
                .args([
                    "-v",
                    &format!("{}:/work/repo:ro", repo.display()),
                    "-v",
                    &format!("{}:/work/pr:ro", pr_dir.display()),
                    "-v",
                    &format!("{}:/work/out", out.display()),
                    "-e",
                    "RB_PR_JSON=/work/pr/pr.json",
                    "-e",
                    "RB_OUT=/work/out/findings.json",
                ])
                .arg(tag);
            docker
        } else {
            let mut native = Command::new(env!("CARGO_BIN_EXE_inkspect-engine"));
            native
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .arg("reviewbench")
                .env("RB_REPO", &repo)
                .env("RB_PR_JSON", pr_dir.join("pr.json"))
                .env("RB_OUT", &output);
            native
        };
        let run = cmd.envs(vars).output().unwrap();
        let log = String::from_utf8_lossy(&run.stderr);
        assert!(!log.contains(&key) && !String::from_utf8_lossy(&run.stdout).contains(&key));
        if number == "8" {
            assert!(
                !run.status.success() && log.contains("identity mismatch"),
                "{log}"
            );
            assert!(!output.exists());
        } else {
            assert!(run.status.success(), "{log}");
            assert!(log.contains("strategy=agentic provider=openai model=test-alias"));
            let value: Value = serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
            assert_eq!(
                value,
                json!({"pr":{"repo":pr["repo"],"pr_number":7,"base":base,"head":head},
                "agent":"try-agent","findings":[]})
            );
        }
    }
}
