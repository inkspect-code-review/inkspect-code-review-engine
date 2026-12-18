//! An unfamiliar suffix is a reason to inspect a bounded sample locally.
//! A candidate path alone never authorizes emitting file contents.
use super::{eligible, safe_name};

pub(crate) fn candidate(path: &str) -> bool {
    if eligible(path) {
        return true;
    }
    if !safe_name(path)
        || path.len() > 1024
        || super::contains_secret(path)
        || path.contains([':', '\\'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|p| p.is_empty() || p.starts_with('.'))
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap();
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    const PRIVATE: &[&str] = &[
        "env",
        "keys",
        "key",
        "password",
        "passwords",
        "passwd",
        "token",
        "tokens",
        "auth",
        "pem",
        "der",
        "crt",
        "pfx",
        "p12",
        "jks",
        "keystore",
        "kubeconfig",
        "netrc",
        "npmrc",
        "tfvars",
        "min",
        "local",
        "log",
        "bak",
        "dump",
    ];
    const ASSETS: &[&str] = &[
        "lock", "map", "patch", "diff", "out", "db", "sqlite", "sqlite3", "zip", "tar", "gz",
        "bz2", "xz", "7z", "rar", "pdf", "bin", "exe", "dll", "dylib", "so", "o", "a", "jar",
        "class", "pyc", "wasm", "woff", "woff2", "ttf", "otf", "svg", "png", "gif", "jpg", "jpeg",
        "ico", "webp", "avif", "mp3", "wav", "mp4", "webm", "mov",
    ];
    (1..=24).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && !lower.split(['/', '.']).any(|s| PRIVATE.contains(&s))
        && !ASSETS.contains(&ext)
}

// Call only after the whole blob has passed the normal text and secret checks.
pub(crate) fn accepts(path: &str, text: &str) -> bool {
    eligible(path) || (candidate(path) && looks_like_code(text))
}

fn looks_like_code(text: &str) -> bool {
    let mut binding = false;
    let mut statement = false;
    let mut fenced = false;
    for raw in text[..text.floor_char_boundary(32 * 1024)]
        .lines()
        .take(512)
    {
        let line = raw.trim_start_matches('\u{feff}').trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced
            || ["//", "/*", "*", "# ", "-- "]
                .iter()
                .any(|p| line.starts_with(p))
        {
            continue;
        }
        if line.starts_with("#!/") || line.starts_with("(defun ") || line.starts_with("(define (") {
            return true;
        }
        let mut words = line.split_whitespace();
        let kind = words.find(|w| {
            !matches!(
                *w,
                "pub"
                    | "public"
                    | "private"
                    | "export"
                    | "async"
                    | "static"
                    | "unsafe"
                    | "inline"
                    | "open"
            )
        });
        let rest = words.next().unwrap_or("");
        let named = rest.starts_with(|c: char| c == '_' || c.is_alphabetic());
        if named
            && matches!(
                kind,
                Some("fn" | "def" | "func" | "fun" | "function" | "proc" | "sub" | "method")
            )
            && rest.contains('(')
            && (line.contains(')') || line.ends_with('('))
        {
            return true;
        }
        if named
            && matches!(
                kind,
                Some("class" | "struct" | "enum" | "interface" | "trait" | "impl")
            )
            && (line.contains('{') || line.ends_with(':'))
        {
            return true;
        }
        if line.ends_with('{') && line.contains('(') && line.contains(')') && !line.contains('"') {
            return true;
        }
        binding |= named
            && matches!(kind, Some("let" | "var" | "const" | "val" | "local"))
            && line.contains('=');
        statement |= matches!(
            kind,
            Some("return" | "yield" | "throw" | "raise" | "ensure" | "requires" | "ensures")
        ) || (line.ends_with(");") && line.contains('('));
        if binding && (statement || line.contains("=>")) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn infers_unfamiliar_source_without_admitting_arbitrary_text() {
        for code in [
            "pub fn f(x: u8) -> u8 { x }",
            "(define (double x) (+ x x))",
            "def score(x):\n    return x",
            "func sum(a, b int) int {",
            "const f = (a) => a",
            "let x = 1;\nreturn x;",
            "#!/usr/bin/env python3",
        ] {
            assert!(accepts("src/logic.novel42", code), "{code}");
        }
        for text in [
            "Meeting agenda",
            "function reference (version 2)",
            "a,b,c\n1,2,3",
            "// fn f() {}",
            "See fn f() for details",
            "```rs\nfn demo() {}\n```",
        ] {
            assert!(!accepts("src/notes.novel42", text));
        }
        for path in [
            "a.pem",
            "a.env.foo",
            "a.key",
            ".hidden/x.foo",
            ".env",
            "src/../b.foo",
            "vendor/a.foo",
            "credentials.foo",
            "x.png",
            "x.min.foo",
            "id_ed25519.pub",
        ] {
            assert!(!accepts(path, "fn demo() {}"), "{path}");
        }
        assert!(eligible("src/main.rt") && eligible("specs/types.antt"));
    }
}
