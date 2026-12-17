//! Optional follow-up review of connected changes in one pinned diff.
use crate::{
    config::HostConfig,
    domain::{Decision, Finding, Report, Severity},
    git::ChangedFile,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;
mod links;
pub(crate) mod partition;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenRates {
    pub input: u64,
    pub output: u64,
    pub read: u64,
    pub write: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pricing {
    pub model: String,
    pub standard: TokenRates,
    pub long_after: u64,
    pub long: TokenRates,
}

impl Pricing {
    pub(crate) fn cost(&self, input: u64, output: u64, read: u64, write: u64) -> Option<u128> {
        let rates = if input > self.long_after { &self.long } else { &self.standard };
        let uncached = input.checked_sub(read)?.checked_sub(write)?;
        [(uncached, rates.input), (output, rates.output), (read, rates.read), (write, rates.write)]
            .into_iter()
            .try_fold(0u128, |total, (tokens, rate)| total.checked_add(u128::from(tokens) * u128::from(rate)))
    }
}

pub fn can_start(spend: Option<u128>, threshold: u64) -> bool {
    spend.is_some_and(|amount| amount < u128::from(threshold))
}

// Pair receipts by ID. An uncertain call cannot authorize an additional pass.
pub fn spent(host: &HostConfig, model: &str) -> Option<u128> {
    let path = std::env::var_os("INKSPECT_USAGE_FILE")?;
    let file = std::fs::File::open(path).ok()?;
    measured(std::io::BufReader::new(file), host, model)
}

fn measured(reader: impl BufRead, host: &HostConfig, model: &str) -> Option<u128> {
    let mut pending = HashSet::new();
    let mut seen = HashSet::new();
    let mut total = 0u128;
    for line in reader.lines() {
        let v: Value = serde_json::from_str(&line.ok()?).ok()?;
        match v["kind"].as_str()? {
            "model.started" => {
                let id = v["id"].as_u64()?;
                if !seen.insert(id) {
                    return None;
                }
                pending.insert(id);
            }
            "model.usage" | "model.input_rejected" => {
                if !pending.remove(&v["id"].as_u64()?) {
                    return None;
                }
                if v["kind"] == "model.input_rejected" {
                    continue;
                }
                let input = v["input_tokens"].as_u64()?;
                let output = v["output_tokens"].as_u64()?;
                let pricing = match v["measurement_source"].as_str() {
                    Some("bedrock_responses") => Some(host.agentic_verifier.as_ref()?
                        .pricing_for(v["request_id"].as_str())),
                    Some("bedrock_converse") => host.focus_pricing.as_ref().filter(|p| p.model == model),
                    _ => None,
                };
                if let Some(pricing) = pricing {
                    let read = v["cached_input_tokens"].as_u64()?;
                    let write = v["cache_write_input_tokens"].as_u64()?;
                    total = total.checked_add(pricing.cost(input, output, read, write)?)?;
                } else {
                    if host.model_id != model
                        || host.input_nano_usd == 0
                        || host.output_nano_usd == 0
                    {
                        return None;
                    }
                    total += u128::from(input) * u128::from(host.input_nano_usd)
                        + u128::from(output) * u128::from(host.output_nano_usd);
                }
            }
            _ => {}
        }
    }
    (!seen.is_empty() && pending.is_empty()).then_some(total)
}

pub(crate) fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| word.len() >= 4 && word.chars().any(char::is_alphabetic))
}

/// Keep the revision graph stable while the report and primary coverage evolve.
pub struct Planner<'a> {
    files: &'a [ChangedFile],
    available: BTreeSet<usize>,
    edges: Vec<BTreeMap<usize, usize>>,
    links: Vec<links::Link>,
}

pub struct Focus {
    pub primary: Vec<usize>,
    pub lead: Option<usize>,
    pub evidence: Option<serde_json::Value>,
}

impl<'a> Planner<'a> {
    pub fn new(files: &'a [ChangedFile]) -> Self {
        let mut postings: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut available = BTreeSet::new();
        for (i, file) in files.iter().enumerate() {
            if file.unknown
                || file.path.is_empty()
                || file.hunk_text.is_empty()
                || !file.edits.iter().any(|e| e.target_lines > 0)
            {
                continue;
            }
            available.insert(i);
            let words: HashSet<_> = file
                .hunk_text
                .lines()
                .filter(|l| !l.starts_with("---") && !l.starts_with("+++") && !l.starts_with("@@"))
                .flat_map(identifiers)
                .collect();
            for word in words {
                postings.entry(word).or_default().push(i);
            }
        }
        let mut edges = vec![BTreeMap::<usize, usize>::new(); files.len()];
        let threshold = (available.len() / 3).clamp(2, 16);
        postings.retain(|_, sites| (2..=threshold).contains(&sites.len()));
        for (word, sites) in &postings {
            for &a in sites {
                for &b in sites {
                    if a != b {
                        *edges[a].entry(b).or_default() += word.len().min(32) * 16 / sites.len();
                    }
                }
            }
        }
        for (i, peers) in edges.iter_mut().enumerate() {
            let path = Path::new(&files[i].path);
            for (&j, score) in peers.iter_mut() {
                let other = Path::new(&files[j].path);
                if path.parent() == other.parent() && path.extension() == other.extension() {
                    *score *= 2;
                }
            }
        }
        let links = links::collect(files, &available);
        Self {
            files,
            available,
            edges,
            links,
        }
    }

    pub fn finish(&mut self, primary: &[usize]) {
        for id in primary {
            self.available.remove(id);
        }
    }

    /// A migration or client entry point can have consumers outside the diff.
    /// Group related remaining files only when each has implementation evidence.
    pub fn next_supported(&self, paths: &HashSet<&str>) -> Option<Focus> {
        let &seed = self.available.iter().find(|&&i| paths.contains(self.files[i].path.as_str()))?;
        let mut primary = self.neighbors(seed, &BTreeSet::new());
        primary.retain(|&i| paths.contains(self.files[i].path.as_str()));
        Some(Focus { primary, lead: None, evidence: None })
    }

    /// Preview pending questions without claiming coverage. The caller commits
    /// only the primary files actually reviewed after a successful response.
    pub fn following(
        &mut self,
        first: &Focus,
        findings: &[Finding],
        baseline: usize,
        supported: &HashSet<&str>,
    ) -> Vec<Focus> {
        let saved = self.available.clone();
        self.finish(&first.primary);
        let mut proposals = Vec::new();
        while proposals.len() < 6 {
            let Some(focus) = self
                .next(findings, baseline)
                .or_else(|| self.next_supported(supported))
            else {
                break;
            };
            self.finish(&focus.primary);
            proposals.push(focus);
        }
        self.available = saved;
        proposals
    }

    fn neighbors(&self, seed: usize, reserved: &BTreeSet<usize>) -> Vec<usize> {
        let mut peers: Vec<_> = self.edges[seed]
            .iter()
            .filter(|(peer, score)| {
                self.available.contains(peer) && !reserved.contains(peer) && **score >= 16
            })
            .collect();
        peers.sort_by_key(|(&j, &score)| (std::cmp::Reverse(score), &self.files[j].path));
        let mut group = vec![seed];
        if let Some((_, best)) = peers.first() {
            let minimum = **best / 20;
            group.extend(
                peers
                    .iter()
                    .take(9)
                    .take_while(|(_, score)| **score >= minimum)
                    .map(|(&j, _)| j),
            );
        }
        group
    }

    pub fn next(&self, findings: &[Finding], baseline: usize) -> Option<Focus> {
        let seeds: Vec<_> = findings
            .iter()
            .take(baseline)
            .enumerate()
            .filter_map(|(lead, f)| {
                let &seed = self
                    .available
                    .iter()
                    .find(|&&i| self.files[i].path == f.location.path)?;
                Some((f.severity, lead, seed))
            })
            .collect();
        if let Some(&(_, lead, seed)) = seeds.iter().min() {
            let reserved = seeds.iter().map(|&(_, _, id)| id).collect();
            return Some(Focus {
                primary: self.neighbors(seed, &reserved),
                lead: Some(lead),
                evidence: None,
            });
        }

        // Among unused primary files only consider an actual call/definition
        // or explicit source-file reference touching a finding's changed lines.
        let mut best = None;
        for (lead, f) in findings.iter().enumerate() {
            let loc = &f.location;
            for link in &self.links {
                let in_range = |n| (loc.start_line..=loc.end_line).contains(&n);
                let peer = if self.files[link.caller].path == loc.path && in_range(link.line) {
                    link.target
                } else if self.files[link.target].path == loc.path
                    && link.declaration.is_some_and(in_range)
                {
                    link.caller
                } else {
                    continue;
                };
                if !self.available.contains(&peer) {
                    continue;
                }
                let rank = (
                    f.severity,
                    link.declaration.is_none(),
                    lead,
                    &self.files[peer].path,
                    link.line,
                );
                if best.as_ref().is_none_or(|(r, _, _, _)| rank < *r) {
                    best = Some((rank, peer, lead, link));
                }
            }
        }
        let (primary, lead, link) = if let Some((_, peer, lead, link)) = best {
            (vec![peer], Some(lead), link)
        } else if findings.is_empty() {
            let link = self.links.iter().find(|l| {
                self.available.contains(&l.caller) && self.available.contains(&l.target)
            })?;
            (vec![link.caller, link.target], None, link)
        } else {
            return None;
        };
        let evidence = serde_json::json!({"caller":self.files[link.caller].path,"line":link.line,
            "target":self.files[link.target].path,"declaration_line":link.declaration,"reference":link.symbol});
        Some(Focus {
            primary,
            lead,
            evidence: Some(evidence),
        })
    }
}

/// Resolve literal file references in target-side diff lines against this
/// review's eligible changed files. An ambiguous basename is not evidence.
pub fn referenced_files<'a>(all: &'a [ChangedFile], group: &[ChangedFile]) -> Vec<&'a ChangedFile> {
    let mut by_name: HashMap<&str, Vec<&ChangedFile>> = HashMap::new();
    for file in all {
        let path = Path::new(&file.path);
        if file.unknown
            || path.extension().is_none()
            || file.hunk_text.is_empty()
            || !file.edits.iter().any(|e| e.target_lines > 0)
        {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|v| v.to_str()) {
            by_name.entry(name).or_default().push(file);
        }
    }
    let in_group: HashSet<_> = group.iter().map(|f| f.path.as_str()).collect();
    let mut referenced = BTreeMap::new();
    for file in group {
        for line in file
            .hunk_text
            .lines()
            .filter(|l| !l.starts_with("+++ ") && (l.starts_with('+') || l.starts_with(' ')))
        {
            for word in line[1..].split(|c: char| !c.is_alphanumeric() && !"_./-".contains(c)) {
                let reference = word.strip_prefix("./").unwrap_or(word);
                let name = reference.rsplit('/').next().unwrap_or("");
                let Some(candidates) = by_name.get(name) else {
                    continue;
                };
                let mut matches = candidates
                    .iter()
                    .copied()
                    .filter(|f| Path::new(&f.path).ends_with(reference));
                if let Some(target) = matches.next() {
                    if matches.next().is_none() && !in_group.contains(target.path.as_str()) {
                        referenced.insert(target.path.as_str(), target);
                    }
                }
            }
        }
    }
    referenced.into_values().collect()
}

/// Preserve the complete main findings and only append additional changed-line findings.
pub fn merge(report: &mut Report, part: Report) -> usize {
    let before = report.findings.len();
    for f in part.findings {
        let repeated = report.findings.iter().any(|old| {
            old.id == f.id
                || (old.location.path == f.location.path
                    && old.location.start_line <= f.location.end_line
                    && f.location.start_line <= old.location.end_line
                    && (old.title.eq_ignore_ascii_case(&f.title) || old.reason == f.reason))
        });
        if repeated {
            continue;
        }
        report.resolved_findings.retain(|r| {
            r.path != f.location.path
                || r.line < f.location.start_line
                || r.line > f.location.end_line
        });
        if f.severity != Severity::Low {
            report.decision = Decision::NeedsChanges;
        }
        report.findings.push(f);
    }
    let added = report.findings.len() - before;
    if added > 0 {
        if before == 0 {
            report.summary = crate::review::sanitize_text(&part.summary, 4000);
        }
        if let (Some(original), Some(focused)) = (&mut report.scores, part.scores) {
            if focused.security.score < original.security.score {
                original.security = focused.security;
            }
            if focused.code_quality.score < original.code_quality.score {
                original.code_quality = focused.code_quality;
            }
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::LineEdit;
    use serde_json::json;

    fn file(path: &str, code: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            base_path: path.into(),
            kind: "modified".into(),
            unknown: false,
            edits: vec![LineEdit {
                base_start: 1,
                base_lines: 1,
                target_start: 1,
                target_lines: 1,
            }],
            hunk_text: format!("@@ -1 +1 @@\n+{code}"),
            excerpt: String::new(),
        }
    }

    #[test]
    fn preview_does_not_consume_deferred_questions() {
        let files = ["alpha.py", "beta.rb", "gamma.c"].map(|p| file(p, "work()"));
        let supported = files.iter().map(|f| f.path.as_str()).collect();
        let mut planner = Planner::new(&files);
        let first = planner.next_supported(&supported).unwrap();
        let later = planner.following(&first, &[], 0, &supported);
        assert_eq!(
            later.iter().map(|f| &f.primary).collect::<Vec<_>>(),
            [&vec![1], &vec![2]]
        );
        assert_eq!(
            planner.next_supported(&supported).unwrap().primary,
            first.primary
        );
        planner.finish(&first.primary);
        planner.finish(&later[1].primary);
        assert_eq!(
            planner.next_supported(&supported).unwrap().primary,
            later[0].primary
        );
    }

    #[test]
    fn supported_peers_share_a_pass_only_when_they_have_evidence() {
        let files = [
            file("a.ts", "dispatchInvoice(record)"),
            file("b.ts", "dispatchInvoice(row)"),
            file("c.ts", "other(row)"),
        ];
        let mut planner = Planner::new(&files);
        let only = HashSet::from(["a.ts"]);
        assert_eq!(planner.next_supported(&only).unwrap().primary, [0]);
        let both = HashSet::from(["a.ts", "b.ts"]);
        let group = planner.next_supported(&both).unwrap();
        assert_eq!(group.primary, [0, 1]);
        planner.finish(&group.primary);
        assert!(planner.next_supported(&both).is_none());
    }

    #[test]
    fn visits_each_supported_primary_once_even_after_three_clean_passes() {
        let files = ["a.ts", "b.ts", "c.ts", "migration.sql", "orphan.ts"]
            .map(|path| file(path, "value"));
        let supported = HashSet::from(["a.ts", "b.ts", "c.ts", "migration.sql"]);
        let mut planner = Planner::new(&files);
        for i in 0..4 {
            let focus = planner.next_supported(&supported).unwrap();
            assert_eq!(focus.primary, [i]);
            planner.finish(&focus.primary);
        }
        assert!(planner.next_supported(&supported).is_none());
    }

    #[test]
    fn clean_reviews_only_spend_a_pass_on_source_connections() {
        let files = vec![
            file("runner.rs", "fn run() { settle_invoice(); }"),
            file("billing.rs", "pub fn settle_invoice() {}"),
            file("unrelated.rs", "InvoiceLedger"),
            file("ledger.rs", "InvoiceLedger"),
        ];
        let mut planner = Planner::new(&files);
        let focus = planner.next(&[], 0).unwrap();
        assert_eq!(focus.primary, vec![0, 1]);
        assert_eq!(focus.evidence.unwrap()["reference"], "settle_invoice");
        planner.finish(&focus.primary);
        assert!(planner.next(&[], 0).is_none());
    }

    #[test]
    fn ambiguous_and_non_code_mentions_do_not_create_call_edges() {
        for source in [
            "// run_worker()",
            r#"let note = "run_worker()";"#,
            "other.run_worker()",
            "run_worker",
        ] {
            let files = [
                file("use.rs", source),
                file("worker.rs", "fn run_worker() {}"),
            ];
            assert!(Planner::new(&files).next(&[], 0).is_none());
        }
        let files = [
            file("use.rs", "run_worker()"),
            file("a.rs", "fn run_worker() {}"),
            file("b.rs", "fn run_worker() {}"),
        ];
        assert!(Planner::new(&files).next(&[], 0).is_none());
    }

    #[test]
    fn examples_in_multiline_text_and_shell_heredocs_do_not_drive_inference() {
        let cases = [
            (
                "a.rs",
                "/* Example\n+run_worker()\n+*/",
                "worker.rs",
                "fn run_worker() {}",
            ),
            (
                "howto.md",
                "import './worker.ts'",
                "worker.ts",
                "function run_worker() {}",
            ),
            (
                "build.sh",
                "cat <<EOF\n+build worker.c\n+EOF",
                "worker.c",
                "int run_worker(void);",
            ),
        ];
        for (path, example, peer, code) in cases {
            let files = [file(path, example), file(peer, code)];
            assert!(Planner::new(&files).next(&[], 0).is_none());
        }
    }

    #[test]
    fn source_reference_records_the_call_site_and_skips_ambiguous_paths() {
        let files = [
            file("compile.sh", "build tests/check.c"),
            file("app/tests/check.c", "x"),
            file("else/check.c", "x"),
        ];
        let focus = Planner::new(&files).next(&[], 0).unwrap();
        let evidence = focus.evidence.unwrap();
        assert_eq!(evidence["caller"], "compile.sh");
        assert_eq!(evidence["line"], 1);
        assert_eq!(evidence["target"], "app/tests/check.c");
        let files = [
            file("compile.sh", "build check.c"),
            file("app/check.c", "x"),
            file("else/check.c", "x"),
        ];
        assert!(Planner::new(&files).next(&[], 0).is_none());
    }

    #[test]
    fn seeded_group_wins_and_merge_preserves_distinct_issues_at_one_site() {
        let job: crate::config::ReviewJob =
            serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        let target = job.target_revision();
        let diff = crate::git::DiffSummary {
            files: vec![
                file("a", "TaxCalculation"),
                file("b", "TaxCalculation"),
                file("c", "InvoiceLedger"),
                file("d", "InvoiceLedger"),
            ],
        };
        let report_for = |title: &str| {
            let raw = serde_json::from_value(json!({"summary":title,"decision":"needs_changes","findings":[{
                "title":title,"reason":title,"severity":"P2","path":"c","start_line":1,"end_line":1,"suggestion":"Repair","verification":"Inspect"}]})).unwrap();
            crate::review::build_report("test", &target, &target, "test", "test", &diff, raw, None)
        };
        let mut original = report_for("First issue");
        assert_eq!(
            Planner::new(&diff.files)
                .next(&original.findings, 1)
                .unwrap()
                .primary,
            vec![2, 3]
        );
        let before = serde_json::to_value(&original.findings[0]).unwrap();
        assert_eq!(merge(&mut original, report_for("First issue")), 0);
        assert_eq!(merge(&mut original, report_for("Independent issue")), 1);
        assert_eq!(serde_json::to_value(&original.findings[0]).unwrap(), before);
        assert_eq!(original.findings.len(), 2);
    }

    #[test]
    fn next_pass_uses_the_returned_location_and_respects_prior_coverage() {
        let job: crate::config::ReviewJob =
            serde_json::from_str(include_str!("../examples/job.example.json")).unwrap();
        let target = job.target_revision();
        let mut origin = file("origin.rs", "hold_lease();");
        origin.hunk_text =
            "@@ -1 +1,2 @@\n-old\n+hold_lease(); IndependentContract\n+route_payment();".into();
        origin.edits[0].target_lines = 2;
        let diff = crate::git::DiffSummary {
            files: vec![
                origin,
                file("worker.rs", "fn hold_lease() {}"),
                file("billing.rs", "fn route_payment() {}"),
                file("left.rs", "IndependentContract"),
                file("right.rs", "IndependentContract"),
            ],
        };
        let report_for = |path: &str, line: u32, severity: &str| {
            let raw = serde_json::from_value(json!({"summary":"Issue","decision":"needs_changes","findings":[{
                "title":"Observed problem","reason":"Verify the contract","severity":severity,"path":path,"start_line":line,
                "end_line":line,"suggestion":"Repair","verification":"Inspect"}]})).unwrap();
            crate::review::build_report("test", &target, &target, "test", "test", &diff, raw, None)
                .findings
                .remove(0)
        };
        let mut planner = Planner::new(&diff.files);
        let initial = [
            report_for("origin.rs", 1, "P1"),
            report_for("left.rs", 1, "P2"),
        ];
        let first = planner.next(&initial, 2).unwrap();
        assert!(first.primary.contains(&0));
        assert!(!first.primary.contains(&3));
        planner.finish(&[0]);
        let remaining = initial[1].clone();
        for (line, expected) in [(1, 1), (2, 2)] {
            let findings = [remaining.clone(), report_for("origin.rs", line, "P1")];
            let main = planner.next(&findings, 1).unwrap();
            assert_eq!(main.lead, Some(0));
            assert!(main.evidence.is_none());
            let mut after = Planner::new(&diff.files);
            after.finish(&[0, 3, 4]);
            let next = after.next(&findings, 1).unwrap();
            assert_eq!(next.lead, Some(1));
            assert_eq!(next.primary, vec![expected]);
            assert_eq!(next.evidence.unwrap()["line"], line);
            after.finish(&next.primary);
            assert!(after.next(&findings, 1).is_none());
        }
    }

    #[test]
    fn resolves_only_target_side_unambiguous_references_outside_the_group() {
        let mut runner = file("jobs/check.sh", "run fixtures/Trial.swift");
        runner
            .hunk_text
            .push_str("\n+use Header.h Archive.ts Run.go\n-include gone.sql\n+++ b/Metadata.cs");
        let files = vec![
            runner.clone(),
            file("pkg/fixtures/Trial.swift", "contract"),
            file("elsewhere/Trial.swift", "other"),
            file("a/Header.h", "a"),
            file("b/Header.h", "b"),
            file("gone.sql", "removed"),
            file("Metadata.cs", "header"),
            file("Run.go", "run"),
            file("Archive.ts", "binary"),
        ];
        let mut files = files;
        files.last_mut().unwrap().unknown = true;
        let refs = referenced_files(&files, &[runner, files[7].clone()]);
        assert_eq!(
            refs.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            vec!["pkg/fixtures/Trial.swift"]
        );
    }

    #[test]
    fn verification_replay_prices_each_receipt_in_a_mixed_session() {
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../examples/host.example.json")).unwrap();
        let base = json!({"input":2,"output":4,"read":1,"write":3});
        let long = json!({"input":4,"output":8,"read":2,"write":6});
        host.agentic_verifier = Some(serde_json::from_value(json!({
            "model_id":"base","region":"test","start_nano_usd":100,
            "pricing":{"model":"base","standard":base,"long_after":100,"long":base},
            "receipt_pricing":{"route:large":{"model":"large","standard":base,"long_after":9,"long":long}}
        })).unwrap());
        let mut journal = String::new();
        for (id, tag) in ["native", "route:large:abc", "route:larger:def"].iter().enumerate() {
            journal.push_str(&format!("{}\n", json!({"kind":"model.started","id":id})));
            let usage = json!({"kind":"model.usage","id":id,"request_id":tag,"input_tokens":10,
                "output_tokens":2,"cached_input_tokens":1,"cache_write_input_tokens":1,
                "measurement_source":"bedrock_responses"});
            journal.push_str(&format!("{usage}\n"));
        }
        let total = measured(journal.as_bytes(), &host, &host.model_id);
        assert_eq!(total, Some(28 + 56 + 28));
        assert!(!can_start(total, 100));
    }

    #[test]
    fn start_gate_uses_all_receipts_and_stops_at_equality_or_uncertain_usage() {
        let mut host: HostConfig =
            serde_json::from_str(include_str!("../examples/host.example.json")).unwrap();
        host.focus_start_nano_usd = 100;
        host.focus_pricing = Some(Pricing {
            model: host.model_id.clone(),
            long_after: 10,
            standard: TokenRates {
                input: 2,
                output: 4,
                read: 1,
                write: 3,
            },
            long: TokenRates {
                input: 4,
                output: 8,
                read: 2,
                write: 6,
            },
        });
        let start = |id| json!({"kind":"model.started","id":id});
        let usage = |id, n| {
            json!({"kind":"model.usage","id":id,"input_tokens":n,"output_tokens":2,"cached_input_tokens":1,
            "cache_write_input_tokens":1,"measurement_source":"bedrock_converse"})
        };
        let spend = |v: Vec<Value>| {
            measured(
                v.iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .as_bytes(),
                &host,
                &host.model_id,
            )
        };
        let first = spend(vec![start(1), usage(1, 10)]);
        assert_eq!(first, Some(28));
        assert!(can_start(first, 100));
        assert!(!can_start(first, 28));
        let next = spend(vec![start(1), usage(1, 10), start(2), usage(2, 30)]);
        assert_eq!(next, Some(164));
        assert!(!can_start(next, 100));
        for unknown in [
            vec![start(1)],
            vec![start(1), usage(1, 10), usage(1, 10)],
            vec![usage(2, 10)],
            vec![start(1), usage(1, 1)],
            vec![start(1), start(1), usage(1, 10)],
        ] {
            assert!(!can_start(spend(unknown), 100));
        }
    }
}
