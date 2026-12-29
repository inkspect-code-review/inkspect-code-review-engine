//! Turn the single model response into a verified, compatible `domain.Report`.
//!
//! The model is untrusted output. Even though it ran on untrusted input behind
//! a hardened prompt, we re-verify its claims here rather than trust them:
//!   * Every finding MUST cite a location that lies on a changed target line
//!     (`ChangeSet.Target` semantics). Findings off the change are discarded
//!     and counted in a presentation note.
//!   * Finding IDs are engine-derived (deterministic `F-<hash>`), so re-reviews
//!     dedup on GitHub; the model never supplies ids.
//!   * The diagram is validated for size/shape; labels are left intact in the
//!     structured data and only sanitized at Mermaid render time.
//!   * Severity must be P0..P3 (guaranteed by the typed decode).

use sha2::{Digest, Sha256};

use crate::review_locale::{ReviewLocale, fill};
use crate::domain::{
    Decision, Diagram, DiagramEdge, DiagramNode, Finding, Location, Report, ReviewExclusions,
    ReviewRun, Severity, SourceRevision,
};
use crate::git::DiffSummary;
use crate::model::{RawDiagram, RawReview};

/// Does `[start,end]` on the target side intersect a changed line? Mirrors Go
/// `ChangeSet.Target`.
fn on_changed_line(diff: &DiffSummary, path: &str, start: u32, end: u32) -> bool {
    for f in &diff.files {
        if f.path != path {
            continue;
        }
        if f.unknown {
            return true;
        }
        for e in &f.edits {
            if e.target_lines > 0
                && start <= e.target_start + e.target_lines - 1
                && end >= e.target_start
            {
                return true;
            }
            // Deletion point: a zero-length target range borders target_start.
            if e.target_lines == 0 && start <= e.target_start && end >= e.target_start.saturating_sub(1)
            {
                return true;
            }
        }
    }
    false
}

// Count the target lines actually sent to the model. A capped hunk can
// still have an edit range in the metadata even though its source was cut.
pub(super) fn visible_addition(hunks: &str, line: u32) -> bool {
    let mut current = None;
    let mut remaining = 0;
    let mut found = false;
    for text in hunks.lines() {
        if let Some(header) = text.strip_prefix("@@ ") {
            if remaining == 0 && found { return true; }
            let Some(edit) = crate::git::parse_hunk_header(header) else { return false };
            current = Some(edit.target_start);
            remaining = edit.target_lines;
            found = false;
        } else if let Some(number) = current {
            if text.starts_with('+') || text.starts_with(' ') {
                if remaining == 0 { return false; }
                found |= number == line && text.starts_with('+');
                remaining -= 1;
                current = number.checked_add(1);
            }
        }
    }
    remaining == 0 && found
}

/// Only admit unique assessments of supplied findings with visible target-side evidence.
pub fn verified_resolutions(
    prior: &[crate::config::PriorFinding], diff: &DiffSummary, raw: &RawReview,
) -> Vec<crate::domain::FindingResolution> {
    if raw.resolved_findings.len() > prior.len() { return Vec::new(); }
    raw.resolved_findings.iter().filter(|r| {
        let Some(source) = prior.iter().find(|p| p.thread == r.thread) else { return false };
        !r.explanation.trim().is_empty() && r.explanation.len() <= 800 && r.line > 0
            && raw.resolved_findings.iter().filter(|other| other.thread == r.thread).count() == 1
            && diff.files.iter().any(|f| !f.unknown && f.path == source.path)
            && diff.files.iter().any(|f| !f.unknown && f.path == r.path && visible_addition(&f.hunk_text, r.line))
            && !raw.findings.iter().any(|f| f.path == r.path && f.start_line <= r.line && r.line <= f.end_line)
    }).cloned().collect()
}

pub(crate) fn verified_suggestion(
    fix: crate::model::RawCodeFix, location: &Location, diff: &DiffSummary,
) -> Option<(Location, Vec<String>)> {
    if fix.original.is_empty() || fix.original == fix.replacement
        || crate::retrieval::indexer::contains_secret(&fix.original.join("\n"))
        || crate::retrieval::indexer::contains_secret(&fix.replacement.join("\n"))
        || fix.replacement.iter().map(|line| line.len() + 1).sum::<usize>() > 58_000
        || fix.replacement.iter().any(|line| line.chars().any(|c| c.is_control() && c != '\t'))
    {
        return None;
    }
    // A replacement may need adjacent lines. Keep the diagnosis and its ID
    // intact, and bind the edit to one overlapping range in the same hunk.
    let mut target = location.clone();
    if let Some(start) = fix.start_line {
        let end = start.checked_add(u32::try_from(fix.original.len() - 1).ok()?)?;
        if start > location.end_line || end < location.start_line { return None; }
        target.start_line = start;
        target.end_line = end;
    }
    let matches_source = diff.files.iter().filter(|f| f.path == target.path && !f.unknown)
        .any(|f| crate::git::selected_lines(&f.hunk_text, target.start_line, target.end_line)
            .is_some_and(|lines| lines == fix.original));
    matches_source.then_some((target, fix.replacement))
}

/// Discovery and evidence IDs must agree after restoring a published diagnosis.
pub(crate) fn previous_diagnosis<'a>(
    scope: &'a crate::config::FollowupScope, f: &crate::model::RawFinding,
) -> Option<&'a crate::config::PreviousDiagnosis> {
    let same_site = |old: &crate::config::PreviousDiagnosis| old.current_location.as_ref().is_some_and(|loc|
        loc.path == f.path && loc.start_line <= f.start_line && f.end_line <= loc.end_line);
    let exact = |old: &&crate::config::PreviousDiagnosis|
        same_site(old) && old.title == f.title && old.reason == f.reason;
    let mut matches = scope.previous_findings.iter().filter(exact);
    let text_match = matches.next().filter(|_| matches.next().is_none());
    let referenced = f.continuing_diagnosis.and_then(|id| id.checked_sub(1))
        .and_then(|i| scope.previous_findings.get(i)).filter(|old| same_site(old));
    text_match.or(referenced)
}

/// Keep historical PR code available as evidence without opening unrelated
/// findings on it. A cross-file symptom needs a verifiable causal edit.
pub fn scope_followup(raw: &mut RawReview, scope: &crate::config::FollowupScope,
                      diff: &DiffSummary) {
    let count = raw.findings.len();
    let mut historical_confirmation = false;
    let mut confirmed = std::collections::BTreeSet::new();
    raw.findings.retain_mut(|f| {
        if scope.includes(&f.path, f.start_line) { return true; }
        if f.change_evidence.as_ref().is_some_and(|cause|
            scope.includes(&cause.path, cause.line) && !cause.quote.trim().is_empty()
            && diff.files.iter().any(|file| file.path == cause.path && !file.unknown
                && crate::git::selected_lines(&file.hunk_text, cause.line, cause.line)
                    .is_some_and(|lines| lines.first().copied() == Some(cause.quote.as_str())))) {
            return true;
        }
        let Some(old) = previous_diagnosis(scope, f) else { return false };
        let (Some(advice), Some(loc)) = (&old.published, &old.current_location) else { return false };
        if !confirmed.insert((&loc.path,loc.start_line,loc.end_line,&old.title,&old.reason)) { return false; }
        f.start_line = loc.start_line;
        f.end_line = loc.end_line;
        f.title.clone_from(&old.title);
        f.reason.clone_from(&old.reason);
        f.severity = advice.severity;
        f.suggestion.clone_from(&advice.suggestion);
        f.verification.clone_from(&advice.verification);
        f.rule_source = None;
        f.code_fix = None;
        historical_confirmation = true;
        true
    });
    if historical_confirmation || raw.findings.len() != count {
        // The model's prose and scores can otherwise repeat a rejected claim.
        raw.summary = if raw.findings.is_empty() { raw.locale.labels().none.clone() }
            else { raw.findings.iter().map(|f| f.title.as_str()).collect::<Vec<_>>().join(". ") };
        raw.scores = None;
        raw.diagram = None;
        raw.change_alignment = None;
    }
}

// Only a verbatim, visible causal edit can rescue an off-diff symptom.
// A suggestion for the old location must never be applied at the new site.
fn causal_location(diff: &DiffSummary, cause: &crate::model::ChangeEvidence) -> Option<Location> {
    let loc = Location {
        path: cause.path.clone(),
        start_line: cause.line,
        end_line: cause.line,
    };
    if !loc.valid()
        || !cause.quote.chars().any(char::is_alphanumeric)
        || !on_changed_line(diff, &loc.path, cause.line, cause.line)
    {
        return None;
    }
    diff.files
        .iter()
        .any(|f| {
            f.path == loc.path
                && !f.unknown
                && visible_addition(&f.hunk_text, cause.line)
                && crate::git::selected_lines(&f.hunk_text, cause.line, cause.line)
                    .is_some_and(|lines| lines == [cause.quote.as_str()])
        })
        .then_some(loc)
}

const SCORE_BYTES: usize = 600;

/// Bound the displayed explanation once, before the table and prompt share it.
/// A long unbroken sentence has no safe stopping point, so signal the omission.
fn score_text(text: &str) -> String {
    let clean = sanitize_text(text.trim(), usize::MAX);
    if clean.len() <= SCORE_BYTES {
        return clean;
    }
    let prefix = &clean[..clean.floor_char_boundary(SCORE_BYTES)];
    for (i, c) in prefix.char_indices().rev() {
        let end = i + c.len_utf8();
        if matches!(c, '。' | '！' | '？' | '؟')
            || (matches!(c, '.' | '!' | '?') && clean[end..].starts_with(char::is_whitespace))
        {
            return clean[..end].to_owned();
        }
    }
    let short = &prefix[..prefix.floor_char_boundary(SCORE_BYTES - '…'.len_utf8())];
    let end = short.rfind(char::is_whitespace).unwrap_or(short.len());
    format!("{}…", short[..end].trim_end())
}

fn finding_rationale(finding: &Finding, line: u32, single: bool) -> String {
    let location = format!(" ({}:{line})", finding.location.path);
    if single {
        let reason = sanitize_text(finding.reason.trim(), usize::MAX);
        if reason.is_empty() {
            return reason;
        }
        if reason.len() + location.len() <= SCORE_BYTES {
            return format!("{reason}{location}");
        }
    }
    // Prefer a complete verified title over a fragment of a long explanation.
    let title = score_text(&finding.title);
    if title.is_empty() || title.len() + location.len() > SCORE_BYTES {
        return title;
    }
    format!("{title}{location}")
}

fn join_rationales(reasons: &[String]) -> String {
    let mut text = String::new();
    for (index, reason) in reasons.iter().enumerate() {
        let separator = if index == 0 { "" } else { " · " };
        let omitted = " · …";
        let reserve = if index + 1 < reasons.len() { omitted.len() } else { 0 };
        if index > 0 && text.len() + separator.len() + reason.len() + reserve > SCORE_BYTES {
            if text.len() + omitted.len() <= SCORE_BYTES {
                text.push_str(omitted);
            }
            break;
        }
        text.push_str(separator);
        text.push_str(reason);
    }
    text
}

/// An explanation of a deduction must survive sanitization. PR deductions
/// must point to a finding on a visible edit. Verification invalidates both
/// scores whenever any candidate is removed.
pub(super) fn checked_scores(
    raw: crate::model::RawScores,
    findings: &[Finding],
    require_basis: bool,
    visible: impl Fn(&str, u32) -> bool,
) -> Option<crate::domain::Scores> {
    let dimension = |s: crate::model::RawScore, security: bool| {
        let reject = |reason: &'static str| {
            let _ = crate::telemetry::record(serde_json::json!({
                "kind":"review.score_rejected", "reason":reason,
                "dimension":if security { "security" } else { "code_quality" }
            }));
            None
        };
        let mut rationale = score_text(&s.rationale);
        if !(1..=5).contains(&s.score) {
            return reject("score_range");
        }
        if rationale.trim().is_empty() {
            return reject("missing_rationale");
        }
        let mut to_improve = String::new();
        if s.score < 5 {
            use crate::model::{Improvement, LocatedImprovement};
            let grouped = matches!(&s.to_improve, Improvement::Located(_)) && !security;
            let items = match s.to_improve {
                Improvement::Text(note) if !require_basis => {
                    to_improve = sanitize_text(&note, 500);
                    if to_improve.trim().is_empty() {
                        return reject("missing_improvement");
                    }
                    Vec::new()
                }
                Improvement::Text(note) => {
                    let Some(basis) = s.basis else {
                        return reject("missing_score_location");
                    };
                    vec![LocatedImprovement { note, basis }]
                }
                Improvement::Located(items) => {
                    if s.basis.is_some() || !(1..=12).contains(&items.len()) {
                        return reject("invalid_improvement_list");
                    }
                    items
                }
            };
            let mut linked = std::collections::BTreeMap::new();
            for item in items {
                let note = sanitize_text(&item.note, 500);
                if note.trim().is_empty() {
                    return reject("missing_improvement");
                }
                let crate::model::ScoreBasis { path, line } = item.basis;
                if line == 0 || !visible(&path, line) {
                    return reject("score_location_outside_excerpt");
                }
                let mut matches: Vec<_> = findings.iter().filter(|f| {
                    f.location.path == path
                        && (f.location.start_line..=f.location.end_line).contains(&line)
                }).collect();
                if matches.is_empty() {
                    return reject(if security { "security_without_finding" } else { "quality_without_finding" });
                }
                // A location can cover several findings. Prefer an exact
                // remedy. Otherwise describe the supported quality issues
                // together, without guessing which one is a security issue.
                if matches.len() > 1 {
                    let exact: Vec<_> = matches.iter().copied()
                        .filter(|f| sanitize_text(&f.suggestion, 500) == note).collect();
                    if exact.len() == 1 {
                        matches = exact;
                    } else if !grouped {
                        return reject("ambiguous_score_finding");
                    }
                }
                for finding in matches {
                    linked.entry(&finding.id).or_insert((finding, line));
                }
            }
            // Only reuse the published findings. The assessment cannot add
            // a new diagnosis or an unchecked remedy at a valid location.
            if !linked.is_empty() {
                let mut reasons = Vec::new();
                let mut remedies = Vec::new();
                for (f, line) in linked.values() {
                    let reason = finding_rationale(f, *line, linked.len() == 1);
                    let remedy = sanitize_text(&f.suggestion, 500);
                    if reason.trim().is_empty() || remedy.trim().is_empty() {
                        return reject("incomplete_score_finding");
                    }
                    reasons.push(reason);
                    remedies.push(remedy);
                }
                // Never split a path or a finding when grouping deductions.
                rationale = join_rationales(&reasons);
                to_improve = sanitize_text(&remedies.join(" "), 500);
            }
        }
        Some(crate::domain::Score {
            score: s.score,
            rationale,
            to_improve,
        })
    };
    let code_quality = dimension(raw.code_quality, false);
    let security = dimension(raw.security, true);
    Some(crate::domain::Scores {
        code_quality: code_quality?,
        security: security?,
    })
}

/// Build the final report from the single model response.
pub fn build_report(
    run_id: &str,
    target: &SourceRevision,
    base: &SourceRevision,
    model_provider: &str,
    model_id: &str,
    diff: &DiffSummary,
    mut raw: RawReview,
    job: Option<&crate::config::ReviewJob>,
) -> Report {
    if let Some(scope) = job.and_then(|j| j.followup.as_ref()) {
        let before = raw.findings.len();
        scope_followup(&mut raw, scope, diff);
        if raw.findings.len() < before {
            let _ = crate::telemetry::record(serde_json::json!({"kind":"review.scope_filtered",
                "count":before - raw.findings.len(),"reason":"followup_scope"}));
        }
    }
    let labels = raw.locale.labels();
    let mut findings: Vec<Finding> = Vec::new();
    let mut discarded = 0usize;
    let mut notes: Vec<String> = Vec::new();

    for mut rf in raw.findings {
        let mut loc = Location {
            path: rf.path.clone(),
            start_line: rf.start_line,
            end_line: rf.end_line,
        };
        if !loc.valid() || !on_changed_line(diff, &loc.path, loc.start_line, loc.end_line) {
            let recovered = job
                .filter(|j| j.followup.is_none() && j.prior_findings.is_empty())
                .filter(|_| loc.valid())
                .and_then(|_| rf.change_evidence.as_ref())
                .and_then(|cause| causal_location(diff, cause));
            let id = finding_id(
                target,
                recovered.as_ref().unwrap_or(&loc),
                &rf.title,
                &rf.reason,
            );
            let reason = if !loc.valid() {
                "invalid_location"
            } else {
                "outside_diff"
            };
            // Optional diagnostics cannot turn a successfully decoded review into a failure.
            let _ = crate::telemetry::record(serde_json::json!({"kind":"review.finding_location",
                "finding_id":id,"reason":reason,"recovered":recovered.is_some(),"severity":rf.severity}));
            let Some(repaired) = recovered else {
                discarded += 1;
                continue;
            };
            loc = repaired;
            rf.code_fix = None;
            rf.rule_source = None;
        }
        let id = finding_id(target, &loc, &rf.title, &rf.reason);
        // Resolve identity before discarding the reviewer's mapped reference.
        // A changed explanation alone cannot establish a change in impact.
        let continuation = job.and_then(|j| j.followup.as_ref()).and_then(|scope| {
            let old = previous_diagnosis(scope, &rf)?;
            let previous_severity = old.published.as_ref()?.severity;
            let impact = rf.change_evidence.as_ref()
                .filter(|cause| scope.includes(&cause.path, cause.line)
                    && rf.reason.trim() != old.reason.trim())
                .and_then(|cause| causal_location(diff, cause))
                .map(|edit| crate::domain::ImpactChange { previous_reason: old.reason.clone(), edit });
            Some(crate::domain::Continuation { previous_severity, impact })
        });
        if let Some(prior) = continuation.as_ref().filter(|c| c.impact.is_none()) {
            rf.severity = prior.previous_severity;
        }
        let (edit, replacement_lines) = rf.code_fix
            .and_then(|fix| verified_suggestion(fix, &loc, diff)).unzip();
        findings.push(Finding {
            continuation,
            evidence_terms: rf.evidence_terms.unwrap_or_default(),
            rule_source: job.and_then(|j| {
                j.review_rules
                    .verify(&loc.path, rf.rule_source.as_ref()?, j)
            }),
            advisory: None,
            id,
            title: rf.title,
            severity: rf.severity,
            reason: rf.reason,
            suggestion: rf.suggestion,
            suggestion_location: edit.filter(|range| range != &loc),
            replacement_lines,
            verification: rf.verification,
            revision: target.clone(),
            location: loc,
            evidence_ids: Vec::new(),
        });
    }

    // Deterministic order: P0 first, then by id.
    findings.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.id.cmp(&b.id)));

    if discarded > 0 {
        // Discarded claims must not survive in prose, ratings, or a diagram.
        raw.summary = if findings.is_empty() { labels.none.clone() } else {
            findings.iter().map(|f| f.title.as_str()).collect::<Vec<_>>().join(". ")
        };
        raw.scores = None;
        raw.change_alignment = None;
        raw.diagram = None;
        notes.push(fill(&labels.discarded, &[("count", &discarded.to_string())]));
    }

    // Decision: engine-derived, not taken from the model, so a prompt-injected
    // "ready_for_human" cannot override real findings.
    let has_blocking = findings
        .iter()
        .any(|f| f.severity != Severity::Low);
    let decision = if has_blocking {
        Decision::NeedsChanges
    } else {
        Decision::ReadyForReview
    };

    let scores = raw.scores.and_then(|s| checked_scores(s, &findings, job.is_some(), |path, line| {
        diff.files.iter().any(|f| f.path == path && !f.unknown && visible_addition(&f.hunk_text, line))
    }));

    let diagram = raw.diagram.and_then(|d| validate_diagram(d, &mut notes, labels));

    // Carry alignment through, bounding and sanitizing the model's prose. The
    // level is normalized to the allowed set; anything else becomes "unclear".
    let change_alignment = raw.change_alignment.map(|a| {
        let level = match a.level.as_str() {
            "aligned" | "partial" | "diverging" => a.level,
            _ => "unclear".to_string(),
        };
        crate::domain::ChangeAlignment {
            level,
            rationale: sanitize_text(&a.rationale, 600),
        }
    });

    Report {
        locale: raw.locale,
        presentation: None, resolved_findings: Vec::new(),
        schema_version: "1".into(),
        run: ReviewRun {
            id: run_id.to_string(),
            status: "completed".into(),
            freshness: "current".into(),
            coverage_complete: true,
            target: target.clone(),
            base: base.clone(),
            model: crate::domain::ModelSelection {
                provider: model_provider.into(),
                model_id: model_id.into(),
            },
            exclusions: None,
            review_notes: Vec::new(),
        },
        summary: sanitize_text(&raw.summary, 4000),
        decision,
        change_alignment,
        scores,
        findings,
        evidence: Vec::new(),
        verification_gaps: Vec::new(),
        diagram,
        presentation_notes: notes,
    }
}

/// Attach the `.inkspectignore` scope to a report: the structured metadata
/// whenever a policy exists, and a short note when it excluded files.
pub fn with_exclusions(mut report: Report, exclusions: Option<ReviewExclusions>) -> Report {
    if let Some(e) = exclusions.as_ref().filter(|e| e.excluded_files > 0) {
        report.presentation_notes.push(e.localized_note(&report.locale));
    }
    report.run.exclusions = exclusions;
    report
}

/// The report when `.inkspectignore` excludes every changed file. No model is
/// called, so there is nothing to verify and nothing to charge.
pub fn excluded_report(
    run_id: &str,
    target: &SourceRevision,
    base: &SourceRevision,
    model_provider: &str,
    model_id: &str,
    exclusions: ReviewExclusions,
) -> Report {
    let report = Report {
        locale: ReviewLocale::default(),
        presentation: None, resolved_findings: Vec::new(),
        schema_version: "1".into(),
        run: ReviewRun {
            id: run_id.to_string(),
            status: "completed".into(),
            freshness: "current".into(),
            coverage_complete: true,
            target: target.clone(),
            base: base.clone(),
            model: crate::domain::ModelSelection {
                provider: model_provider.into(),
                model_id: model_id.into(),
            },
            exclusions: None,
            review_notes: Vec::new(),
        },
        summary: "Every changed file is excluded by the repository's .inkspectignore, so there was nothing to review.".into(),
        decision: Decision::ReadyForReview,
        change_alignment: None,
        scores: None,
        findings: Vec::new(),
        evidence: Vec::new(),
        verification_gaps: Vec::new(),
        diagram: None,
        presentation_notes: Vec::new(),
    };
    with_exclusions(report, Some(exclusions))
}

/// Validate the model diagram into the domain shape, or drop it with a note.
fn validate_diagram(d: RawDiagram, notes: &mut Vec<String>, labels: &crate::review_locale::Labels) -> Option<Diagram> {
    if !d.meaningful {
        return None;
    }
    let title = d.title.unwrap_or_default();
    let view = d.view.unwrap_or_else(|| "current".into());
    if title.trim().is_empty()
        || title.len() > 200
        || (view != "current" && view != "proposed")
        || d.nodes.len() < 2
        || d.nodes.len() > 30
        || d.edges.is_empty()
        || d.edges.len() > 60
    {
        notes.push(labels.diagram_shape.clone());
        return None;
    }
    let mut ids = std::collections::HashSet::new();
    let mut nodes = Vec::with_capacity(d.nodes.len());
    for n in d.nodes {
        if n.id.is_empty()
            || n.id.len() > 64
            || n.label.trim().is_empty()
            || n.label.len() > 200
            || !ids.insert(n.id.clone())
        {
            notes.push(labels.diagram_node.clone());
            return None;
        }
        nodes.push(DiagramNode {
            evidence_ids: Vec::new(),
            id: n.id,
            label: n.label,
            issue: n.issue,
            decision: n.decision,
        });
    }
    let mut edges = Vec::with_capacity(d.edges.len());
    for e in d.edges {
        if !ids.contains(&e.from) || !ids.contains(&e.to) || e.label.len() > 200 {
            notes.push(labels.diagram_edge.clone());
            return None;
        }
        edges.push(DiagramEdge {
            evidence_ids: Vec::new(),
            from: e.from,
            to: e.to,
            label: e.label,
            missing: e.missing,
        });
    }
    Some(Diagram {
        direction: Default::default(),
        title,
        view,
        nodes,
        edges,
        evidence_ids: Vec::new(),
    })
}

/// Deterministic finding id: `F-` + first 16 hex of sha256 over the identifying
/// fields, so identical findings across re-runs collide and dedup.
pub(crate) fn finding_id(rev: &SourceRevision, loc: &Location, title: &str, reason: &str) -> String {
    let mut h = Sha256::new();
    h.update(rev.revision_id.as_bytes());
    h.update(b"\0");
    h.update(loc.path.as_bytes());
    h.update(format!("\0{}-{}\0", loc.start_line, loc.end_line).as_bytes());
    h.update(normalize_ws(title).as_bytes());
    h.update(b"\0");
    h.update(normalize_ws(reason).as_bytes());
    let hex = hex::encode(h.finalize());
    format!("F-{}", &hex[..16])
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Collapse control characters, replace dashes used as separators, and bound
/// the length of model-authored prose. Per product style, no dash characters
/// appear in output: em dash and en dash become a semicolon; a spaced hyphen
/// used as a separator ( - ) becomes a comma. In-word hyphens (e.g. "human-player")
/// are preserved.
pub fn sanitize_text(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(c) = chars.next() {
        match c {
            _ if c.is_control() && c != '\n' => {
                out.push(' ');
            }
            // Em dash / en dash / horizontal bar / minus sign: treat as a clause
            // separator.
            '\u{2014}' | '\u{2013}' | '\u{2015}' | '\u{2212}' => {
                // Drop a preceding space, then write "; ".
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push_str("; ");
                // Skip a following space.
                while chars.peek() == Some(&' ') {
                    chars.next();
                }
            }
            // ASCII hyphen used as a separator: " - " -> ", ".
            '-' if prev == Some(' ') && chars.peek() == Some(&' ') => {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push_str(", ");
                chars.next(); // consume the trailing space
            }
            _ => out.push(c),
        }
        prev = Some(c);
    }
    crate::retrieval::bounded(&out, max)
}

/// Render the structured diagram into Mermaid, generating node ids (`n{i}`) and
/// sanitizing labels so model/source text cannot inject Mermaid syntax. Mirrors
/// the Go engine's `report.Mermaid` + `mermaidLabel`.
pub fn mermaid(d: &Diagram) -> String {
    use crate::domain::DiagramDirection;
    let mut b = String::from(match d.direction {
        DiagramDirection::TopDown => "flowchart TD\n",
        DiagramDirection::LeftToRight => "flowchart LR\n",
    });
    let mut index = std::collections::HashMap::new();
    for (i, n) in d.nodes.iter().enumerate() {
        index.insert(n.id.clone(), i);
        let (open, close) = if n.decision { ('{', '}') } else { ('[', ']') };
        let style = if n.issue { ":::issue" } else if n.decision { ":::decision" } else { "" };
        b.push_str(&format!("    n{i}{open}\"{}\"{close}{style}\n", mermaid_label(&n.label)));
    }
    for e in &d.edges {
        let (Some(&from), Some(&to)) = (index.get(&e.from), index.get(&e.to)) else {
            continue;
        };
        let arrow = if e.missing { "-.->" } else { "-->" };
        if e.label.is_empty() {
            b.push_str(&format!("    n{from} {arrow} n{to}\n"));
        } else {
            b.push_str(&format!(
                "    n{from} {arrow}|\"{}\"| n{to}\n",
                mermaid_label(&e.label)
            ));
        }
    }
    if d.nodes.iter().any(|n| n.decision && !n.issue) {
        b.push_str("    classDef decision fill:#fff1c2,stroke:#956300,color:#382600\n");
    }
    if d.nodes.iter().any(|n| n.issue) {
        b.push_str("    classDef issue fill:#ffe2df,stroke:#af3935,color:#481414\n");
    }
    b
}

/// Replace Mermaid/HTML syntax delimiters with display-equivalent glyphs so a
/// malicious label cannot break out of its quoted node/edge. Matches the Go
/// `mermaidLabel` substitution set.
fn mermaid_label(text: &str) -> String {
    let one_line: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let runes: Vec<char> = one_line.chars().collect();
    let mut out = String::new();
    for (i, &r) in runes.iter().enumerate() {
        if r == '&' {
            let prev = i.checked_sub(1).map(|j| runes[j]) == Some('&');
            let next = runes.get(i + 1) == Some(&'&');
            if prev || next {
                out.push('&');
            } else {
                out.push('＆');
            }
        } else if r.is_alphanumeric()
            || " -.:?_=+/,()'!|".contains(r)
        {
            out.push(r);
        } else {
            out.push(match r {
                '"' => '”',
                '<' => '＜',
                '>' => '＞',
                '`' => '’',
                '\\' => '∖',
                '#' => '＃',
                '%' => '％',
                '[' => '［',
                ']' => '］',
                '{' => '｛',
                '}' => '｝',
                ';' => '；',
                other => other,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev() -> SourceRevision {
        SourceRevision {
            tenant_id: "t".into(),
            provider: "github".into(),
            provider_instance: "github.com".into(),
            repository_id: "1".into(),
            revision_id: "abc".into(),
        }
    }

    #[test]
    fn long_score_explanations_keep_complete_sentences_and_locations() {
        let long = "ş".repeat(401);
        assert_eq!(score_text(&format!("Safe in v1.2. {long}")), "Safe in v1.2.");
        assert_eq!(score_text(&format!("変更なし。{long}")), "変更なし。");
        let one = score_text(&long);
        assert!(one.ends_with('…') && one.len() <= SCORE_BYTES);
        let first = format!("{} (one.rs:1)", "A".repeat(310));
        let second = format!("{} (two.rs:2)", "B".repeat(310));
        assert_eq!(join_rationales(&[first.clone(), second]), format!("{first} · …"));
    }

    #[test]
    fn mermaid_label_neutralizes_injection() {
        let label = r#"x"] click x "javascript:alert(1)"#;
        let rendered = mermaid_label(label);
        assert!(!rendered.contains("\"]"));
        assert!(rendered.contains('”'));
    }

    #[test]
    fn mermaid_keeps_boolean_operators() {
        assert!(mermaid_label("a && b").contains("&&"));
    }

    #[test]
    fn finding_id_is_deterministic() {
        let loc = Location { path: "a.rs".into(), start_line: 1, end_line: 2 };
        let a = finding_id(&rev(), &loc, "t", "r");
        let b = finding_id(&rev(), &loc, "t", "r");
        assert_eq!(a, b);
        assert!(a.starts_with("F-"));
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;
    use crate::config::PriorFinding;
    use crate::git::{ChangedFile, DiffSummary};
    use serde_json::json;

    #[test]
    fn historical_dismissals_do_not_override_current_review_evidence() {
        let mut job: crate::config::ReviewJob = serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        let old = json!({"thread":"15","path":"app.rs","start":12,"end":12,"title":"Missing guard",
            "reason":"The handler assumes a user.","feedback":"Die Middleware prüft das bereits."});
        job.dismissed_findings.push(serde_json::from_value(old).unwrap());
        let target = job.target_revision();
        let diff = DiffSummary {files: vec![ChangedFile {path:"app.rs".into(),base_path:"app.rs".into(),kind:"modified".into(),
            unknown:false,edits:vec![crate::git::LineEdit{base_start:12,base_lines:2,target_start:12,target_lines:2}],
            hunk_text:String::new(),excerpt:String::new()}]};
        let candidate = json!({"path":"app.rs","start_line":12,"end_line":12,"title":"Missing guard",
            "reason":"The handler assumes a user.","severity":"P1","suggestion":"Validate user","verification":"Check the handler"});
        let report = |job: &crate::config::ReviewJob, items| {
            let raw = serde_json::from_value(json!({"summary":"Reviewed","decision":"needs_changes","findings":items})).unwrap();
            build_report("run",&target,&target,"test","test",&diff,raw,Some(job))
        };
        let mut paraphrase = candidate.clone();
        paraphrase["title"] = json!("Unchecked user");
        paraphrase["dismissed_thread"] = json!("15");
        let mut different = candidate.clone();
        different["reason"] = json!("Different failure at the same line");
        let mut elsewhere = paraphrase.clone();
        elsewhere["start_line"] = json!(13);
        elsewhere["end_line"] = json!(13);
        different["dismissed_thread"] = json!("15");
        let mut result = report(&job,json!([candidate,paraphrase,different,elsewhere]));
        assert_eq!(result.findings.len(),4);
        crate::render::attach(&mut result);
        assert_eq!(result.presentation.unwrap().github_findings.len(),4);
        assert_eq!(report(&job,json!([candidate])).findings.len(),1);
        job.dismissed_findings[0].previous_code = Some("old implementation".into());
        assert_eq!(report(&job,json!([paraphrase,candidate])).findings.len(),2);
    }

    #[test]
    fn pr_feedback_reaches_other_files_and_never_silently_suppresses_a_new_issue() {
        let mut job: crate::config::ReviewJob =
            serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        let reply = json!({"thread":"15","original_head":job.base_sha,"path":"app.rs","start":12,"end":12,
            "title":"Missing guard","reason":"The handler assumes a user.","feedback":"The middleware checks it."});
        job.finding_feedback = vec![serde_json::from_value(reply.clone()).unwrap(); 21];
        for (i, intent) in ["false_positive", "fixed", "deferred", "accepted_risk"].iter().enumerate() {
            let mut item = reply.clone();
            item["intent"] = json!(intent);
            job.finding_feedback[i + 1] = serde_json::from_value(item).unwrap();
        }
        job.validate().unwrap();
        let changed = ChangedFile {path:"middleware.rs".into(),base_path:"middleware.rs".into(),kind:"modified".into(),
            unknown:false,edits:vec![crate::git::LineEdit{base_start:12,base_lines:1,target_start:12,target_lines:1}],
            hunk_text:"@@ -12 +12 @@\n-check_user();\n+pass();\n".into(),excerpt:String::new()};
        let files = vec![changed];
        let message = crate::prompts::user_message_with_links("nonce","title","body",&files,&files,&[],
            &json!([]),&[],None,None,Some(&job));
        let payload: serde_json::Value = serde_json::from_str(message.lines().nth(1).unwrap()).unwrap();
        assert_eq!(payload["untrusted_finding_feedback"][0],reply);
        for (i, intent) in ["false_positive", "fixed", "deferred", "accepted_risk"].iter().enumerate() {
            assert_eq!(payload["untrusted_finding_feedback"][i + 1]["intent"], *intent);
        }
        assert_eq!(payload["untrusted_finding_feedback"].as_array().unwrap().len(),21);
        let location = crate::domain::Location {path:"middleware.rs".into(),start_line:12,end_line:12};
        job.finding_feedback[0].current_location = Some(location);
        let raw = serde_json::from_value(json!({"summary":"Guard removed","decision":"needs_changes","findings":[{
            "path":"middleware.rs","start_line":12,"end_line":12,"title":"Missing guard","severity":"P1",
            "reason":"The handler assumes a user.","suggestion":"Restore guard","verification":"Check the handler"
        }]})).unwrap();
        let target = job.target_revision();
        let report = build_report("run",&target,&target,"test","test",&DiffSummary{files},raw,Some(&job));
        assert_eq!(report.findings.len(),1);
    }

    #[test]
    fn review_context_limits_use_serialized_bytes() {
        let reply = json!({"thread":"15","original_head":"a".repeat(40),"path":"app.rs","start":1,"end":1,
            "title":"Title","reason":"Reason","feedback":"x".repeat(8000)});
        let feedback: crate::config::FindingFeedback = serde_json::from_value(reply).unwrap();
        assert!(crate::config::valid_feedback(&vec![feedback.clone(); 7]));
        assert!(!crate::config::valid_feedback(&vec![feedback; 9]));
        let mut scope: crate::config::FollowupScope = serde_json::from_value(json!({
            "previous_head":"a".repeat(40),"ranges":[],
            "previous_findings":[{"path":"app.rs","title":"Title","reason":"x".repeat(6000)}]})).unwrap();
        scope.previous_findings = vec![scope.previous_findings[0].clone();5];
        assert!(scope.valid());
        scope.previous_findings.push(scope.previous_findings[0].clone());
        assert!(!scope.valid());
    }

    #[test]
    fn followups_keep_new_edits_verified_cross_file_effects_and_continuing_diagnoses() {
        let scope: crate::config::FollowupScope = serde_json::from_value(json!({"previous_head":"a".repeat(40),
            "ranges":[{"path":"caller.rs","start_line":5,"end_line":5}],
            "previous_findings":[{"path":"callee.rs","title":"Existing","reason":"Original issue","published":{"severity":"P2","suggestion":"Original advice","verification":"Original check"},"current_location":{"path":"callee.rs","start_line":5,"end_line":5}}]})).unwrap();
        let file = |path: &str, line: &str| ChangedFile {path:path.into(),base_path:path.into(),kind:"modified".into(),
            unknown:false,edits:vec![crate::git::LineEdit{base_start:5,base_lines:1,target_start:5,target_lines:1}],
            hunk_text:format!("@@ -5 +5 @@\n-old();\n+{line}\n"),excerpt:String::new()};
        let diff = DiffSummary {files:vec![file("caller.rs","call_unchecked();"),file("callee.rs","process();")]};
        let candidate = |path: &str, title: &str| json!({"path":path,"start_line":5,"end_line":5,"title":title,"reason":"Original issue",
            "severity":"P1","suggestion":"fix","verification":"test"});
        let mut effect = candidate("callee.rs","Affected by caller");
        effect["continuing_diagnosis"] = json!(1);
        effect["reason"] = json!("New caller bypasses the guard");
        effect["suggestion"] = json!("Restore caller validation");
        effect["change_evidence"] = json!({"path":"caller.rs","line":5,"quote":"call_unchecked();"});
        let mut unrelated = candidate("callee.rs","Unrelated");
        unrelated["change_evidence"] = json!({"path":"caller.rs","line":5,"quote":"unseen();"});
        let mut continued = candidate("callee.rs","Reworded title");
        continued["reason"] = json!("An updated explanation");
        continued["continuing_diagnosis"] = json!(1);
        let mut exact = candidate("callee.rs","Existing");
        exact["suggestion"] = json!("Unverified advice");
        exact["code_fix"] = json!({"original":["process();"],"replacement":[]});
        let mut missing_advice = scope.clone();
        missing_advice.previous_findings[0].published = None;
        let mut legacy_review = serde_json::from_value(json!({"summary":"Exact","decision":"needs_changes",
            "findings":[exact,continued,effect]})).unwrap();
        scope_followup(&mut legacy_review,&missing_advice,&diff);
        assert_eq!(legacy_review.findings.len(),1);
        assert_eq!(legacy_review.findings[0].title,"Affected by caller");
        assert_eq!(legacy_review.findings[0].suggestion,"Restore caller validation");
        let mut exact_review = serde_json::from_value(json!({"summary":"Exact","decision":"needs_changes","findings":[exact]})).unwrap();
        scope_followup(&mut exact_review,&scope,&diff);
        assert_eq!(exact_review.findings[0].suggestion,"Original advice");
        assert_eq!(exact_review.findings[0].severity,Severity::Medium);
        assert!(exact_review.findings[0].code_fix.is_none());
        let mut other_site = continued.clone();
        other_site["start_line"] = json!(15);
        other_site["end_line"] = json!(15);
        assert!(scope.covered_by(&diff));
        assert!(!scope.covered_by(&DiffSummary { files:vec![file("callee.rs","process();")] }));
        let mut job: crate::config::ReviewJob =
            serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        job.followup = Some(scope.clone());
        let prompt = crate::prompts::user_message_with_links("nonce","","",&diff.files,&diff.files[1..],&[],
            &json!([]),&[],None,None,Some(&job));
        let payload: serde_json::Value = serde_json::from_str(prompt.lines().nth(1).unwrap()).unwrap();
        assert_eq!(payload["followup"]["ranges"][0]["path"],"caller.rs");
        let mut raw = serde_json::from_value(json!({"summary":"Unrelated","decision":"needs_changes",
            "findings":[candidate("caller.rs","Direct"),continued,effect,unrelated,other_site,exact,candidate("callee.rs","Old code")]})).unwrap();
        scope_followup(&mut raw,&scope,&diff);
        assert_eq!(raw.findings.iter().map(|f| f.title.as_str()).collect::<Vec<_>>(),["Direct","Existing","Affected by caller"]);
        assert_eq!(raw.findings[1].suggestion,"Original advice");
        assert_eq!(raw.findings[1].verification,"Original check");
        assert_eq!(raw.findings[2].reason,"New caller bypasses the guard");
        assert_eq!(raw.findings[2].suggestion,"Restore caller validation");
        assert!(!raw.summary.contains("Unrelated"));
    }

    #[test]
    fn resolution_needs_a_known_finding_and_visible_added_source() {
        let diff = DiffSummary { files: vec![ChangedFile {
            path: "code.rs".into(), base_path: "code.rs".into(), kind: "modified".into(), unknown: false,
            edits: vec![], hunk_text: "@@ -5,2 +5,2 @@\n context\n-old\n+corrected\n".into(), excerpt: String::new(),
        }] };
        let prior = vec![PriorFinding { thread: "12".into(), path: "code.rs".into(), title: "Issue".into(),
            reason: "Reason".into(), suggestion: "Suggestion".into() }];
        let resolution = json!({"thread":"12","path":"code.rs","line":6,"explanation":"Checks the target before admitting the request."});
        let review = |items| serde_json::from_value(json!({"summary":"Reviewed","decision":"ready","findings":[],"resolved_findings":items})).unwrap();
        let raw = review(json!([resolution]));
        assert_eq!(verified_resolutions(&prior, &diff, &raw).len(), 1);
        assert!(verified_resolutions(&[], &diff, &raw).is_empty());
        for (key, value) in [("thread",json!("13")), ("path",json!("foreign.rs")), ("line",json!(5)), ("line",json!(7)), ("explanation",json!(" "))] {
            let mut wrong = resolution.clone();
            wrong[key] = value;
            assert!(verified_resolutions(&prior, &diff, &review(json!([wrong]))).is_empty());
        }
        assert!(verified_resolutions(&prior, &diff, &review(json!([resolution,resolution]))).is_empty());
        assert!(!visible_addition("@@ -1 +1,3 @@\n+incomplete\n", 1));
        assert!(!visible_addition("@@ -1 +1 @@\n-removed\n", 1));
    }
}
