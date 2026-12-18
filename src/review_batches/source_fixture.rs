use crate::config::ReviewJob;

// Only disposable trees are needed. No commits, branches, remote or model.
pub(super) fn fixture(root: &std::path::Path, path: &str, base: &[u8], head: &[u8]) -> ReviewJob {
    trees(root, &[(path, base, head)])
}

pub(super) fn trees(root: &std::path::Path, files: &[(&str, &[u8], &[u8])]) -> ReviewJob {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run(&["init", "--quiet"]);
    let tree = |current: bool| {
        for &(path, base, head) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, if current { head } else { base }).unwrap();
            run(&["add", "--", path]);
        }
        run(&["write-tree"])
    };
    let mut job: ReviewJob =
        serde_json::from_str(include_str!("../../examples/job.example.json")).unwrap();
    job.base_sha = tree(false);
    job.head_sha = tree(true);
    for &(path, _, _) in files {
        std::fs::write(root.join(path), "uncommitted text").unwrap();
    }
    job
}
