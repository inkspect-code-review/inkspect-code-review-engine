//! Conservative, directional source links for spending an optional review call.
//! The evidence records both locations so the reviewer can check the relationship.
use crate::git::{parse_hunk_header, ChangedFile};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) struct Link {
    pub caller: usize,
    pub line: u32,
    pub target: usize,
    pub declaration: Option<u32>,
    pub symbol: String,
}

fn family(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()? {
        "swift" => Some("swift"),
        "rs" => Some("rust"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some("js"),
        "go" => Some("go"),
        "py" => Some("python"),
        _ => None,
    }
}

// Read only target-side code in a hunk; metadata and removed lines are not references.
fn target_lines(file: &ChangedFile) -> impl Iterator<Item = (u32, &str)> {
    let mut next = None;
    let mut delimiter: Option<&str> = None;
    let mut heredoc: Option<&str> = None;
    let ext = Path::new(&file.path).extension().and_then(|v| v.to_str());
    file.hunk_text.lines().filter_map(move |line| {
        if let Some(header) = line.strip_prefix("@@ ") {
            let start = parse_hunk_header(header).map(|h| h.target_start);
            if start != next {
                delimiter = None;
                heredoc = None;
            }
            next = start;
            return None;
        }
        let text = line.strip_prefix(['+', ' '])?;
        let number = next?;
        next = number.checked_add(1);
        if let Some(end) = heredoc {
            if text.trim() == end {
                heredoc = None;
            }
            return None;
        }
        if matches!(ext, Some("sh" | "bash" | "zsh")) {
            if let Some((_, tail)) = text.split_once("<<") {
                let end = tail
                    .trim_start_matches('-')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(['\'', '"']);
                if !end.is_empty() && end.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                    heredoc = Some(end);
                    return None;
                }
            }
        }
        // A multiline comment or literal can contain code-like examples.
        // Skip the boundary lines too when their executable portion is unclear.
        if let Some(end) = delimiter {
            if text.contains(end) {
                delimiter = None;
            }
            return None;
        }
        let markers: &[(&str, &str)] = match ext {
            Some("py") => &[("\"\"\"", "\"\"\""), ("'''", "'''")],
            Some("swift") => &[("/*", "*/"), ("\"\"\"", "\"\"\"")],
            Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "go") => &[("/*", "*/"), ("`", "`")],
            Some(
                "rs" | "h" | "c" | "cc" | "cpp" | "hpp" | "hh" | "m" | "mm" | "java" | "kt" | "cs"
                | "css" | "scss",
            ) => &[("/*", "*/")],
            _ => &[],
        };
        for &(begin, end) in markers {
            if let Some((_, tail)) = text.split_once(begin) {
                if !tail.contains(end) {
                    delimiter = Some(end);
                }
                return None;
            }
        }
        Some((number, text))
    })
}

// Only unqualified call syntax outside quotes and line comments qualifies.
// A declaration is resolved only when exactly one changed definition is visible.
fn symbols(line: &str) -> Vec<(&str, bool)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    let mut previous = "";
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'#' || (c == b'/' && matches!(bytes.get(i + 1), Some(b'/') | Some(b'*'))) {
            break;
        }
        if matches!(c, b'"' | b'\'' | b'`') {
            i += 1;
            while i < bytes.len() {
                let x = bytes[i];
                i += 1;
                if x == b'\\' {
                    i = (i + 1).min(bytes.len());
                } else if x == c {
                    break;
                }
            }
            previous = "";
            continue;
        }
        if !c.is_ascii_alphabetic() && c != b'_' {
            if !c.is_ascii_whitespace() {
                previous = "";
            }
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let name = &line[start..i];
        let declaration = matches!(previous, "fn" | "func" | "def" | "function");
        if line[i..].trim_start().starts_with('(')
            && !line[..start].trim_end().ends_with(['.', ':'])
        {
            out.push((name, declaration));
        }
        previous = name;
    }
    out
}

pub(super) fn collect(files: &[ChangedFile], eligible: &BTreeSet<usize>) -> Vec<Link> {
    let mut names = BTreeMap::<&str, Vec<usize>>::new();
    let mut definitions = BTreeMap::<(&str, &str), Option<(usize, u32)>>::new();
    for &i in eligible {
        let path = Path::new(&files[i].path);
        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            names.entry(name).or_default().push(i);
        }
        if let Some(language) = family(path) {
            for (line, text) in target_lines(&files[i]) {
                for (symbol, decl) in symbols(text) {
                    if decl {
                        definitions
                            .entry((language, symbol))
                            .and_modify(|v| *v = None)
                            .or_insert(Some((i, line)));
                    }
                }
            }
        }
    }
    let mut links = Vec::new();
    for &caller in eligible {
        let path = Path::new(&files[caller].path);
        for (line, text) in target_lines(&files[caller]) {
            if let Some(language) = family(path) {
                for (symbol, decl) in symbols(text) {
                    if decl {
                        continue;
                    }
                    if let Some(Some(&(target, at))) =
                        definitions.get(&(language, symbol)).map(Option::as_ref)
                    {
                        if caller != target {
                            links.push(Link {
                                caller,
                                line,
                                target,
                                declaration: Some(at),
                                symbol: symbol.into(),
                            });
                        }
                    }
                }
            }
            // Explicit includes/imports or shell command arguments. Arbitrary
            // prose and mentions in other source do not establish an edge.
            let code = text.trim_start();
            let shell = matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("sh" | "bash" | "zsh")
            );
            let import_syntax = code.starts_with("#include ")
                || code.starts_with("#import ")
                || code.starts_with("import ")
                || code.starts_with("from ");
            let code_file = family(path).is_some()
                || matches!(
                    path.extension().and_then(|s| s.to_str()),
                    Some(
                        "h" | "c"
                            | "cc"
                            | "cpp"
                            | "hpp"
                            | "hh"
                            | "m"
                            | "mm"
                            | "java"
                            | "kt"
                            | "cs"
                            | "css"
                            | "scss"
                    )
                );
            let include = import_syntax && code_file;
            if !include
                && (!shell
                    || code.starts_with('#')
                    || code.starts_with("echo ")
                    || code.starts_with("printf "))
            {
                continue;
            }
            let command = if include {
                code
            } else {
                code.split(" #").next().unwrap_or(code)
            };
            for token in command.split(|c: char| !c.is_alphanumeric() && !"_./-".contains(c)) {
                let part = token.strip_prefix("./").unwrap_or(token);
                if !part.contains('.') {
                    continue;
                }
                let Some(candidates) = names.get(part.rsplit('/').next().unwrap_or("")) else {
                    continue;
                };
                let mut matches = candidates
                    .iter()
                    .copied()
                    .filter(|&j| Path::new(&files[j].path).ends_with(part));
                if let Some(target) = matches.next() {
                    if target != caller && matches.next().is_none() {
                        links.push(Link {
                            caller,
                            line,
                            target,
                            declaration: None,
                            symbol: part.into(),
                        });
                    }
                }
            }
        }
    }
    links
}
