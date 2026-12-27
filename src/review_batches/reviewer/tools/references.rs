//! Compact, line-addressed results from the pinned head. A lexical match
//! helps locate evidence. It cannot establish which implementation runs.
use super::{matches, snippet, Ledger, SourceOrder};
use crate::review_focus::identifiers;
use serde_json::Value;

const MAX_RESULTS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Definition,
    Use,
    Member,
    Mention,
}

fn kind(line: &str, name: &str) -> Kind {
    let line = line.trim_start();
    if [
        "//", "#", "/*", "* ", "import ", "from ", "use ", "pub use ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
    {
        return Kind::Mention;
    }
    // Ranking hints only. Unknown declaration forms remain ordinary matches.
    const DECLARATIONS: &[&str] = &[
        "fn",
        "def",
        "function",
        "func",
        "fun",
        "class",
        "get",
        "set",
        "struct",
        "type",
        "interface",
        "const",
        "let",
        "var",
    ];
    if let Some((before, after)) = line.split_once(name) {
        if before
            .split_whitespace()
            .next_back()
            .is_some_and(|w| DECLARATIONS.contains(&w))
            || (before.is_empty() && after.starts_with('(') && after.contains('{'))
        {
            return Kind::Definition;
        }
    }
    Kind::Use
}

struct Hit<'a> {
    kind: Kind,
    path: &'a str,
    line: u32,
    start: u32,
    text: String,
}

fn covered(ledger: &Ledger, path: &str, line: u32) -> bool {
    ledger.iter().any(|(id, source)| {
        let l = &source.location;
        id.starts_with('S')
            && !source.base
            && l.path == path
            && (l.start_line..=l.end_line).contains(&line)
    })
}

// One local step from the matched definition, never recursive. For example,
// a function can return a property whose getter is outside its window.
fn members<'a>(lines: &[&'a str], query: &str) -> Vec<&'a str> {
    let mut names = Vec::new();
    for line in lines.iter().take(6).filter(|l| l.len() <= 512) {
        for name in identifiers(line).filter(|&n| n != query) {
            if !names.contains(&name)
                && (line.contains(&format!(".{name}")) || line.contains(&format!("{name}(")))
            {
                names.push(name);
                if names.len() == 8 {
                    return names;
                }
            }
        }
    }
    names
}

fn collect<'a>(
    hits: &mut Vec<Hit<'a>>,
    path: &'a str,
    first: u32,
    text: &str,
    query: &str,
    symbol: bool,
    ledger: &Ledger,
) {
    if first == 0 || !text.contains(query) {
        return;
    }
    let lines: Vec<_> = text.lines().collect();
    let mut linked = None;
    let mut positions = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !matches(line, query, symbol) {
            continue;
        }
        let rank = kind(line, query);
        if rank == Kind::Definition && symbol && linked.is_none() {
            linked = Some(members(&lines[i..], query));
        }
        positions.push((rank, i));
    }
    if let Some(names) = linked.filter(|names| !names.is_empty()) {
        for (i, line) in lines.iter().enumerate() {
            if names.iter().any(|&name| {
                line.contains(name)
                    && matches(line, name, true)
                    && kind(line, name) == Kind::Definition
            }) {
                positions.push((Kind::Member, i));
            }
        }
    }
    positions.sort_unstable();
    let mut taken = Vec::new();
    for (rank, i) in positions {
        let Some(line) = first.checked_add(i as u32) else {
            continue;
        };
        if covered(ledger, path, line) || taken.iter().any(|&j: &usize| j.abs_diff(i) < 10) {
            continue;
        }
        // Keep the matching line even next to a very long generated line.
        let mut start = i.saturating_sub(4);
        let mut end = (i + 10).min(lines.len());
        if lines[start..end].iter().map(|s| s.len() + 1).sum::<usize>() > 4800 {
            if lines[i].len() >= 4800 {
                continue;
            }
            start = i;
            end = i + 1;
        }
        hits.push(Hit {
            kind: rank,
            path,
            line,
            start: first + start as u32,
            text: lines[start..end].join("\n"),
        });
        taken.push(i);
        if taken.len() == MAX_RESULTS * 2 {
            break;
        }
    }
}

pub(super) fn select<'a>(
    sources: impl Iterator<Item = (&'a str, u32, &'a str)>,
    query: &str,
    symbol: bool,
    ledger: &mut Ledger,
    mut left: usize,
    order: &SourceOrder<'_>,
) -> Vec<Value> {
    let mut hits = Vec::new();
    for (path, first, text) in sources {
        collect(&mut hits, path, first, text, query, symbol, ledger);
    }
    // Prefer a full window over a clipped index excerpt at the same line.
    hits.sort_by_cached_key(|h| {
        (
            h.kind,
            order.rank(h.path),
            h.path,
            h.line,
            std::cmp::Reverse(h.text.len()),
        )
    });
    let mut results = Vec::new();
    for hit in hits {
        if results.len() == MAX_RESULTS
            || left < 96
            || (hit.kind == Kind::Mention && !results.is_empty())
        {
            break;
        }
        if covered(ledger, hit.path, hit.line) {
            continue;
        }
        let Some(entry) = snippet(hit.path, false, hit.start, &hit.text, hit.start, ledger) else {
            continue;
        };
        let size = entry.to_string().len() + 1;
        if size > left {
            if let Some(id) = entry["source"].as_str() {
                ledger.remove(id);
            }
            continue;
        }
        left -= size;
        results.push(entry);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_later_consumers_and_the_property_behind_a_helper() {
        let mut code = vec![""; 230];
        code[3] = "import { currentTotal } from './data';";
        code[35] = "preview(currentTotal(shared));";
        code[178] = "if (quota.allows(currentTotal(shared))) {";
        code[179] = "    process();";
        let consumer = code.join("\n");
        let mut code = vec![""; 175];
        code[15] = "get totalStored() { return this.snapshot.count; }";
        code[150] = "export function currentTotal(view) {";
        code[151] = "    return view.totalStored;";
        code[152] = "}";
        let producer = code.join("\n");
        let mut ledger = Ledger::new();
        // The declaration has already been read, but its dependency hasn't.
        snippet("model.ts", false, 1, &producer, 130, &mut ledger).unwrap();
        let results = select(
            [
                ("model.ts", 1, producer.as_str()),
                ("app.ts", 1, consumer.as_str()),
            ]
            .into_iter(),
            "currentTotal",
            true,
            &mut ledger,
            4800,
            &SourceOrder::default(),
        );
        assert_eq!(results.len(), 3);
        let body = json!(results).to_string();
        for wanted in ["quota.allows", "preview(", "this.snapshot.count"] {
            assert!(body.contains(wanted));
        }
        assert!(!body.contains("import ") && !body.contains("export function"));
        for result in results {
            let loc = &ledger[result["source"].as_str().unwrap()].location;
            let source = if loc.path == "app.ts" {
                &consumer
            } else {
                &producer
            };
            assert!(source
                .lines()
                .skip((loc.start_line - 1) as usize)
                .take((loc.end_line - loc.start_line + 1) as usize)
                .eq(result["content"].as_str().unwrap().lines()));
        }
    }

    #[test]
    fn exact_search_spends_only_available_bytes_and_issues_only_visible_ids() {
        let long = format!("fn resolve() {{ {} }}", "x".repeat(1000));
        let sources = [
            ("a.rs", 1, long.as_str()),
            ("b.rs", 47, "resolve_all();\nresolve();"),
            ("b.rs", 48, "resolve();"),
            ("c.rs", 1, "unresolved();"),
        ];
        let mut ledger = Ledger::new();
        snippet("b.rs", true, 48, "resolve();", 48, &mut ledger).unwrap();
        let hits = select(
            sources.into_iter(),
            "resolve",
            true,
            &mut ledger,
            240,
            &SourceOrder::default(),
        );
        assert!(json!(hits).to_string().len() <= 240);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["source"], "S2");
        assert_eq!(hits[0]["path"], "b.rs");
        assert_eq!(hits[0]["last"], 48);
        assert_eq!(ledger.len(), 2);
        assert!(select(
            sources.into_iter(),
            "resolve",
            true,
            &mut ledger,
            240,
            &SourceOrder::default()
        )
        .is_empty());
        assert_eq!(ledger.len(), 2);
    }

    #[test]
    fn preserves_literal_search_and_bounds_repeated_hits() {
        let code = "if valid: dispatch(item)\n".repeat(200);
        let mut ledger = Ledger::new();
        let hits = select(
            [("call.py", 11, code.as_str())].into_iter(),
            "dispatch(item)",
            false,
            &mut ledger,
            4800,
            &SourceOrder::default(),
        );
        assert_eq!(hits.len(), MAX_RESULTS);
        assert!(json!(hits).to_string().len() <= 4800);
        assert!(hits
            .iter()
            .all(|e| e["content"].as_str().unwrap().contains("dispatch(item)")));
    }
}
