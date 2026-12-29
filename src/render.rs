//! Render a `Report` to Markdown for GitHub (check summary / PR comment body)
//! and the CLI. Mermaid is produced from the structured diagram via
//! `crate::review::mermaid`, which generates safe node ids and sanitizes labels.
//!
//! All model/repository-authored text is escaped for Markdown and GitHub
//! mentions before embedding. Code fences grow to exceed any backtick run in
//! the content so a crafted snippet cannot close its enclosing block.

use crate::review_locale::{Labels, fill};
use crate::domain::{Decision, Finding, GithubSummaryFinding, GithubSummaryParts, Presentation, Report, Severity};
use crate::review::{mermaid, sanitize_text};

/// Engine version shown in the footer. Tracks the crate version.
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn attach_with_direction(report: &mut Report, direction: crate::domain::DiagramDirection) {
    if let Some(diagram) = &mut report.diagram {
        diagram.direction = direction;
    }
    attach(report);
}

/// A saved review can predate persisted model labels. Keep its original wording.
pub fn attach_saved(report: &mut Report) -> crate::error::Result<()> {
    if report.locale.needs_saved_presentation() {
        if report.presentation.is_none() {
            return Err(crate::error::err(crate::error::Code::QueueInvalid, "saved review has no presentation or translated labels"));
        }
    } else {
        attach(report);
    }
    Ok(())
}

fn partial_review(report: &Report) -> bool {
    !report.run.coverage_complete || report.decision == Decision::NeedsEvidence
        || report.verification_gaps.iter().any(|gap| gap.blocking)
}

/// One source for CLI output, persisted reports, and both GitHub publishers.
pub fn attach(report: &mut Report) {
    let labels = report.locale.labels();
    let full_parts = render_parts(report, false);
    let full = full_parts.compose(usize::MAX, |_| true);
    let findings_only = report.run.status == "completed" && report.run.target.provider != "local"
        // Keep diagnostic details in the full report, including optional
        // checks that do not affect the coverage of this review.
        && (partial_review(report) || !report.verification_gaps.is_empty());
    let parts = if findings_only { render_parts(report, true) } else { full_parts };
    let summary = parts.compose(58_000, |_| true);
    let finding_prompts: std::collections::BTreeMap<_, _> = report.findings.iter().map(|f| (
        f.id.clone(), format!("{}\n{}:{}\n{}\n{}\n{}", f.title, f.location.path, f.location.start_line, f.reason, f.suggestion, f.verification)
    )).collect();
    let mut fix_parts: Vec<_> = report.findings.iter().filter_map(|f| finding_prompts.get(&f.id).cloned()).collect();
    fix_parts.extend(report.verification_gaps.iter().map(|g| format!("{}: {}", labels.gap, g.reason)));
    report.presentation = Some(Presentation {
        publication_labels: report.locale.publication_labels(),
        version: 1,
        markdown: full,
        github_summary: summary,
        github_summary_parts: (!parts.findings.is_empty()).then_some(parts),
        github_findings: report.findings.iter().map(|f| (f.id.clone(), finding_comment(f, labels, &report.evidence))).collect(),
        finding_prompts,
        fix_prompt: fix_parts.join("\n\n"),
    });
}

fn finding_comment(f: &Finding, labels: &Labels, evidence: &[crate::domain::SourceEvidence]) -> String {
    let login = app_login(&std::env::var("INKSPECT_GITHUB_APP_SLUG").unwrap_or_default());
    let mut body = format!("**{} · {}**\n\n{}\n\n**{}**\n{}",
        severity_label(f.severity), md(&sanitize_text(&f.title, 500)), md(&sanitize_text(&f.reason, 3000)),
        labels.fix, md(&sanitize_text(&f.suggestion, 3000)));
    if let Some(link) = rule_link(f) {
        body.push_str(&format!("\n\n{link}"));
    }
    if let Some(proof) = source_references(f, labels, evidence) { body.push_str(&format!("\n\n{proof}")); }
    let command = format!("`@{login} review again`");
    let footer = format!("\n\n**{}**\n{}\n\n{}", labels.verification,
        md(&sanitize_text(&f.verification, 3000)), fill(&labels.rerun, &[("command", &command)]));
    if let Some(lines) = &f.replacement_lines {
        let source = lines.join("\n");
        let fence = code_fence(&source);
        let last_newline = if lines.is_empty() { "" } else { "\n" };
        let block = format!("\n\n{fence}suggestion\n{source}{last_newline}{fence}");
        if body.len() + block.len() + footer.len() <= 58_000 {
            body.push_str(&block);
        }
    }
    body.push_str(&footer);
    body
}

fn source_references(finding: &Finding, labels: &Labels, evidence: &[crate::domain::SourceEvidence]) -> Option<String> {
    if finding.evidence_ids.is_empty() { return None; }
    let mut sources: Vec<_> = evidence.iter().filter(|e| finding.evidence_ids.contains(&e.id))
        .filter_map(|e| Some((&e.revision, e.location.as_ref()?))).collect();
    sources.sort_by_key(|(r, _)| (*r != &finding.revision, &r.revision_id));
    let mut groups = Vec::new();
    for group in sources.chunk_by(|a, b| a.0 == b.0) {
        let short: String = group[0].0.revision_id.chars().take(12).collect();
        let mut text = fill(&labels.verified, &[("revision", &md(&short))]);
        for (_, loc) in group {
            text.push_str(&format!("\n- {}:{}–{}", md(&loc.path), loc.start_line, loc.end_line));
        }
        groups.push(text);
    }
    (!groups.is_empty()).then(|| groups.join("\n\n"))
}

fn rule_link(finding: &Finding) -> Option<String> {
    let source = finding.rule_source.as_ref()?;
    let mut url = reqwest::Url::parse("https://github.com").ok()?;
    url.path_segments_mut().ok()?.extend([source.owner.as_str(), &source.repo, "blob", &source.revision])
        .extend(source.path.split('/'));
    url.set_fragment(Some(&format!("L{}", source.line)));
    let href = url.as_str().replace('(', "%28").replace(')', "%29");
    Some(format!("[{}:{}]({href})", md(&source.path), source.line))
}

fn app_login(value: &str) -> String {
    let name = value.trim().to_ascii_lowercase();
    if !matches!(name.as_str(), "inkspect-ai-agent" | "inkspectsi") && !name.is_empty() && name.len() <= 100
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        name
    } else {
        "inkspectbot".into()
    }
}

fn report_link(report: &Report) -> String {
    let origin = std::env::var("INKSPECT_APP_ORIGIN").unwrap_or_else(|_| "https://app.inkspect.si".into());
    let mut url = reqwest::Url::parse(&origin).ok().filter(|u| matches!(u.scheme(), "https" | "http") && u.host_str().is_some() && u.username().is_empty() && u.password().is_none())
        .unwrap_or_else(|| reqwest::Url::parse("https://app.inkspect.si").unwrap());
    url.set_path("/dashboard"); url.set_query(None); url.set_fragment(None);
    url.query_pairs_mut().append_pair("view", "reviews").append_pair("repositoryId", &report.run.target.repository_id).append_pair("jobId", &report.run.id);
    // URL encoding alone leaves parentheses meaningful in Markdown links.
    url.to_string().replace('(', "%28").replace(')', "%29")
}

#[cfg(test)]
pub fn markdown(report: &Report) -> String {
    render_parts(report, false).compose(usize::MAX, |_| true)
}

impl GithubSummaryParts {
    /// Keep whole blocks and reserve room for the omission notice and footer.
    pub fn compose(&self, limit: usize, include: impl Fn(&str) -> bool) -> String {
        let blocks: Vec<_> = self.findings.iter().filter(|f| include(&f.id)).collect();
        let size = self.intro.len() + self.outro.len();
        let available = limit.saturating_sub(size + self.heading.len());
        let omitted = blocks.iter().map(|f| f.markdown.len()).sum::<usize>() > available;
        let mut remaining = if omitted { available.saturating_sub(self.omitted.len()) } else { available };
        let mut body = self.intro.clone();
        for (index, block) in blocks.iter().enumerate() {
            if block.markdown.len() > remaining { break; }
            if index == 0 { body.push_str(&self.heading); }
            body.push_str(&block.markdown);
            remaining -= block.markdown.len();
        }
        if omitted { body.push_str(&self.omitted); }
        body.push_str(&self.outro);
        body
    }
}

fn render_parts(report: &Report, findings_only: bool) -> GithubSummaryParts {
    let labels = report.locale.labels();
    let mut b = String::new();
    if report.locale.scope_only() {
        if let Some(scope) = &report.run.exclusions {
            let count = scope.excluded_files;
            let title = if report.summary.trim().is_empty() { ".inkspectignore".into() } else { md(&report.summary) };
            b.push_str(&format!("## {title}\n\n`{}`\n\n🚫 {count}/{count} · `.inkspectignore` @ `{}`\n\n",
                md(&report.run.target.revision_id), md(&scope.ignore.revision.revision_id)));
            for note in &report.run.review_notes {
                b.push_str(&format!("> {}: {}\n\n", md(&note.author), md(&note.body)));
            }
            b.push_str(&format!("[Inkspect]({}) · v{}\n", report_link(report), ENGINE_VERSION));
            return GithubSummaryParts { intro: b, ..Default::default() };
        }
    }

    let partial = partial_review(report);
    let empty_overview = findings_only && report.findings.is_empty();
    let decision = if partial && report.decision == Decision::ReadyForReview {
        Decision::NeedsEvidence
    } else {
        report.decision
    };
    let title = headline(decision, &report.locale);
    let brand = if report.run.target.provider == "github" { "Inkspect · " } else { "" };
    b.push_str(&format!("## {brand}{title}\n\n"));
    b.push_str(&format!("{}: {}\n\n", if report.run.target.provider == "local" {&labels.snapshot} else {&labels.commit}, md(&report.run.target.revision_id)));
    // Verification can retract the original prose. If only the surviving
    // titles remain, show their distribution instead of repeating them above
    // the linked findings. Never synthesize scores or a change description.
    let titles_only = findings_only && !report.findings.is_empty()
        && report.summary.trim() == report.findings.iter().map(|f| f.title.as_str()).collect::<Vec<_>>().join(". ");
    if titles_only {
        let counts = [Severity::Critical, Severity::High, Severity::Medium, Severity::Low]
            .into_iter()
            .filter_map(|severity| {
                let count = report.findings.iter().filter(|f| f.severity == severity).count();
                (count > 0).then(|| format!("{} × {count}", severity_label(severity)))
            })
            .collect::<Vec<_>>();
        b.push_str(&format!("{}\n\n", counts.join(" · ")));
    } else if !findings_only || (report.summary.trim() != title && report.summary.trim() != labels.needs_evidence && report.summary.trim() != labels.none) {
        b.push_str(&summary_text(&report.summary));
        b.push_str("\n\n");
    }

    if !report.run.review_notes.is_empty() {
        b.push_str(&format!("**{}**\n\n", labels.requests));
        for note in &report.run.review_notes {
            b.push_str(&format!("- {}: {}\n", md(&note.author), md(&note.body)));
        }
        b.push('\n');
    }

    if let Some(a) = &report.change_alignment {
        b.push_str(&format!(
            "**{}:** {}. {}\n\n", labels.intent,
            alignment_label(&a.level, labels),
            md(&a.rationale)
        ));
    }

    if let Some(s) = &report.scores {
        b.push_str(&format!("### {}\n\n", labels.scores));
        if partial && report.run.status == "completed" {
            b.push_str(&format!("> {}\n\n", labels.partial_scores));
        }
        b.push_str(&format!("| {} | {} | {} |\n| --- | :---: | --- |\n", labels.area, labels.score, labels.rationale));
        for (name, score) in [(&labels.quality, &s.code_quality), (&labels.security, &s.security)] {
            let area = name.replace(' ', "&nbsp;");
            b.push_str(&format!(
                "| **{area}** | {} | {} |\n",
                score_bar(score.score),
                md(&score.rationale),
            ));
        }
        b.push('\n');
        let prompts = improvement_prompt(&labels.quality, &s.code_quality, &report.locale)
            + &improvement_prompt(&labels.security, &s.security, &report.locale);
        if !prompts.is_empty() {
            if report.locale.english() {
                b.push_str("> [!NOTE]\n");
            }
            for line in prompts.trim_end().lines() {
                b.push_str(if line.is_empty() { ">" } else { "> " });
                b.push_str(line);
                b.push('\n');
            }
            b.push('\n');
        }
    }

    if report.run.status != "completed" || (partial && report.scores.is_none()) {
        b.push_str(&format!("> {}\n\n", labels.incomplete));
    }

    // Behavior diagram (if present), shown directly under its own title as a
    // Mermaid block GitHub renders natively.
    if let Some(diagram) = &report.diagram {
        b.push_str(&format!(
            "### {}\n\n{}\n\n",
            md(&diagram.title),
            fenced("mermaid", &mermaid(diagram)),
        ));
    }

    let mut parts = GithubSummaryParts::default();
    if report.findings.is_empty() {
        if !empty_overview {
            b.push_str(&format!("{}\n\n", labels.none));
        }
    } else {
        parts.heading = format!("### {}\n\n", labels.findings);
        for f in &report.findings {
            let mut b = String::new();
            b.push_str(&format!(
                "#### {} · {}\n\n",
                severity_label(f.severity),
                md(&f.title)
            ));
            b.push_str(&format!(
                "{}: `{}:{}..{}`\n\n", labels.location,
                md(&f.location.path),
                f.location.start_line,
                f.location.end_line
            ));
            if let Some(link) = rule_link(f) {
                b.push_str(&format!("{link}\n\n"));
            }
            b.push_str(&format!("**{}:** {}\n\n", labels.reason, md(&f.reason)));
            if let Some(proof) = source_references(f, labels, &report.evidence) { b.push_str(&format!("{proof}\n\n")); }
            b.push_str(&format!("**{}:** {}\n\n", labels.fix, md(&f.suggestion)));
            b.push_str(&format!("**{}:** {}\n\n", labels.verification, md(&f.verification)));
            parts.findings.push(GithubSummaryFinding { id: f.id.clone(), markdown: b });
        }
    }
    parts.intro = b;
    let mut b = String::new();

    if !findings_only {
        for gap in &report.verification_gaps {
            if gap.blocking && report.summary.contains(&gap.reason) {
                continue;
            }
            b.push_str(&format!("> {}: {}\n\n", labels.gap, md(&gap.reason)));
        }
    }

    // Trusted scope metadata (a count and a commit id), not model text.
    if let Some(e) = report.run.exclusions.as_ref().filter(|e| e.excluded_files > 0) {
        b.push_str(&format!("> {}\n\n", md(&e.localized_note(&report.locale))));
    }

    if !empty_overview {
        for note in &report.presentation_notes {
            b.push_str(&format!("> {}\n\n", md(note)));
        }
    }
    parts.omitted = format!("> {}\n\n", labels.omitted);
    append_report_footer(&mut b, report);
    parts.outro = b;
    parts
}

fn append_report_footer(b: &mut String, report: &Report) {
    let labels = report.locale.labels();
    if report.run.target.provider != "local" {
        b.push_str(&format!("[{}]({})\n\n", labels.full_report, report_link(report)));
    }

    // Footer: our own attribution and site link. No model details, no dashes.
    b.push_str(&format!(
        "---\n\n{}\n", fill(&labels.footer, &[("brand", "[Inkspect](https://inkspect.si)"), ("version", ENGINE_VERSION)]),
    ));
}

/// A 5-point score as filled/empty blocks plus the numeric value.
fn score_bar(score: u8) -> String {
    let n = score.clamp(0, 5) as usize;
    format!("{}{}&nbsp;**{n}/5**", "█".repeat(n), "░".repeat(5 - n))
}

/// For a sub-5 score, a collapsible block holding a ready-to-use prompt that
/// combines the "why" and the concrete improvement, so a user can paste it into
/// their own coding agent with full context. Nothing is emitted for 5/5.
fn improvement_prompt(area: &str, s: &crate::domain::Score, locale: &crate::review_locale::ReviewLocale) -> String {
    if s.score >= 5 || s.to_improve.trim().is_empty() {
        return String::new();
    }
    // The prompt text itself is sanitized (dash-free) and escaped. It is placed
    // in a fenced block so it is easy to copy.
    let labels = locale.labels();
    let name = if locale.english() { area.to_lowercase() } else { area.to_owned() };
    let mut prompt = fill(&labels.improve, &[("area", &name)]);
    prompt.push_str("\n\n");
    if !s.rationale.trim().is_empty() {
        prompt.push_str(&format!("{}: {}\n\n", labels.context, sanitize_text(&s.rationale, usize::MAX)));
    }
    prompt.push_str(&format!("{}: {}", labels.task, sanitize_text(&s.to_improve, 500)));

    format!(
        "<details>\n<summary><strong>{}</strong></summary>\n\n{}\n\n</details>\n\n",
        fill(&labels.improve_title, &[("area", area)]),
        fenced("text", &prompt),
    )
}

/// The headline reflects the review outcome, not who reviews next.
fn headline(d: Decision, locale: &crate::review_locale::ReviewLocale) -> String {
    let labels = locale.labels();
    let (symbol, title) = match d {
        Decision::NeedsChanges => ("⛔", &labels.needs_changes),
        Decision::NeedsEvidence => ("⚠️", &labels.needs_evidence),
        Decision::ReadyForReview => ("✅", &labels.ready),
    };
    locale.outcome_title(symbol, title)
}

fn alignment_label<'a>(level: &str, labels: &'a Labels) -> &'a str {
    match level {
        "aligned" => &labels.aligned,
        "partial" => &labels.partial,
        "diverging" => &labels.diverging,
        _ => &labels.unclear,
    }
}

pub(crate) fn severity_label(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "P0",
        Severity::High => "P1",
        Severity::Medium => "P2",
        Severity::Low => "P3",
    }
}

/// Keep short inline identifiers readable. All other model Markdown,
/// including unmatched delimiters, follows the normal escaping rules.
fn summary_text(text: &str) -> String {
    if !text.contains('`') || text.contains("``") || text.matches('`').count() % 2 != 0 {
        return md(text);
    }
    let mut output = String::new();
    for (i, part) in text.split('`').enumerate() {
        if i % 2 == 1 {
            if part.len() > 100 || !part.chars().any(|c| c.is_ascii_alphanumeric())
                || !part.chars().all(|c| c.is_ascii_alphanumeric() || "_.$()-".contains(c))
            {
                return md(text);
            }
            output.push('`');
            output.push_str(part);
            output.push('`');
        } else {
            if part.starts_with(char::is_whitespace) && !output.is_empty() {
                output.push(' ');
            }
            output.push_str(&md(part));
            if part.ends_with(char::is_whitespace) && !output.ends_with(' ') {
                output.push(' ');
            }
        }
    }
    output.trim().to_string()
}

/// Escape Markdown control characters, strip separator dashes (product style:
/// no dash characters in output), and collapse to a single line.
fn md(text: &str) -> String {
    // sanitize_text replaces em/en dashes and spaced hyphens with ; or ,.
    let dashless = sanitize_text(text, usize::MAX);
    let one_line: String = dashless.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::with_capacity(one_line.len());
    for c in one_line.chars() {
        match c {
            '\\' | '`' | '*' | '_' | '[' | ']' | '|' | '#' | '!' => {
                out.push('\\');
                out.push(c);
            }
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '@' => out.push_str("@\u{200b}"),
            _ => out.push(c),
        }
    }
    out
}

/// Build a fenced code block whose fence is longer than any backtick run in the
/// content, so content can never terminate the block early.
fn fenced(language: &str, text: &str) -> String {
    let fence = code_fence(text);
    format!("{fence}{language}\n{}\n{fence}", text.trim_end_matches('\n'))
}

fn code_fence(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::*;

    #[test]
    fn fence_grows_past_inner_backticks() {
        let out = fenced("mermaid", "a ``` b");
        assert!(out.starts_with("````mermaid"));
    }

    fn sample_report() -> Report {
        Report {
            locale: Default::default(), presentation: None, resolved_findings: Vec::new(),
            schema_version: "1".into(),
            run: ReviewRun {
                id: "J-1".into(),
                status: "completed".into(),
                freshness: "current".into(),
                coverage_complete: true,
                target: SourceRevision::default(),
                base: SourceRevision::default(),
                model: ModelSelection { provider: "bedrock".into(), model_id: "m".into() },
                exclusions: None,
                review_notes: Vec::new(),
            },
            summary: "A change that does X and Y.".into(),
            decision: Decision::ReadyForReview,
            change_alignment: Some(ChangeAlignment {
                level: "aligned".into(),
                rationale: "Matches the PR goal.".into(),
            }),
            scores: Some(Scores {
                code_quality: Score {
                    score: 4,
                    rationale: "Tests do not cover the new path.".into(),
                    to_improve: "Add an integration test for the new path.".into(),
                },
                security: Score {
                    score: 5,
                    rationale: "No new external input.".into(),
                    to_improve: String::new(),
                },
            }),
            findings: Vec::new(),
            evidence: Vec::new(),
            verification_gaps: Vec::new(),
            diagram: None,
            presentation_notes: Vec::new(),
        }
    }

    #[test]
    fn before_and_after_evidence_have_distinct_revision_labels() {
        let job: crate::config::ReviewJob = serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        let mut report = sample_report();
        let mut finding = Finding {
            continuation: None, evidence_terms: vec![], suggestion_location: None, replacement_lines: None, id: "F-1".into(),
            title: "Changed call".into(), severity: Severity::Medium,
            reason: "Receiver lost.".into(), suggestion: "Preserve receiver.".into(),
            verification: "Check call.".into(), advisory: None, rule_source: None,
            revision: job.target_revision(),
            location: Location { path: "new.js".into(), start_line: 1, end_line: 1 },
            evidence_ids: vec![],
        };
        let mut base = finding.revision.clone();
        base.revision_id = job.base_sha.clone();
        let mut old = finding.location.clone();
        old.path = "old.js".into();
        report.evidence = vec![
            SourceEvidence::from_location(&job, &base, old),
            SourceEvidence::from_location(&job, &finding.revision, finding.location.clone()),
        ];
        finding.evidence_ids = report.evidence.iter().map(|e| e.id.clone()).collect();
        report.findings.push(finding);
        attach(&mut report);
        let rendered = report.presentation.unwrap();
        for text in [&rendered.markdown, &rendered.github_findings[&report.findings[0].id]] {
            let (head, base) = text.split_once("Verified in 000000000000.").unwrap();
            assert!(head.contains("Verified in 111111111111.") && !head.contains("old.js"));
            assert!(base.contains("old.js"));
        }
    }

    #[test]
    fn score_table_keeps_labels_and_ratings_together() {
        let mut report = sample_report();
        report.scores.as_mut().unwrap().code_quality.rationale = "Check A | B\non retry.".into();
        assert!(markdown(&report).contains(concat!(
            "### Scores\n\n",
            "| Area | Score | Rationale |\n",
            "| --- | :---: | --- |\n",
            "| **Code&nbsp;quality** | ████░&nbsp;**4/5** | Check A \\| B on retry. |\n",
            "| **Security** | █████&nbsp;**5/5** | No new external input. |\n\n",
            "> [!NOTE]\n> <details>",
        )));
    }

    #[test]
    fn sub_five_score_emits_collapsible_ai_prompt_with_context_and_task() {
        let md = markdown(&sample_report());
        assert!(md.contains("> <summary><strong>AI prompt to reach 5/5 on Code quality</strong></summary>"));
        // The prompt carries BOTH the why (context) and the improvement (task).
        assert!(md.contains("Context: Tests do not cover the new path."));
        assert!(md.contains("Task: Add an integration test for the new path."));
        // Security is 5/5, so it gets no prompt block.
        assert!(!md.contains("AI prompt to reach 5/5 on Security"));
    }

    #[test]
    fn both_prompts_share_a_note_and_perfect_scores_hide_it() {
        let mut report = sample_report();
        let scores = report.scores.as_mut().unwrap();
        scores.security.score = 3;
        scores.security.to_improve = "Add the missing check.".into();
        let body = markdown(&report);
        assert_eq!(body.matches("> [!NOTE]").count(), 1);
        assert_eq!(body.matches("> <details>").count(), 2);
        assert!(body.contains("> </details>\n>\n> <details>"));
        assert_eq!(body.matches("> ```text").count(), 2);

        let scores = report.scores.as_mut().unwrap();
        scores.code_quality.score = 5;
        scores.security.score = 5;
        assert!(!markdown(&report).contains("> [!NOTE]"));
    }

    #[test]
    fn footer_has_site_and_version_no_model_no_dash() {
        let md = markdown(&sample_report());
        assert!(md.contains("Reviewed by [Inkspect](https://inkspect.si)"));
        assert!(md.contains("engine v"));
        assert!(!md.contains('\u{2014}')); // no em dash
        assert!(!md.to_lowercase().contains("model:"));
    }

    #[test]
    fn follow_up_uses_a_valid_explicit_app_mention() {
        assert_eq!(app_login(" Custom-Bot "), "custom-bot");
        for value in ["", " Inkspect-AI-Agent ", " InkspectSI ", "inkspectbot", "@everyone", "bad`slug", "bot\ncommand", "/bot"] {
            assert_eq!(app_login(value), "inkspectbot");
        }
    }

    #[test]
    fn one_presentation_contains_scores_diagram_and_safe_inline_comments() {
        let mut report = sample_report();
        report.summary = "<script>@everyone **fake**".into();
        report.run.review_notes.push(crate::config::ReviewNote { author: "@someone".into(), body: "Focus on validation".into() });
        report.diagram = Some(Diagram { direction: Default::default(), title: "Flow".into(), view: "current".into(), evidence_ids: vec![],
            nodes: vec![DiagramNode { id: "injected-id".into(), decision: true, label: "a\"] --> evil[\"b".into(), issue: false, evidence_ids: vec![] }], edges: vec![] });
        report.findings.push(Finding { continuation: None, evidence_terms: vec![], suggestion_location: None, replacement_lines: None, id: "F-1".into(), title: "<b>@user</b>".into(), severity: Severity::Medium,
            reason: "A bug".into(), suggestion: "Fix it".into(), verification: "Check it".into(), advisory: None, rule_source: None,
            revision: SourceRevision::default(), location: Location { path: "math.ts".into(), start_line: 3, end_line: 3 }, evidence_ids: vec![] });
        attach(&mut report);
        let p = report.presentation.as_ref().unwrap();
        assert_eq!(p.markdown, markdown(&report));
        assert_eq!(p.github_summary, p.markdown);
        assert!(p.markdown.contains("### Scores") && p.markdown.contains("```mermaid"));
        assert!(p.github_summary.contains("flowchart TD\n"));
        assert!(p.github_summary.contains("n0{\"") && p.github_summary.contains("}:::decision"));
        assert!(p.markdown.contains("Focus on validation"));
        assert!(!p.markdown.contains("<script>") && !p.markdown.contains("@everyone"));
        assert!(!p.markdown.contains("injected-id") && !p.markdown.contains("--> evil"));
        assert_eq!(p.github_findings["F-1"], finding_comment(&report.findings[0], report.locale.labels(), &report.evidence));
        assert!(!p.github_findings["F-1"].contains("@user"));
        assert!(p.github_findings["F-1"].contains(" review again`"));
        assert!(!p.github_findings["F-1"].contains("Reply “fixed”"));
        assert_eq!(p.fix_prompt, p.finding_prompts["F-1"]);
    }

    #[test]
    fn saved_direction_and_node_roles_reach_github() {
        let mut report = sample_report();
        let legacy = serde_json::json!({"title":"Gate","view":"current","nodes":[
            {"id":"check","label":"Ready?","decision":true},
            {"id":"wait","label":"Wait","issue":true},
            {"id":"run","label":"Run"}],
            "edges":[{"from":"check","to":"wait","label":"No"},{"from":"check","to":"run","label":"Yes"}]});
        report.diagram = Some(serde_json::from_value(legacy).unwrap());
        attach_with_direction(&mut report, DiagramDirection::LeftToRight);
        let recovered: Report = serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
        let body = markdown(&recovered);
        assert_eq!(body, report.presentation.unwrap().github_summary);
        for fragment in ["flowchart LR", "n0{\"Ready?\"}:::decision", "n1[\"Wait\"]:::issue",
                         "n2[\"Run\"]", "classDef decision", "classDef issue", "n0 -->|\"Yes\"| n2"] {
            assert!(body.contains(fragment), "{fragment}");
        }
    }

    #[test]
    fn model_labels_reach_saved_reports_and_inline_comments() {
        let mut report = sample_report();
        let mut labels: serde_json::Value = serde_json::from_str(crate::review_locale::ENGLISH_CATALOG).unwrap();
        for (key, text) in [
            ("needs_changes", "Değişiklik gerekiyor"), ("intent", "PR amacıyla uyumu"),
            ("scores", "Puanlar"), ("quality", "Kod kalitesi"), ("context", "Bağlam"),
            ("partial_scores", "Puanlar yalnızca incelenen değişiklikleri kapsar."),
            ("task", "Görev"), ("incomplete", "İnceleme kapsamı eksik"), ("findings", "Bulgular"),
            ("location", "Konum"), ("fix", "Düzeltme önerisi"), ("verification", "Doğrulama"),
            ("full_report", "Raporun tamamını aç"), ("footer", "İnceleyen: {brand} · {version}"),
            ("rerun", "Otomatik inceleme için {command} yazın."), ("continued", "Süren bulgular"),
            ("check_blocking", "Engelleyici bulgular"),
        ] {
            labels[key] = text.into();
        }
        let response: crate::review_locale::RawLocale = serde_json::from_value(
            serde_json::json!({"language":"tr-TR", "labels": labels})
        ).unwrap();
        report.locale = response.into_review_locale().unwrap();
        report.summary = "Oturum süresi kontrol edildi.".into();
        report.change_alignment.as_mut().unwrap().rationale = "Amaçla uyumlu.".into();
        let scores = report.scores.as_mut().unwrap();
        scores.code_quality.rationale = "Süre aşımı denenmemiş.".into();
        scores.code_quality.to_improve = "Süre aşımı testi ekleyin.".into();
        scores.security.rationale = "Ek girdi yok.".into();
        report.decision = Decision::NeedsChanges;
        report.run.coverage_complete = false;
        report.findings.push(Finding {
            continuation: None, evidence_terms: vec![],
            id: "F-1".into(), title: "Eksik kontrol".into(), severity: Severity::High,
            reason: "Süre kontrol edilmiyor.".into(), suggestion: "Süreyi kontrol edin.".into(),
            verification: "Süresi dolan oturumu deneyin.".into(), suggestion_location: None, replacement_lines: Some(vec!["checkExpiry();".into()]),
            location: Location { path: "session.ts".into(), start_line: 2, end_line: 2 },
            revision: Default::default(), evidence_ids: vec![], advisory: None, rule_source: None,
        });
        attach(&mut report);
        let stored: Report = serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
        let presentation = stored.presentation.as_ref().unwrap();
        assert!(markdown(&stored).contains("Puanlar yalnızca incelenen değişiklikleri kapsar."));
        assert!(presentation.github_summary.contains("Puanlar yalnızca incelenen değişiklikleri kapsar."));
        assert!(!presentation.github_summary.contains("İnceleme kapsamı eksik"));
        let body = &presentation.github_summary;
        for label in ["## ⛔ Değişiklik gerekiyor", "PR amacıyla uyumu", "### Puanlar", "Kod&nbsp;kalitesi",
                      "Bağlam:", "Görev:", "### Bulgular", "Konum:",
                      "**Düzeltme önerisi:**", "**Doğrulama:**", "Raporun tamamını", "İnceleyen:"] {
            assert!(body.contains(label), "{label}");
        }
        let inline = &presentation.github_findings["F-1"];
        assert!(inline.contains("**Düzeltme önerisi**") && inline.contains("**Doğrulama**"));
        assert!(inline.contains("Otomatik inceleme") && inline.contains(" review again`"));
        assert!(inline.contains("```suggestion\ncheckExpiry();\n```"));
        assert!(!presentation.publication_labels.contains_key("check_incomplete"));
        assert!(!presentation.publication_labels.contains_key("incomplete"));
        assert_eq!(presentation.publication_labels["continued"], "Süren bulgular");
        assert_eq!(presentation.publication_labels["check_blocking"], "⛔ Engelleyici bulgular");
        let mut legacy = serde_json::to_value(&stored).unwrap();
        legacy["locale"].as_object_mut().unwrap().remove("labels");
        let mut legacy: Report = serde_json::from_value(legacy).unwrap();
        attach_saved(&mut legacy).unwrap();
        assert_eq!(legacy.presentation.as_ref().unwrap().github_summary, *body);
        legacy.presentation = None;
        assert!(attach_saved(&mut legacy).is_err());
        for label in ["Suggested fix", "Verification", "Reviewed by", "[!NOTE]", "View the full report"] {
            assert!(!body.contains(label) && !inline.contains(label), "{label}");
        }
    }

    #[test]
    fn excluded_auto_language_result_needs_only_the_title_revision_and_policy_count() {
        let mut report = sample_report();
        report.summary = "Belge güncellemesi".into();
        report.locale = crate::review_locale::ReviewLocale::no_linguistic_content();
        report.run.exclusions = Some(ReviewExclusions {
            excluded_files: 3,
            ignore: IgnoreSnapshot { revision: Default::default(), digest: "sha256:test".into() },
        });
        attach(&mut report);
        let body = &report.presentation.as_ref().unwrap().github_summary;
        assert!(body.starts_with("## Belge güncellemesi") && body.contains("3/3") && body.contains(".inkspectignore"));
        assert!(!body.contains("No findings") && !body.contains("Reviewed by"));
        assert_eq!(report.locale.publication_labels()["check_clean"], "∅");
    }

    #[test]
    fn partial_github_report_leads_with_the_summary_and_lists_findings_once() {
        let mut report = sample_report();
        report.run.target.provider = "github".into();
        report.decision = Decision::NeedsEvidence;
        report.run.coverage_complete = false;
        report.findings.push(Finding {
            continuation: None, evidence_terms: vec![], suggestion_location: None, replacement_lines: None, id: "F-1".into(),
            title: "Duplicated limit".into(), severity: Severity::Low,
            reason: "Limits must stay in sync.".into(), suggestion: "Share one constant.".into(),
            verification: "Check both limits.".into(), advisory: None, rule_source: None,
            revision: report.run.target.clone(),
            location: Location { path: "limits.rs".into(), start_line: 1, end_line: 1 },
            evidence_ids: vec![],
        });
        report.diagram = Some(serde_json::from_value(serde_json::json!({
            "title":"Limit flow","view":"current","nodes":[{"id":"a","label":"Apply"}],"edges":[]
        })).unwrap());
        attach(&mut report);
        let body = &report.presentation.as_ref().unwrap().github_summary;
        assert!(body.starts_with("## Inkspect · Needs verification\n"));
        let mut tail = body.as_str();
        for part in ["A change that does X and Y.", "### Scores", "4/5", "```mermaid", "### Findings", "#### P3"] {
            tail = tail.split_once(part).unwrap_or_else(|| panic!("missing {part}")).1;
        }
        report.summary = report.findings[0].title.clone();
        report.scores = None;
        report.diagram = None;
        report.change_alignment = None;
        attach(&mut report);
        let p = report.presentation.unwrap();
        assert!(p.github_summary.starts_with("## Inkspect · Needs verification\n"));
        assert!(p.github_summary.contains("P3 × 1"));
        assert!(p.github_summary.contains(&report.locale.labels().incomplete));
        assert!(!p.github_summary.contains("### Scores"));
        assert_eq!(p.github_summary.matches("Duplicated limit").count(), 1);
        assert!(p.markdown.contains("Needs verification"));
    }

    #[test]
    fn github_heading_always_reports_the_outcome_including_partial_coverage() {
        let mut report = sample_report();
        report.run.target.provider = "github".into();
        for (decision, complete, expected) in [
            (Decision::ReadyForReview, true, "No blocking issues found"),
            (Decision::ReadyForReview, false, "Needs verification"),
            (Decision::NeedsEvidence, true, "Needs verification"),
            (Decision::NeedsChanges, true, "Changes requested"),
            (Decision::NeedsChanges, false, "Changes requested"),
        ] {
            report.decision = decision;
            report.run.coverage_complete = complete;
            attach(&mut report);
            let presentation = report.presentation.as_ref().unwrap();
            for body in [&presentation.github_summary, &presentation.markdown] {
                assert!(body.starts_with(&format!("## Inkspect · {expected}\n")));
                assert!(!body.contains("## Review summary"));
            }
        }
    }

    #[test]
    fn complete_review_without_gaps_keeps_the_clean_headline() {
        let mut report = sample_report();
        report.run.target.provider = "github".into();
        let scores = report.scores.as_mut().unwrap();
        scores.code_quality = scores.security.clone();
        attach(&mut report);
        let p = report.presentation.as_ref().unwrap();
        assert!(p.github_summary.starts_with("## Inkspect · No blocking issues found\n"));
        assert_eq!(p.github_summary.matches("5/5").count(), 2);
        assert!(!p.github_summary.contains(&report.locale.labels().partial_scores));
    }

    #[test]
    fn optional_gap_does_not_label_a_completed_review_as_partial() {
        let mut report = sample_report();
        report.run.target.provider = "github".into();
        report.summary = "Pause on `playing` after `play()`.".into();
        report.verification_gaps.push(VerificationGap {
            reason: "Unverified timing assumption".into(), blocking: false,
        });
        attach(&mut report);
        let p = report.presentation.as_ref().unwrap();
        let labels = report.locale.labels();
        assert!(p.github_summary.starts_with("## Inkspect · No blocking issues found\n"));
        assert!(p.github_summary.contains(&report.summary));
        assert!(!p.github_summary.contains("Unverified timing assumption"));
        assert!(p.markdown.contains("Unverified timing assumption"));
        for text in [&p.github_summary, &p.markdown] {
            assert!(!text.contains(&labels.partial_scores));
            assert!(!text.contains(&labels.incomplete));
        }
        report.verification_gaps[0].blocking = true;
        attach(&mut report);
        assert!(report.presentation.as_ref().unwrap().github_summary.contains(&report.locale.labels().partial_scores));
    }

    #[test]
    fn summary_escapes_non_identifier_markdown_and_mentions() {
        for unsafe_text in ["`unclosed", "```code```", "`<tag>`", "`@user`", "`[link](url)`"] {
            assert_eq!(summary_text(unsafe_text), md(unsafe_text));
        }
        assert_eq!(summary_text("Use `server-bundle` with `node-handlers`."), "Use `server-bundle` with `node-handlers`.");
        assert_eq!(summary_text("@user `a_b` <tag>"), "@\u{200b}user `a_b` &lt;tag&gt;");
    }

    #[test]
    fn partial_review_labels_scores_but_keeps_gap_details_in_the_full_report() {
        let mut report = sample_report();
        report.run.target.provider = "github".into();
        report.run.coverage_complete = false;
        report.decision = Decision::NeedsEvidence;
        report.summary = "Needs verification".into();
        report.diagram = Some(serde_json::from_value(serde_json::json!({
            "title":"Request flow", "view":"current", "nodes":[{"id":"run","label":"Run"}], "edges":[]
        })).unwrap());
        report.verification_gaps.push(crate::domain::VerificationGap {
            reason: "Needs verification · examples/Dockerfile:12".into(), blocking: true,
        });
        attach(&mut report);
        let p = report.presentation.as_ref().unwrap();
        let labels = report.locale.labels();
        assert!(p.github_summary.starts_with("## Inkspect · Needs verification\n"));
        assert!(!p.github_summary.contains(&labels.ready));
        assert!(!p.github_summary.contains(&labels.none));
        for section in ["Matches the PR goal.", "Tests do not cover the new path.", "No new external input.", "### Request flow", "```mermaid"] {
            assert!(p.github_summary.contains(section), "{section}");
        }
        assert!(!p.github_summary.contains(&labels.incomplete));
        for body in [&p.github_summary, &p.markdown] {
            assert!(body.contains(&format!("### Scores\n\n> {}\n\n| Area", labels.partial_scores)));
            assert_eq!(body.matches(&labels.partial_scores).count(), 1);
        }
        assert!(p.github_summary.contains(&labels.full_report));
        assert_eq!(p.github_summary.matches("Needs verification").count(), 1);
        assert!(!p.github_summary.contains("examples/Dockerfile:12"));
        assert!(p.markdown.contains("examples/Dockerfile:12"));
        assert!(!report.run.coverage_complete);
    }

    #[test]
    fn oversized_summary_preserves_full_report_and_never_claims_no_findings() {
        let mut report = sample_report();
        report.findings.push(Finding { continuation: None, evidence_terms: vec![], suggestion_location: None, replacement_lines: None, id: "F-large".into(), title: "Large finding".into(), severity: Severity::Medium,
            reason: "界".repeat(30_000), suggestion: "Fix".into(), verification: "Test".into(), advisory: None, rule_source: None,
            revision: SourceRevision::default(), location: Location { path: "math.ts".into(), start_line: 1, end_line: 1 }, evidence_ids: vec![] });
        attach(&mut report);
        let p = report.presentation.unwrap();
        let parts = p.github_summary_parts.as_ref().unwrap();
        assert_eq!(parts.findings[0].id, "F-large");
        assert!(parts.findings[0].markdown.contains("Large finding"));
        let inline = parts.compose(58_000, |_| false);
        assert!(!inline.contains("omits findings") && !inline.contains("### Findings"));
        assert!(p.markdown.len() > 58_000);
        assert!(p.github_summary.len() <= 58_000);
        assert!(p.github_summary.contains("omits findings"));
        assert!(!p.github_summary.contains("No findings on the changed lines"));
        assert!(p.github_findings["F-large"].len() <= 58_000);
    }
}
