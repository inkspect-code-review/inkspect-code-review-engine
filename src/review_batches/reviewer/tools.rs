//! Fixed, read-only operations. No arbitrary commands, paths or revision arguments.
mod references;
use super::{Ledger, LineSource};
use crate::{
    config::ReviewJob,
    domain::Location,
    git::DiffSummary,
    retrieval::{
        indexer,
        pull::semantic::{Hit, Index, SourceOrder},
        Retrieved,
    },
    review_batches::priority::{lookup::Lookup, PinnedHead},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Deserialize, serde::Serialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Tool {
    ListFiles { query: String },
    GetDiff { path: String, start: u32 },
    ReadFile { path: String, start: u32 },
    ReadBase { path: String, start: u32 },
    SearchCode { query: String },
    FindReferences { query: String },
    ReadTests { query: String },
    RelatedCode { query: String },
    SemanticSearch { query: String },
}

impl Tool {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ListFiles { .. } => "list_files",
            Self::ReadFile { .. } => "read_file",
            Self::ReadBase { .. } => "read_base",
            Self::GetDiff { .. } => "get_diff",
            Self::SearchCode { .. } => "search_code",
            Self::FindReferences { .. } => "find_references",
            Self::ReadTests { .. } => "read_tests",
            Self::RelatedCode { .. } => "related_code",
            Self::SemanticSearch { .. } => "semantic_search",
        }
    }
}

pub(super) struct Repository<'a> {
    pub head: Option<&'a PinnedHead<'a>>,
    pub job: &'a ReviewJob,
    pub diff: &'a DiffSummary,
    pub related: Vec<Retrieved>,
    pub index: Option<&'a Index>,
    pub queries_left: usize,
    pub searches: HashMap<String, Vec<Hit>>,
    pub lookup: Lookup,
    // Files opened after the first grep may not be in its partial-clone inventory.
    pub opened: BTreeMap<String, String>,
    pub opened_large: BTreeSet<String>,
    pub head_paths: Option<BTreeSet<String>>,
    pub base_paths: Option<BTreeSet<String>>,
}

// Recover the old side of a replacement, not a same-numbered line on the base.
// The actual content always comes from the filtered, pinned base blob.
fn replaced_lines(diff: &DiffSummary, site: &Location) -> Option<Location> {
    let file = diff.files.iter().find(|f| f.path == site.path && !f.unknown)?;
    if file.base_path.is_empty() || file.kind == "added" {
        return None;
    }
    let mut old = 0u32;
    let mut new = 0u32;
    let mut removed = None;
    for line in file.hunk_text.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            let edit = crate::git::parse_hunk_header(header)?;
            old = edit.base_start;
            new = edit.target_start;
            removed = None;
        } else if new > 0 && line.starts_with('-') {
            removed.get_or_insert(old);
            old = old.checked_add(1)?;
        } else if new > 0 && line.starts_with('+') {
            if (site.start_line..=site.end_line).contains(&new) {
                let start = removed?;
                return Some(Location {
                    path: file.base_path.clone(),
                    start_line: start,
                    end_line: (old - 1).min(start.saturating_add(63)),
                });
            }
            new = new.checked_add(1)?;
        } else if line.starts_with(' ') {
            removed = None;
            old = old.checked_add(1)?;
            new = new.checked_add(1)?;
        }
    }
    None
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|c| !matches!(c, "" | "." | ".."))
        && indexer::candidate(path)
}

fn matches(text: &str, q: &str, symbol: bool) -> bool {
    if symbol {
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == q)
    } else {
        text.contains(q)
    }
}

fn is_test(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("test") || path.contains("spec.") || path.contains("/spec/")
}

fn snippet(
    path: &str,
    base: bool,
    first: u32,
    text: &str,
    start: u32,
    ledger: &mut Ledger,
) -> Option<Value> {
    if start == 0 || start < first {
        return None;
    }
    let mut body = String::new();
    let mut end = start - 1;
    for line in text.lines().skip((start - first) as usize).take(64) {
        if body.len() + line.len() + 1 > 4800 {
            break;
        }
        body.push_str(line);
        body.push('\n');
        end = end.checked_add(1)?;
    }
    if end < start || indexer::contains_secret(&body) {
        return None;
    }
    let location = Location {
        path: path.to_owned(),
        start_line: start,
        end_line: end,
    };
    if !location.valid() {
        return None;
    }
    if let Some((id, _)) = ledger
        .iter()
        .find(|(k, s)| k.starts_with('S') && s.location == location && s.base == base)
    {
        return Some(json!({"already_read":id}));
    }
    let id = format!("S{}", ledger.len() + 1);
    ledger.insert(id.clone(), LineSource { location, base });
    Some(
        json!({"source":id,"path":path,"revision":if base {"base"} else {"head"},"first":start,"last":end,"content":body}),
    )
}

pub(super) fn semantic_results(hits: &[Hit], ledger: &mut Ledger, limit: usize) -> Value {
    let mut matches = Vec::new();
    let mut left = limit.saturating_sub(100);
    for hit in hits.iter().take(5) {
        let c = &hit.source;
        let location = Location {
            path: c.path.clone(),
            start_line: c.start_line,
            end_line: c.end_line,
        };
        if !location.valid() || !valid_path(&c.path) || indexer::contains_secret(&c.content) {
            continue;
        }
        let existing = ledger
            .iter()
            .find(|(k, s)| k.starts_with('S') && !s.base && s.location == location);
        let id = format!("S{}", ledger.len() + 1);
        let entry = if let Some((id, _)) = existing {
            json!({"already_read":id})
        } else {
            json!({"source":id,"path":c.path,"first":c.start_line,"last":c.end_line,
                "revision":if hit.diff {"pull_request_diff"} else {"head"},"content":c.content})
        };
        let size = entry.to_string().len() + 1;
        if size > left {
            continue;
        }
        if existing.is_none() {
            ledger.insert(
                id,
                LineSource {
                    location,
                    base: false,
                },
            );
        }
        left -= size;
        matches.push(entry);
    }
    json!({"matches":matches,"exhaustive":false})
}

// Follow only explicit sibling source includes. These paths still go through
// the pinned tree allowlist, ignore rules and secret checks in blob().
fn embedded_script(line: &str) -> Option<&str> {
    let (_, tail) = line.split_once("include_str!(\"")?;
    let (name, _) = tail.split_once("\")")?;
    (valid_path(name)
        && !name.contains('/')
        && matches!(
            name.rsplit_once('.')?.1,
            "js" | "mjs" | "py" | "rb" | "lua" | "sql" | "ts"
        ))
    .then_some(name)
}

fn preferred_script<'a>(
    lines: &[&'a str],
    path: &str,
    diff: &DiffSummary,
) -> Option<(usize, &'a str)> {
    use std::path::Path;
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| embedded_script(line).map(|name| (i, name)))
        .min_by_key(|(_, name)| {
            let child = Path::new(path).with_file_name(name);
            (
                !diff.files.iter().any(|f| Path::new(&f.path) == child),
                child.file_stem() != Path::new(path).file_stem(),
            )
        })
}

impl Repository<'_> {
    pub async fn embedded_sources(
        &mut self,
        config: &crate::config::RetrievalConfig,
    ) -> Vec<[Retrieved; 2]> {
        use std::path::Path;
        let mut out = Vec::new();
        let mut remaining = config.content_bytes.min(20_000);
        let mut reads = config.max_files.min(10);
        let hosts: Vec<_> = self
            .diff
            .files
            .iter()
            .filter(|f| f.path.ends_with(".rs") && !f.unknown)
            .map(|f| f.path.clone())
            .collect();
        for path in hosts {
            if reads < 2 || remaining < 512 {
                break;
            }
            reads -= 1;
            let Some(body) = self.blob(&path, false).await else {
                continue;
            };
            if body.len() as u64 > indexer::MAX_FILE_BYTES {
                continue;
            }
            let lines: Vec<_> = body.lines().collect();
            let Some((i, name)) = preferred_script(&lines, &path, self.diff) else {
                continue;
            };
            let script = Path::new(&path)
                .with_file_name(name)
                .to_string_lossy()
                .into_owned();
            reads -= 1;
            let Some(code) = self.blob(&script, false).await else {
                continue;
            };
            let first = i.saturating_sub(44);
            let end = (i + 33).min(lines.len());
            let host = lines[first..end].join("\n");
            let cost = host.len() + code.len() + path.len() + script.len() + 256;
            if cost > remaining || code.trim().is_empty() || code.len() > 12_000 {
                continue;
            }
            remaining -= cost;
            out.push([
                Retrieved {
                    path,
                    start_line: first as u32 + 1,
                    end_line: end as u32,
                    content: host,
                },
                Retrieved {
                    path: script,
                    start_line: 1,
                    end_line: code.lines().count() as u32,
                    content: code,
                },
            ]);
        }
        out
    }

    // Match exact tree entries. The indexer admits regular blobs and omits symlinks.
    async fn paths(&mut self, base: bool) -> Option<&BTreeSet<String>> {
        let head = self.head?;
        let (sha, slot) = if base {
            (&self.job.base_sha, &mut self.base_paths)
        } else {
            (&self.job.head_sha, &mut self.head_paths)
        };
        if slot.is_none() {
            let files = indexer::list_blobs(head.dir, sha, head.token).await.ok()?;
            *slot = Some(
                files
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| {
                        valid_path(p) && !head.policy.is_some_and(|policy| policy.excluded(p))
                    })
                    .collect(),
            );
        }
        slot.as_ref()
    }

    pub(super) async fn snapshot_blob(&mut self, path: &str, base: bool) -> Option<String> {
        if !self.paths(base).await?.contains(path) { return None; }
        let head = self.head?;
        let sha = if base { &self.job.base_sha } else { &self.job.head_sha };
        indexer::read_blob(head.dir, sha, path, head.token).await.ok()?
            .filter(|text| text.len() <= 96_000 && indexer::accepts(path, text))
    }

    pub(super) async fn blob(&mut self, path: &str, base: bool) -> Option<String> {
        if !valid_path(path) || !self.paths(base).await?.contains(path) {
            return None;
        }
        let head = self.head?;
        let sha = if base {
            &self.job.base_sha
        } else {
            &self.job.head_sha
        };
        indexer::review_blob(head.dir, sha, path, head.token)
            .await
            .ok()
            .flatten()
    }

    // Deleted lines have no addition ID. Recover them alongside explicit base reads.
    pub async fn cited_sources(
        &mut self,
        report: &crate::domain::Report,
        config: &crate::config::RetrievalConfig,
        prior: &mut HashMap<String, Vec<Retrieved>>,
    ) -> Vec<Retrieved> {
        let locations: HashMap<_, _> = report
            .evidence
            .iter()
            .filter(|e| e.revision == report.run.target || e.revision == report.run.base)
            .filter_map(|e| Some((&e.id, (e.location.as_ref()?, e.revision != report.run.target))))
            .collect();
        let mut seen = HashSet::new();
        let mut remaining = config.content_bytes;
        let mut reads = config.max_files;
        let trace = super::boundary(&self.diff.files);
        let mut sources = Vec::new();
        for f in &report.findings {
            // Incremental hunks may refer to either the previous head or
            // the cumulative PR. Never label their offsets as PR-base reads.
            let previous = if self.job.followup.as_ref().is_some_and(|s| s.incremental) {
                None
            } else {
                replaced_lines(self.diff, &f.location)
            };
            let mut base_bytes = 6_000usize;
            let references = f.evidence_ids.iter().filter_map(|id| locations.get(id).copied());
            for (loc, base) in references.chain(previous.as_ref().map(|loc| (loc, true))) {
                if remaining == 0 || reads == 0 {
                    return sources;
                }
                if !loc.valid() || (base && base_bytes == 0)
                    || !seen.insert((base.then_some(&f.id),loc.path.clone(),loc.start_line,loc.end_line)) {
                    continue;
                }
                reads -= 1;
                let Some(body) = self.blob(&loc.path, base).await else {
                    continue;
                };
                // Keep only the largest possible citation window, even for
                // newline-dense files. Each cited line costs at least one byte.
                if loc.end_line - loc.start_line >= 8500 {
                    continue;
                }
                let offset = loc.start_line.saturating_sub(25) as usize;
                let first = loc.start_line as usize - 1 - offset;
                let last = loc.end_line as usize - offset;
                let lines: Vec<_> = body.lines().skip(offset).take(last + 128).collect();
                if last > lines.len() {
                    continue;
                }
                // Include nearby callers of a cited support type. A read
                // ending halfway through its consumer loses the contract.
                let support = loc.path != f.location.path && trace;
                let margins: &[(usize, usize)] = if base {
                    &[(8, 8), (0, 0)]
                } else if support {
                    &[(16, 128), (16, 80), (24, 24), (0, 0)]
                } else {
                    &[(24, 24), (0, 0)]
                };
                for &(before, after) in margins {
                    let start = first.saturating_sub(before);
                    let end = last.saturating_add(after).min(lines.len());
                    let cost = lines[start..end].iter().map(|l| l.len() + 1).sum::<usize>()
                        + loc.path.len() + 128;
                    if cost > remaining.min(if base { base_bytes } else { 8500 }) {
                        continue;
                    }
                    remaining -= cost;
                    let destination = if base {
                        base_bytes -= cost;
                        prior.entry(f.id.clone()).or_default()
                    } else {
                        &mut sources
                    };
                    destination.push(Retrieved {
                        path: loc.path.clone(),
                        start_line: (offset + start + 1) as u32,
                        end_line: (offset + end) as u32,
                        content: lines[start..end].join("\n") + "\n",
                    });
                    break;
                }
            }
        }
        sources
    }

    pub async fn semantic(
        &mut self,
        query: &str,
        ledger: &mut Ledger,
        limit: usize,
        part_left: &mut usize,
        unseen_only: Option<&[Retrieved]>,
    ) -> Option<Value> {
        if !(3..=320).contains(&query.len())
            || query.chars().any(char::is_control)
            || !query.chars().any(char::is_alphanumeric)
            || indexer::contains_secret(query)
            || limit < 512
        {
            return None;
        }
        let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
        // Recovery needs additional repository context. A reranked copy
        // of the diff that was just reviewed cannot justify another call.
        if let Some(seen) = unseen_only {
            let index = self.index.filter(|i| i.has_repository())?;
            let head = self.head?;
            if self.queries_left == 0 || *part_left == 0 {
                return None;
            }
            self.queries_left -= 1;
            *part_left -= 1;
            let hits = match index.evidence(&query, head, self.job, seen).await {
                Ok(sources) => sources.into_iter().map(|source| Hit { source, diff: false }).collect::<Vec<_>>(),
                Err(_) => {
                    let _ = crate::telemetry::record(json!({"kind":"review.semantic_unavailable"}));
                    return None;
                }
            };
            return Some(semantic_results(&hits, ledger, limit));
        }
        if !self.searches.contains_key(&query) {
            let index = self.index?;
            let head = self.head?;
            if self.queries_left == 0 || *part_left == 0 {
                return None;
            }
            self.queries_left -= 1;
            *part_left -= 1;
            let hits = match index
                .search(&query, head.dir, head.token, self.job, head.policy)
                .await
            {
                Ok(hits) => hits,
                Err(_) => {
                    let _ = crate::telemetry::record(json!({"kind":"review.semantic_unavailable"}));
                    return None;
                }
            };
            self.searches.insert(query.clone(), hits);
        }
        Some(semantic_results(self.searches.get(&query)?, ledger, limit))
    }

    pub async fn execute(&mut self, tool: &Tool, ledger: &mut Ledger, limit: usize) -> Option<Value> {
        use Tool::*;
        let query = match tool {
            ListFiles { query } if query.len() <= 128 => {
                let changed: HashSet<_> = self.diff.files.iter().map(|f| f.path.as_str()).collect();
                let paths: Vec<_> = self
                    .paths(false)
                    .await?
                    .iter()
                    .filter(|p| p.contains(query) && (indexer::eligible(p) || changed.contains(p.as_str())))
                    .take(40)
                    .collect();
                return Some(json!({"paths":paths,"limited":paths.len()==40}));
            }
            ReadFile { path, start } | ReadBase { path, start } => {
                let base = matches!(tool, ReadBase { .. });
                if !base {
                    if let Some(text) = self.opened.get(path) {
                        return snippet(path, false, 1, text, *start, ledger);
                    }
                }
                let text = self.blob(path, base).await?;
                let entry = snippet(path, base, 1, &text, *start, ledger);
                if !base && self.opened.len() + self.opened_large.len() < super::REQUESTS * super::ROUNDS {
                    if text.len() as u64 <= indexer::MAX_FILE_BYTES {
                        self.opened.insert(path.clone(), text);
                    } else {
                        self.opened_large.insert(path.clone());
                    }
                }
                return entry;
            }
            GetDiff { path, start } => {
                if !indexer::eligible(path) { self.blob(path, false).await?; }
                let f = self
                    .diff
                    .files
                    .iter()
                    .find(|f| f.path == *path && !f.unknown && valid_path(path))?;
                let part = crate::review_batches::hunk_fragments(f, 4200)
                    .into_iter()
                    .find(|f| {
                        f.edits
                            .first()
                            .is_some_and(|e| e.target_start.saturating_add(e.target_lines) > *start)
                    })?;
                if part.hunk_text.len() > 4800 || indexer::contains_secret(&part.hunk_text) {
                    return None;
                }
                let e = part.edits.first()?;
                if e.target_lines == 0 || e.target_start == 0 {
                    return None;
                }
                let id = format!("S{}", ledger.len() + 1);
                ledger.insert(
                    id.clone(),
                    LineSource {
                        base: false,
                        location: Location {
                            path: path.to_owned(),
                            start_line: e.target_start,
                            end_line: e.target_start.checked_add(e.target_lines - 1)?,
                        },
                    },
                );
                return Some(json!({"source":id,"path":path,"diff":part.hunk_text}));
            }
            SearchCode { query }
            | FindReferences { query }
            | ReadTests { query }
            | RelatedCode { query } => query,
            _ => return None,
        };
        if !(3..=96).contains(&query.len())
            || query.chars().any(char::is_control)
            || !query.chars().any(char::is_alphanumeric)
            || indexer::contains_secret(query)
        {
            return None;
        }
        Some(self.search(tool, query, ledger, limit).await)
    }

    async fn search(&mut self, tool: &Tool, query: &str, ledger: &mut Ledger, limit: usize) -> Value {
        const MAX_READS: usize = 6;
        let tests = matches!(tool, Tool::ReadTests { .. });
        let symbol = matches!(tool, Tool::FindReferences { .. });
        let related_only = matches!(tool, Tool::RelatedCode { .. });
        let order = SourceOrder::new(self.diff.files.iter().map(|f| f.path.as_str()));
        let policy = self.head.and_then(|h| h.policy);
        let allowed = |path: &str| {
            valid_path(path) && (!tests || is_test(path)) && !policy.is_some_and(|p| p.excluded(path))
        };
        let mut partial = false;
        let mut files = BTreeMap::new();
        let mut windows = Vec::new();
        if !related_only && limit >= 192 {
            if let Some(head) = self.head {
                // Excerpts can name files loaded after the first partial-clone
                // inventory. Check the full head even after an excerpt hit.
                let semantic = self.searches.values().flatten().filter(|h| !h.diff);
                let mut paths: BTreeSet<_> = self.related.iter()
                    .chain(semantic.map(|h| &h.source))
                    .filter(|s| allowed(&s.path) && s.content.contains(query))
                    .map(|s| s.path.clone())
                    .collect();
                let local = self
                    .lookup
                    .ranked_paths(head, &self.job.head_sha, query, Some(&order))
                    .await;
                let grep_ok = local.is_ok();
                match local {
                    Ok(found) => {
                        partial = self.lookup.partial();
                        paths.extend(found.get().into_iter().flatten().filter(|p| allowed(p)).cloned());
                    }
                    Err(_) => partial = true,
                }
                paths.retain(|p| !self.opened.contains_key(p));
                // A lazy read can make a large blob available after the
                // lookup inventory was built. Reopen it only when needed.
                if partial {
                    paths.extend(self.opened_large.iter().filter(|p| allowed(p)).cloned());
                    // Even a local hit may be just the consumer. Fill unused
                    // read slots with producers absent from the grep inventory.
                    let slots = MAX_READS.saturating_sub(paths.iter()
                        .filter(|p| !order.rank(p).0).count());
                    if let Some(index) = self.index.filter(|i| i.has_repository() && slots > 0) {
                        let lookup = index.literal_paths(self.job, query, slots, &order, |p| {
                            (!grep_ok || !self.lookup.searched_locally(p))
                                && !self.opened.contains_key(p)
                                && !paths.contains(p)
                                && allowed(p)
                        });
                        let found = tokio::time::timeout(std::time::Duration::from_secs(3), lookup)
                            .await
                            .ok()
                            .and_then(Result::ok);
                        let _ = crate::telemetry::record(json!({
                            "kind":"review.literal_lookup", "available":found.is_some(),
                            "paths":found.as_ref().map_or(0, Vec::len)
                        }));
                        paths.extend(found.into_iter().flatten());
                    }
                }
                let mut paths: Vec<_> = paths.into_iter().collect();
                paths.sort_by_cached_key(|p| {
                    (order.rank(p), !self.diff.files.iter().any(|f| f.path == *p))
                });
                for path in paths.into_iter().take(MAX_READS) {
                    if let Some(text) = self.blob(&path, false).await {
                        if text.len() as u64 <= indexer::MAX_FILE_BYTES {
                            files.insert(path, text);
                        } else {
                            for (first, body) in indexer::matching_windows(&text, query) {
                                windows.push((path.clone(), first, body.to_owned()));
                            }
                        }
                    } else {
                        partial = true;
                    }
                }
            } else {
                partial = true;
            }
        }
        let full = self.opened.iter().chain(&files)
            .filter(|(p, _)| !related_only && allowed(p))
            .map(|(p, text)| (p.as_str(), 1, text.as_str()));
        let excerpts = self
            .related
            .iter()
            .filter(|s| {
                allowed(&s.path)
                    && (related_only
                        || (!self.opened.contains_key(&s.path) && !files.contains_key(&s.path)))
            })
            .map(|s| (s.path.as_str(), s.start_line, s.content.as_str()));
        let results = references::select(
            full.chain(
                windows
                    .iter()
                    .map(|(p, first, text)| (p.as_str(), *first, text.as_str())),
            )
            .chain(excerpts),
            query,
            symbol,
            ledger,
            limit.saturating_sub(80).min(4800),
            &order,
        );
        json!({"matches":results,"lookup_unavailable":partial,"exhaustive":false})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn opened_head_files_remain_searchable_without_expanding_the_scope_of_other_tools() {
        let job = serde_json::from_str(include_str!("../../../examples/job.example.json")).unwrap();
        let diff = DiffSummary { files: vec![] };
        let mut repo = Repository {
            head: None,
            job: &job,
            diff: &diff,
            related: vec![Retrieved {
                path: "client.py".into(),
                start_line: 1,
                end_line: 1,
                content: "from store import records".into(),
            }],
            index: None,
            queries_left: 0,
            searches: HashMap::new(),
            lookup: Lookup::default(),
            opened_large: BTreeSet::new(),
            opened: BTreeMap::from([
                ("client.py".into(), format!("from store import records{}consume(records())", "\n".repeat(90))),
                ("test_store.py".into(), "assert records() == []".into()),
            ]),
            head_paths: None,
            base_paths: None,
        };
        let mut ledger = Ledger::new();
        let refs = Tool::FindReferences { query: "records".into() };
        let result = repo.execute(&refs, &mut ledger, 1024).await.unwrap();
        assert_eq!(result["lookup_unavailable"], true);
        assert_eq!(result["exhaustive"], false);
        assert_eq!(result["matches"].as_array().unwrap().len(), 2);
        assert_eq!(result["matches"][0]["last"], 91);
        assert!(result["matches"][0]["content"].as_str().unwrap().contains("consume(records())"));
        assert!(result.to_string().len() <= 1024);

        for (tool, path) in [
            (Tool::ReadTests { query: "records".into() }, "test_store.py"),
            (Tool::RelatedCode { query: "records".into() }, "client.py"),
        ] {
            let got = repo.execute(&tool, &mut Ledger::new(), 1024).await.unwrap();
            assert_eq!(got["matches"].as_array().unwrap().len(), 1);
            assert_eq!(got["matches"][0]["path"], path);
            assert_eq!(got["matches"][0]["last"], 1);
        }
    }

    #[test]
    fn prefer_changed_script_over_first_include() {
        let lines = [
            r#"include_str!("other.js")"#,
            r#"include_str!("host.js")"#,
            r#"include_str!("codec.js")"#,
        ];
        let mut diff = DiffSummary { files: vec![] };
        assert_eq!(
            preferred_script(&lines, "pkg/host.rs", &diff),
            Some((1, "host.js"))
        );
        diff.files.push(crate::git::ChangedFile {
            path: "pkg/codec.js".into(),
            base_path: String::new(),
            kind: "modified".into(),
            unknown: false,
            edits: vec![],
            hunk_text: String::new(),
            excerpt: String::new(),
        });
        assert_eq!(
            preferred_script(&lines, "pkg/host.rs", &diff),
            Some((2, "codec.js"))
        );
    }
    #[test]
    fn script_links_are_local_source_only() {
        assert_eq!(
            embedded_script(r#"execute(include_str!("script.py"))"#),
            Some("script.py")
        );
        for path in [
            "../script.py",
            "/script.js",
            "private.env",
            "code/worker.ts",
            "secret.pem",
        ] {
            assert!(embedded_script(&format!("include_str!(\"{path}\")")).is_none());
        }
    }
    #[test]
    fn replacements_match_the_old_path_and_offset_without_borrowing_other_edits() {
        let mut diff = DiffSummary { files: vec![crate::git::ChangedFile {
            kind: "renamed".into(),
            path: "new.js".into(),
            base_path: "old.js".into(),
            unknown: false,
            edits: vec![],
            excerpt: String::new(),
            hunk_text: "@@ -31,3 +51,5 @@\n ctx\n-previous()\n+first()\n+second()\n ctx\n+insert()\n".into(),
        }]};
        let site = |n| Location {path:"new.js".into(), start_line:n, end_line:n};
        assert_eq!(replaced_lines(&diff, &site(53)),
            Some(Location {path:"old.js".into(), start_line:32, end_line:32}));
        assert_eq!(replaced_lines(&diff, &site(55)), None);
        diff.files[0].unknown = true;
        assert_eq!(replaced_lines(&diff, &site(53)), None);
    }

    #[test]
    fn tool_arguments_and_paths_are_restricted() {
        for p in [
            "../other.rs",
            "/tmp/x.rs",
            "src/../other.rs",
            "x\\y.rs",
            "a:b.rs",
            ".env",
            "foo//bar.rs",
        ] {
            assert!(!valid_path(p));
        }
        assert!(valid_path("src/other.rs"));
        assert!(serde_json::from_str::<Tool>(
            r#"{"tool":"read_file","path":"src/a.rs","start":1,"sha":"other"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<Tool>(r#"{"tool":"shell","command":"ignored"}"#).is_err());
        assert!(!matches("also_remove()", "remove", true));
    }
    #[test]
    fn semantic_sources_are_bounded_and_not_reissued() {
        let hits: Vec<_> = (1..=8)
            .map(|line| Hit {
                diff: line == 1,
                source: Retrieved {
                    path: "src/handler.rs".into(),
                    start_line: line,
                    end_line: line,
                    content: "data".into(),
                },
            })
            .collect();
        let mut ledger = Ledger::new();
        let tiny = semantic_results(&hits, &mut ledger, 64);
        assert_eq!(tiny["matches"], json!([]));
        assert!(ledger.is_empty());
        let result = semantic_results(&hits, &mut ledger, 12_000);
        assert_eq!(result["matches"][0]["revision"], "pull_request_diff");
        assert_eq!(result["matches"][1]["revision"], "head");
        assert_eq!(ledger.len(), 5);
        let again = semantic_results(&hits, &mut ledger, 12_000);
        assert_eq!(again["matches"][0]["already_read"], "S1");
        assert!(again["matches"][0].get("content").is_none());
        assert_eq!(ledger.len(), 5);
        assert!(serde_json::from_str::<Tool>(
            r#"{"tool":"semantic_search","query":"data","tenant_id":"other"}"#
        )
        .is_err());
    }

    #[test]
    fn exact_slices_remain_distinct_across_revisions() {
        let mut l = Ledger::new();
        let text = "line\n".repeat(90);
        let first = snippet("src/a.rs", false, 1, &text, 7, &mut l).unwrap();
        assert_eq!(first["last"], 70);
        assert!(snippet("src/a.rs", false, 1, &text, 7, &mut l)
            .unwrap()
            .get("already_read")
            .is_some());
        assert_ne!(
            first["source"],
            snippet("src/a.rs", true, 1, &text, 7, &mut l).unwrap()["source"]
        );
        assert!(snippet("src/a.rs", true, 1, &text, 0, &mut l).is_none());
    }
}

#[cfg(test)]
mod large_file_tests;

#[cfg(test)]
mod partial_clone_tests;
