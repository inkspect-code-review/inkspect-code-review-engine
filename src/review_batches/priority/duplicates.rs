//! Multiple review passes can describe one issue with different IDs. Only
//! compare verified findings in this run, never unresolved candidates.
use super::{Finding, HashSet, Location};
use crate::domain::SourceEvidence;
use std::collections::BTreeMap;

fn words(text: &str) -> HashSet<String> {
    const COMMON: &[&str] = &[
        "the", "for", "and", "are", "inside", "after", "before", "that", "this", "with", "from",
        "not", "add", "when", "only", "without", "also", "about", "should", "does", "must",
        "between", "into", "have", "using", "while", "which", "each", "will", "then", "any",
    ];
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| s.chars().count() >= 3)
        .map(str::to_lowercase)
        .filter(|s| !COMMON.contains(&s.as_str()))
        .take(256)
        .collect()
}

fn similar(a: &str, b: &str, minimum: usize, percent: usize) -> bool {
    let (a, b) = (words(a), words(b));
    let common = a.intersection(&b).count();
    common >= minimum && 100 * common >= percent * a.len().min(b.len())
}

fn overlaps(a: &Location, b: &Location) -> bool {
    a.path == b.path && a.start_line <= b.end_line && b.start_line <= a.end_line
}

fn same(a: &Finding, b: &Finding, evidence: &BTreeMap<String, SourceEvidence>) -> bool {
    if !overlaps(&a.location, &b.location) || a.revision != b.revision {
        return false;
    }
    // A shared helper or a common test plan alone is not evidence that
    // two problems have the same cause. Require intersecting source quotes
    // in the changed file and agreement on the diagnosis AND remedy.
    let cites = |id: &String| {
        let record = evidence.get(id)?;
        (record.revision == a.revision).then_some(record.location.as_ref()?)
    };
    let shared = a.evidence_ids.iter().filter_map(cites).any(|x| {
        overlaps(x, &a.location)
            && b.evidence_ids
                .iter()
                .filter_map(cites)
                .any(|y| overlaps(y, &b.location) && overlaps(x, y))
    });
    if !shared {
        return false;
    }
    if a.title == b.title && a.reason == b.reason && a.suggestion == b.suggestion {
        return true;
    }
    let same_quotes = a.evidence_ids.len() >= 2
        && a.evidence_ids.len() == b.evidence_ids.len()
        && a.evidence_ids.iter().all(|id| b.evidence_ids.contains(id));
    let related = similar(&a.title, &b.title, 3, 30)
        || (a.location == b.location
            && similar(&a.title, &b.title, 2, 25)
            && similar(&a.reason, &b.reason, 12, 70));
    if !related
        || !similar(
            &a.suggestion,
            &b.suggestion,
            4,
            if same_quotes { 30 } else { 50 },
        )
    {
        return false;
    }
    if similar(&a.reason, &b.reason, 8, 55) {
        return true;
    }
    // A broader finding can cover the same fix at a narrower branch.
    // Require the very same inline code change, not just a shared symbol.
    let contains = a.location != b.location
        && a.location.start_line <= b.location.start_line
        && b.location.end_line <= a.location.end_line;
    contains
        && similar(&a.reason, &b.reason, 10, 40)
        && repairs(&a.suggestion).any(|code| repairs(&b.suggestion).any(|other| other == code))
}

fn repairs(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (_, start) = text.split_once('`')?;
        let (code, rest) = start.split_once('`')?;
        text = rest;
        Some(code)
    })
    .take(16)
    .filter(|code| code.len() >= 16 && code.contains('(') && code.contains(')'))
}

pub(super) fn remove_repeats(
    findings: &[Finding],
    evidence: &BTreeMap<String, SourceEvidence>,
    removed: &mut HashSet<String>,
) {
    let mut order: Vec<_> = findings
        .iter()
        .filter(|f| !removed.contains(&f.id))
        .collect();
    // Prefer the higher severity and then the finding covering the wider
    // range. Never chain similarity through a discarded finding.
    order.sort_by_key(|f| {
        (
            f.severity,
            std::cmp::Reverse(f.location.end_line - f.location.start_line),
        )
    });
    let mut kept: Vec<&Finding> = Vec::new();
    for f in order {
        if kept.iter().any(|old| same(old, f, evidence)) {
            removed.insert(f.id.clone());
        } else {
            kept.push(f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ReviewJob, domain::Severity};

    #[test]
    fn only_overlapping_verified_diagnoses_with_the_same_repair_collapse() {
        let job: ReviewJob =
            serde_json::from_str(include_str!("../../../examples/job.example.json")).unwrap();
        let mut a = super::super::tests::candidate();
        a.title = "Dialog remains open when keyboard focus leaves".into();
        a.reason = "Pressing Tab moves keyboard focus outside the dialog while the overlay remains open and covers the page.".into();
        a.suggestion = "Close the dialog when keyboard focus leaves its wrapper.".into();
        a.location.end_line = 17;
        let mut evidence = BTreeMap::new();
        for start_line in [10, 14] {
            let item = SourceEvidence::from_location(
                &job,
                &a.revision,
                Location {
                    start_line,
                    end_line: start_line + 1,
                    ..a.location.clone()
                },
            );
            a.evidence_ids.push(item.id.clone());
            evidence.insert(item.id.clone(), item);
        }
        let mut b = a.clone();
        b.id = "repeat".into();
        b.severity = Severity::Low;
        b.location.end_line = 15;
        b.title = "Keyboard focus leaves an open dialog".into();
        b.reason = "Tab moves keyboard focus outside the dialog but the overlay remains open and covers the page.".into();
        b.suggestion =
            "Dismiss the open dialog as soon as keyboard focus leaves the wrapper.".into();
        let mut broad = a.clone();
        broad.title = "Worker retry continues during shutdown".into();
        broad.reason = "Worker retry continues during shutdown because callback ignores state after delay. Both queue and timer handlers can schedule tasks that touch freed shared buffers.".into();
        broad.suggestion = "Return early using guard `if (stopped) return;` after every delay.".into();
        let mut narrow = b.clone();
        narrow.title = "Worker retry continues past the deadline".into();
        narrow.reason = "Worker retry continues during shutdown because callback ignores state after delay. Pending asynchronous jobs release connections later than expected leaving client sessions active longer.".into();
        narrow.suggestion = "Return early using guard `if (stopped) return;` after the callback.".into();
        assert!(same(&broad, &narrow, &evidence));
        narrow.suggestion = "Return early using guard `if (expired) return;` after the callback.".into();
        assert!(!same(&broad, &narrow, &evidence));
        let mut other = b.clone();
        other.id = "different".into();
        other.reason = "Pointer clicks close the dialog before a selection can commit.".into();
        other.suggestion = "Commit the selection before dismissing the dialog.".into();
        let mut elsewhere = b.clone();
        elsewhere.id = "elsewhere".into();
        elsewhere.location.path = "other".into();
        let mut unproven = b.clone();
        unproven.id = "uncited".into();
        unproven.evidence_ids.clear();
        let mut removed = HashSet::new();
        remove_repeats(&[b, other, a, elsewhere, unproven], &evidence, &mut removed);
        assert_eq!(removed, HashSet::from(["repeat".to_owned()]));
    }
}
