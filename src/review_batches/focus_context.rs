//! Bound only optional follow-up prompts. The primary review and evidence
//! verifier still operate on the complete, pinned diff.
use super::{hunk_fragments, identifiers, ChangedFile, DiffSummary, HashSet, Report};
use crate::{domain::Finding, review_focus::Focus};

pub(super) fn select(diff: &DiffSummary, focus: &Focus, report: &Report) -> Vec<ChangedFile> {
    let mut terms = HashSet::new();
    if let Some(i) = focus.lead {
        let f = &report.findings[i];
        terms.extend(identifiers(&f.title).chain(identifiers(&f.reason)));
        terms.extend(f.evidence_terms.iter().flat_map(|t| identifiers(t)));
    }
    if let Some(symbol) = focus
        .evidence
        .as_ref()
        .and_then(|v| v["reference"].as_str())
    {
        terms.insert(symbol);
    }
    // A caller and its peers often share names that the prose omitted.
    if let Some(&seed) = focus.primary.first() {
        terms.extend(identifiers(&diff.files[seed].hunk_text).filter(|s| s.len() >= 8));
    }
    let per_file = (36_000 / focus.primary.len().max(1)).clamp(3600, 12000);
    focus
        .primary
        .iter()
        .map(|&i| {
            let file = &diff.files[i];
            let link_line = focus.evidence.as_ref().and_then(|v| {
                let field = if v["caller"] == file.path {
                    "line"
                } else if v["target"] == file.path {
                    "declaration_line"
                } else {
                    return None;
                };
                v[field].as_u64().and_then(|n| n.try_into().ok())
            });
            window(file, &report.findings, &terms, link_line, per_file)
        })
        .collect()
}

pub(super) fn support(file: &ChangedFile, primary: &[ChangedFile], report: &Report) -> String {
    let terms = primary
        .iter()
        .flat_map(|f| identifiers(&f.hunk_text))
        .filter(|s| s.len() >= 8)
        .collect();
    window(file, &report.findings, &terms, None, 4800).hunk_text
}

fn window(
    file: &ChangedFile,
    findings: &[Finding],
    terms: &HashSet<&str>,
    link_line: Option<u32>,
    limit: usize,
) -> ChangedFile {
    if file.hunk_text.len() <= limit || file.edits.is_empty() {
        return file.clone();
    }
    let mut parts = hunk_fragments(file, 1600);
    // Never bisect a line. Explicit link sites and reported ranges take
    // precedence over the soft byte target, even for long expressions.
    let mut ranked = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let edit = &part.edits[0];
        let overlaps = |start, end| {
            edit.target_lines > 0
                && edit.target_start <= end
                && start < edit.target_start.saturating_add(edit.target_lines)
        };
        let required = link_line.is_some_and(|n| overlaps(n, n))
            || findings.iter().any(|f| {
                f.location.path == file.path && overlaps(f.location.start_line, f.location.end_line)
            });
        let words: HashSet<_> = identifiers(&part.hunk_text)
            .filter(|word| terms.contains(word))
            .collect();
        let score: usize = words.iter().map(|word| word.len().min(32)).sum();
        let added = part.hunk_text.lines().any(|l| l.starts_with('+'));
        ranked.push((!required, !added, std::cmp::Reverse(score), index));
    }
    ranked.sort_unstable();
    let mut keep = HashSet::new();
    let mut left = limit;
    for (optional, _, _, i) in ranked {
        let size = parts[i].hunk_text.len();
        if !optional || keep.is_empty() || size <= left {
            keep.insert(i);
            left = left.saturating_sub(size);
        }
    }
    let mut result = file.clone();
    result.hunk_text.clear();
    result.edits.clear();
    result.excerpt.clear();
    for (index, part) in parts.iter_mut().enumerate() {
        if keep.contains(&index) {
            result.hunk_text.push_str(&part.hunk_text);
            result.edits.append(&mut part.edits);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_target_coordinates_and_complete_lines_without_repeating_whole_file() {
        let body: String = (0..1000).map(|i| format!("+call_{i}(\"ö\");\n")).collect();
        let text = format!("@@ -0,0 +1,1000 @@\n{body}");
        let file = ChangedFile {
            kind: "added".into(),
            path: "f.rs".into(),
            base_path: String::new(),
            edits: vec![crate::git::parse_hunk_header("-0,0 +1,1000 @@").unwrap()],
            unknown: false,
            hunk_text: text.clone(),
            excerpt: String::new(),
        };
        let selected = window(&file, &[], &HashSet::from(["call_45"]), Some(930), 3600);
        assert!(selected.hunk_text.len() <= 3600);
        for n in [46, 930] {
            assert_eq!(
                crate::git::selected_lines(&selected.hunk_text, n, n).unwrap(),
                crate::git::selected_lines(&text, n, n).unwrap()
            );
        }
        assert!(crate::git::selected_lines(&selected.hunk_text, 500, 500).is_none());
        assert_eq!(file.hunk_text, text);
    }
}
