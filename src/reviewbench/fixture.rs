use flate2::{write::ZlibEncoder, Compression};
use sha1::{Digest, Sha1};
use std::{fs, io::Write, path::Path};

// A disposable object database with diverged base/head and a dirty worktree.
// No developer Git configuration, history, hooks or remote needed.
pub fn checkout(root: &Path, excluded: bool) -> (String, String) {
    let dir = root.join(".git");
    fs::create_dir_all(dir.join("refs")).unwrap();
    let object = |kind: &str, data: &[u8]| {
        let bytes = [format!("{kind} {}\0", data.len()).as_bytes(), data].concat();
        let id = hex::encode(Sha1::digest(&bytes));
        let folder = dir.join("objects").join(&id[..2]);
        fs::create_dir_all(&folder).unwrap();
        let file = fs::File::create(folder.join(&id[2..])).unwrap();
        let mut encoder = ZlibEncoder::new(file, Compression::fast());
        encoder.write_all(&bytes).unwrap();
        encoder.finish().unwrap();
        id
    };
    let revision = |code: &str, parent: &str| {
        let mut tree = Vec::new();
        let policy = if excluded {
            "limits.rs\n"
        } else {
            "ignored.rs\n"
        };
        for (path, text) in [
            (".inkspectignore", policy),
            ("helper.rs", "fn helper() { check_limits(); }\n"),
            ("limits.rs", code),
        ] {
            tree.extend(format!("100644 {path}\0").as_bytes());
            tree.extend(hex::decode(object("blob", text.as_bytes())).unwrap());
        }
        let tree = object("tree", &tree);
        let ident = "Test <test@example.invalid> 1 +0000";
        object(
            "commit",
            format!("tree {tree}\n{parent}author {ident}\ncommitter {ident}\n\nfixture\n")
                .as_bytes(),
        )
    };
    let parent = format!("parent {}\n", revision("limits(1, 2)\n", ""));
    fs::write(dir.join("shallow"), &parent[7..]).unwrap();
    let base = revision("unrelated_base_change()\n", &parent);
    let head = revision("limits(10, 10)\n", &parent);
    fs::write(dir.join("HEAD"), format!("{head}\n")).unwrap();
    fs::write(root.join("helper.rs"), "dirty_worktree()").unwrap();
    (base, head)
}
