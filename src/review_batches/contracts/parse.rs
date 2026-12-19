//! Follow a named FromStr implementation into a locked direct dependency.
//! These are search results. The verifier must still establish the call path.
use super::*;

fn unique<'a>(lock: &'a Lock, name: &str) -> Option<&'a Package> {
    let mut found = lock
        .package
        .iter()
        .map(|p| p.get_ref())
        .filter(|p| p.name.replace('-', "_") == name);
    let p = found.next()?;
    found.next().is_none().then_some(p)
}

fn import(text: &str, symbol: &str) -> Option<(String, Retrieved)> {
    let mut imports = text.lines().enumerate().filter_map(|(i, line)| {
        let (name, names) = line
            .trim()
            .strip_prefix("use ")?
            .strip_suffix(';')?
            .split_once("::")?;
        let names = names.trim_start_matches('{').trim_end_matches('}');
        if !name.chars().all(ident) || !names.split(',').any(|n| n.trim() == symbol) {
            return None;
        }
        Some((
            name.to_owned(),
            Retrieved {
                path: String::new(),
                start_line: i as u32 + 1,
                end_line: i as u32 + 1,
                content: line.into(),
            },
        ))
    });
    let first = imports.next()?;
    imports.next().is_none().then_some(first)
}

// One bounded step at a time. Never load arbitrary transitive packages or
// treat a same-named method alone as proof that it is the dispatched one.
fn follow(sources: &[(String, String)], result: &mut Vec<Retrieved>, receiver: &str) {
    let calls = result
        .iter()
        .map(|s| s.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut ranked = sources.iter().collect::<Vec<_>>();
    ranked.sort_by_key(|(path, _)| path != &result[1].path);
    for (path, body) in ranked {
        let lines: Vec<_> = body.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if result.len() >= 7 {
                return;
            }
            let Some((_, tail)) = line.split_once("fn ") else {
                continue;
            };
            let name = tail.split(|c| !ident(c)).next().unwrap_or_default();
            if name.len() < 3
                || name.len() > 96
                || matches!(
                    name,
                    "new" | "into" | "into_mut" | "from" | "as_ref" | "from_str"
                )
                || !calls.contains(&format!("{receiver}{name}("))
                || result.iter().any(|s| {
                    s.content.lines().next().is_some_and(|line| {
                        line.split_once("fn ")
                            .is_some_and(|(_, rest)| rest.split(|c| !ident(c)).next() == Some(name))
                    })
                })
            {
                continue;
            }
            if let Some(item) = block(&lines, i, path) {
                result.push(item);
            }
        }
    }
}

pub(in crate::review_batches) fn terms(question: &str) -> impl Iterator<Item = &str> {
    question.split(|c| !ident(c)).filter(|w| {
        (3..=64).contains(&w.len())
            && (w.chars().all(|c| c.is_ascii_uppercase()) || w.contains('_'))
    })
}

fn behavior(sources: &[(String, String)], terms: &[&str]) -> Vec<Retrieved> {
    let mut snippets = Vec::new();
    for (path, body) in sources {
        let lines: Vec<_> = body.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let code = line
                .split("//")
                .next()
                .unwrap_or_default()
                .split('"')
                .next()
                .unwrap_or_default();
            if !code.split(|c| !ident(c)).any(|w| terms.contains(&w))
                || snippets
                    .iter()
                    .any(|s: &Retrieved| s.path == *path && s.end_line > i as u32)
            {
                continue;
            }
            let start = i.saturating_sub(6);
            let end = (i + 14).min(lines.len());
            let content = lines[start..end].join("\n");
            if content.len() > 1800 || indexer::contains_secret(&content) {
                continue;
            }
            snippets.push(Retrieved {
                path: path.clone(),
                start_line: start as u32 + 1,
                end_line: end as u32,
                content,
            });
            if snippets.len() == 3 {
                return snippets;
            }
        }
    }
    snippets
}

pub(in crate::review_batches) fn resolve(
    dir: &Path,
    lock: &str,
    path: &str,
    text: &str,
    symbol: &str,
    question: &str,
) -> Option<(Vec<Retrieved>, usize)> {
    let lock: Lock = toml::from_str(lock).ok()?;
    let (name, mut binding) = import(text, symbol)?;
    binding.path = path.into();
    let package = unique(&lock, &name)?;
    let sources = archive(dir, package)?;
    let signature = format!("impl FromStr for {symbol} {{");
    let entry = sources.iter().find_map(|(path, body)| {
        let lines: Vec<_> = body.lines().collect();
        let i = lines.iter().position(|line| line.trim() == signature)?;
        block(&lines, i, path)
    })?;
    let mut result = vec![binding, entry];
    follow(&sources, &mut result, "::");
    follow(&sources, &mut result, "::");
    // Format names and constants in the question are useful literal terms.
    let terms: Vec<_> = terms(question).filter(|w| *w != symbol).take(8).collect();
    if terms.is_empty() {
        return None;
    }
    let mut hits = behavior(&sources, &terms);
    if hits.is_empty() {
        let calls = result
            .iter()
            .skip(1)
            .map(|s| s.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for dep in package
            .dependencies
            .iter()
            .filter(|s| !s.contains(' '))
            .map(|s| s.replace('-', "_"))
            .filter(|s| calls.contains(&format!("{s}::")))
            .take(4)
        {
            let Some(child) = unique(&lock, &dep).and_then(|p| archive(dir, p)) else {
                continue;
            };
            hits = behavior(&child, &terms);
            if !hits.is_empty() {
                follow(&child, &mut result, ".");
                break;
            }
        }
    }
    if hits.is_empty() {
        return None;
    }
    let start = result.len();
    result.extend(hits);
    Some((result, start))
}
