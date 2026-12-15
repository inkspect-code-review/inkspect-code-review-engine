//! Partition only oversized reviews. The graph guides placement, never eligibility.
use super::Planner;
use crate::git::ChangedFile;
use std::cmp::Reverse;

/// Join the strongest relationships first, keeping the resulting clusters
/// small enough to make progress on the next request. References to a unique
/// declaration or file take priority over shared distinctive identifiers.
pub(crate) fn split(files: &[ChangedFile]) -> Option<Vec<bool>> {
    if files.len() < 3 {
        return None;
    }
    let planner = Planner::new(files);
    let mut edges = planner.edges;
    for link in planner.links {
        let (a, b) = (link.caller.min(link.target), link.caller.max(link.target));
        edges[a].insert(b, usize::MAX);
    }
    let mut ranked = Vec::new();
    for (a, peers) in edges.into_iter().enumerate() {
        for (b, weight) in peers {
            if a < b {
                ranked.push((Reverse(weight), a, b));
            }
        }
    }
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_unstable();
    let mut sizes: Vec<_> = files
        .iter()
        .map(|f| f.hunk_text.len() + f.path.len() + 1)
        .collect();
    let limit = sizes.iter().sum::<usize>() * 2 / 3;
    let mut parent: Vec<_> = (0..files.len()).collect();
    let mut members: Vec<_> = parent.iter().map(|&i| vec![i]).collect();
    for (_, a, b) in ranked {
        let (mut x, mut y) = (parent[a], parent[b]);
        if x == y || sizes[x] + sizes[y] > limit {
            continue;
        }
        // Move only the smaller set. Every member moves logarithmically often.
        if members[x].len() < members[y].len() {
            std::mem::swap(&mut x, &mut y);
        }
        sizes[x] += sizes[y];
        for i in std::mem::take(&mut members[y]) {
            parent[i] = x;
            members[x].push(i);
        }
    }
    let mut roots: Vec<_> = (0..files.len()).filter(|&i| parent[i] == i).collect();
    roots.sort_by_key(|&i| Reverse(sizes[i]));
    let mut bytes = [0, 0];
    let mut left = vec![false; files.len()];
    for root in roots {
        let side = usize::from(bytes[0] > bytes[1]);
        bytes[side] += sizes[root];
        for &i in &members[root] {
            left[i] = side == 0;
        }
    }
    // Preserve the first part's discovery seed as well as input order on each side.
    if !left[0] {
        for flag in &mut left {
            *flag = !*flag;
        }
    }
    Some(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, code: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            base_path: path.into(),
            kind: "modified".into(),
            unknown: false,
            edits: vec![crate::git::parse_hunk_header("-1 +1 @@").unwrap()],
            hunk_text: format!("@@ -1 +1 @@\n-previous\n+{code}\n"),
            excerpt: String::new(),
        }
    }

    #[test]
    fn pairs_callers_and_imports_across_intervening_files() {
        for (caller, definition, extension) in [
            ("resume()", "fn resume() {}", "rs"),
            ("resume()", "func resume() {}", "swift"),
            ("resume()", "function resume() {}", "ts"),
            ("resume()", "def resume(): pass", "py"),
            ("resume()", "func resume() {}", "go"),
            ("#include \"worker.h\"", "void launch(void)", "h"),
        ] {
            let files = [
                file(&format!("tests/run.{extension}"), caller),
                file("src/noise.py", "print(generateReport())"),
                file("src/theme.js", "loadTheme(settings)"),
                file(&format!("src/worker.{extension}"), definition),
            ];
            let sides = split(&files).unwrap();
            assert_eq!(sides, split(&files).unwrap());
            assert!(sides[0] && sides[3], "{extension}");
            assert!(sides.contains(&false));
        }
    }

    #[test]
    fn groups_shared_state_across_languages_without_dropping_isolated_files() {
        let mut files = [
            file("writer.py", "save(pendingReceipt)"),
            file("other.rs", "log(sessionCreated)"),
            file("worker.ts", "emit(sessionCreated)"),
            file("reader.swift", "check(pendingReceipt)"),
            file("asset.bin", ""),
        ];
        files[4].unknown = true;
        let sides = split(&files).unwrap();
        assert_eq!(sides.len(), files.len());
        assert_eq!(sides[0], sides[3]);
        assert_eq!(sides[1], sides[2]);
        assert_ne!(sides[0], sides[1]);
        assert!(split(&files[..2]).is_none());
        assert!(split(&[
            file("a", "uniqueA"),
            file("b", "uniqueB"),
            file("c", "uniqueC")
        ])
        .is_none());
    }
}
