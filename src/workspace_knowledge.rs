//! Retrieve workspace Markdown against the verified, reviewable diff. The
//! dispatcher supplies a private per-run snapshot, independent of REVIEW.md.
use crate::{
    config::{HostConfig, KnowledgePassage},
    error::{err, Code, Result},
    git::ChangedFile,
    retrieval::{cohere::Bedrock, Reranker},
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::BufRead,
    sync::Arc,
};

#[derive(Clone, Default, Debug)]
pub struct Matches {
    by_path: BTreeMap<String, Vec<Hit>>,
}

#[derive(Debug, Clone)]
struct Hit {
    score: usize,
    id: usize,
    passage: Arc<KnowledgePassage>,
}

#[derive(Deserialize)]
struct Document {
    title: String,
    content: String,
    #[serde(default, rename = "alwaysInclude")]
    always: bool,
}

const CANDIDATES: usize = 32;
const PER_FILE: usize = 4;
const PASSAGE_BYTES: usize = 1600;
const MIN_RERANK_SCORE: f64 = 0.05;
const MIN_SEMANTIC_ONLY_SCORE: f64 = 0.10;

// Preserve identifiers and their words so refundPayment and refund_payment
// both match prose about payments and refunds.
fn terms(text: &str) -> HashSet<String> {
    let mut result = HashSet::new();
    for id in text
        .split(|c: char| !c.is_alphabetic())
        .filter(|id| !id.is_empty() && id.len() <= 128)
    {
        let mut start = 0;
        for (index, c) in id.char_indices().skip(1) {
            if c.is_uppercase()
                && (id[..index].ends_with(char::is_lowercase)
                    || id[index + c.len_utf8()..].starts_with(char::is_lowercase))
            {
                add_term(&mut result, &id[start..index]);
                start = index;
            }
        }
        add_term(&mut result, &id[start..]);
        if start != 0 {
            add_term(&mut result, id);
        }
    }
    result
}

fn add_term(out: &mut HashSet<String>, word: &str) {
    let lower = word.to_lowercase();
    let term = if lower.len() > 4 && !lower.ends_with("ss") {
        lower.strip_suffix('s').unwrap_or(&lower)
    } else {
        &lower
    };
    if term.len() >= 3
        && !matches!(
            term,
            "const"
                | "let"
                | "var"
                | "return"
                | "async"
                | "await"
                | "void"
                | "func"
                | "function"
                | "pub"
                | "class"
                | "struct"
                | "impl"
                | "new"
                | "self"
                | "this"
                | "from"
                | "import"
                | "public"
                | "private"
                | "export"
                | "string"
                | "true"
                | "false"
                | "null"
                | "none"
                | "some"
                | "src"
                | "lib"
                | "mod"
                | "test"
                | "file"
                | "value"
                | "result"
                | "data"
                | "get"
                | "set"
                | "index"
                | "the"
                | "and"
                | "for"
                | "with"
                | "use"
                | "using"
                | "not"
                | "that"
                | "should"
                | "must"
                | "into"
        )
    {
        out.insert(term.to_owned());
    }
}

fn edit_lines(file: &ChangedFile) -> impl Iterator<Item = &str> {
    file.hunk_text
        .lines()
        .skip_while(|line| !line.starts_with("@@ "))
        .filter_map(|line| line.strip_prefix('+').or_else(|| line.strip_prefix('-')))
}

// Paragraphs keep different topics in the same document separate. Split long
// single paragraphs on UTF-8 boundaries so even minified Markdown is bounded.
fn sections(content: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for paragraph in content.split("\n\n") {
        let mut rest = paragraph.trim();
        while !rest.is_empty() {
            let mut end = rest.len().min(PASSAGE_BYTES);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            if end < rest.len() {
                if let Some(i) = rest[..end]
                    .rfind(char::is_whitespace)
                    .filter(|i| *i > end / 2)
                {
                    end = i;
                }
            }
            out.push(&rest[..end]);
            rest = rest[end..].trim_start();
        }
    }
    out
}

struct Search {
    matches: Matches,
    // For small libraries reranking considers every passage, including
    // semantically relevant criteria written in a different language.
    small_library: Vec<Hit>,
    count: usize,
}

fn search(
    reader: impl BufRead,
    files: &[ChangedFile],
    required: &mut Vec<KnowledgePassage>,
) -> Result<Search> {
    let mut inverted: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    for (i, file) in files.iter().enumerate() {
        let mut query: HashMap<_, _> = terms(&file.path)
            .into_iter()
            .map(|term| (term, 1))
            .collect();
        for line in edit_lines(file) {
            for term in terms(line) {
                query.insert(term, 3);
            }
        }
        for (term, weight) in query {
            inverted.entry(term).or_default().push((i, weight));
        }
    }
    let mut per_file = vec![Vec::<Hit>::new(); files.len()];
    let mut count = 0;
    let mut small_library = Vec::new();
    let mut pinned_bytes = required.iter().map(|p| p.content.len()).sum::<usize>();
    for line in reader.lines() {
        let line = line.map_err(|_| err(Code::Source, "cannot read workspace knowledge"))?;
        let doc: Document = serde_json::from_str(&line)
            .map_err(|_| err(Code::Source, "invalid workspace document"))?;
        if doc.always {
            pinned_bytes += doc.content.len();
            if required.len() >= 100 || pinned_bytes > 96_000 {
                return Err(err(
                    Code::Source,
                    "always-included workspace documents exceed the prompt allowance",
                ));
            }
            required.push(KnowledgePassage {
                always_include: true,
                title: doc.title,
                content: doc.content,
            });
            continue;
        }
        let content = doc.content.replace("\r\n", "\n");
        let title_terms = terms(&doc.title);
        let mut heading = "";
        for section in sections(&content) {
            let (first, rest) = section.split_once('\n').unwrap_or((section, ""));
            let body = if first.starts_with('#') && first.trim_start_matches('#').starts_with(' ') {
                heading = first;
                if rest.trim().is_empty() {
                    continue;
                }
                rest
            } else {
                section
            };
            let mut scores = HashMap::new();
            for (tokens, boost) in [(&title_terms, 1), (&terms(heading), 2), (&terms(body), 3)] {
                for term in tokens {
                    if let Some(paths) = inverted.get(term) {
                        for &(i, weight) in paths {
                            *scores.entry(i).or_insert(0) += weight * boost;
                        }
                    }
                }
            }
            let hit = Hit {
                score: 0,
                id: count,
                passage: Arc::new(KnowledgePassage {
                    always_include: false,
                    title: doc.title.clone(),
                    content: if heading.is_empty() {
                        body.to_owned()
                    } else {
                        format!("{heading}\n{body}")
                    },
                }),
            };
            count += 1;
            if count <= CANDIDATES {
                small_library.push(hit.clone());
            } else if count == CANDIDATES + 1 {
                small_library.clear();
            }
            for (i, score) in scores {
                let hits = &mut per_file[i];
                let pos = hits.partition_point(|h| h.score >= score);
                if pos < CANDIDATES {
                    hits.insert(
                        pos,
                        Hit {
                            score,
                            ..hit.clone()
                        },
                    );
                    hits.truncate(CANDIDATES);
                }
            }
        }
    }
    let by_path = files
        .iter()
        .zip(per_file)
        .filter(|(_, hits)| !hits.is_empty())
        .map(|(f, hits)| (f.path.clone(), hits))
        .collect();
    Ok(Search {
        matches: Matches { by_path },
        small_library,
        count,
    })
}

pub async fn retrieve(
    host: &HostConfig,
    files: &[ChangedFile],
    required: &mut Vec<KnowledgePassage>,
) -> Result<Matches> {
    let Some(path) = std::env::var_os("INKSPECT_WORKSPACE_KNOWLEDGE_FILE") else {
        return Ok(Matches::default());
    };
    let file = std::fs::File::open(path)
        .map_err(|_| err(Code::Source, "workspace knowledge unavailable"))?;
    let mut search = search(std::io::BufReader::new(file), files, required)?;
    let rc = &host.retrieval;
    if search.count > 0
        && rc.queries > 0
        && rc.max_files > 0
        && rc.content_bytes > 2
        && !rc.rerank_model.is_empty()
    {
        let bedrock = Bedrock::new(
            &rc.region,
            &rc.embed_model,
            &rc.rerank_region,
            &rc.rerank_model,
            rc.dimensions,
            rc.adaptive_document_rate,
        )
        .await?;
        search.rerank(&bedrock, files, rc.queries);
    }
    for hits in search.matches.by_path.values_mut() {
        hits.truncate(PER_FILE);
    }
    Ok(search.matches)
}

impl Search {
    fn rerank(&mut self, ranker: &dyn Reranker, files: &[ChangedFile], limit: usize) {
        let mut calls = 0;
        for file in files {
            let candidates = if self.small_library.is_empty() {
                let Some(hits) = self.matches.by_path.get(&file.path) else {
                    continue;
                };
                hits
            } else {
                &self.small_library
            };
            let code = edit_lines(file)
                .flat_map(|s| s.chars().chain(std::iter::once('\n')))
                .take(3500)
                .collect::<String>();
            let mut query = format!("Review criteria for changes to {}\n{}", file.path, code);
            query.truncate(query.floor_char_boundary(6000));
            let docs = candidates
                .iter()
                .map(|h| format!("{}\n{}", h.passage.title, h.passage.content))
                .collect::<Vec<_>>();
            match ranker.rerank(&query, &docs) {
                Ok(scores) => {
                    let lexical = self.matches.by_path.get(&file.path);
                    let hits = scores
                        .into_iter()
                        .filter(|(i, score)| {
                            *score >= MIN_SEMANTIC_ONLY_SCORE
                                || (*score >= MIN_RERANK_SCORE
                                    && lexical.is_some_and(|hits| {
                                        hits.iter().any(|hit| hit.id == candidates[*i].id)
                                    }))
                        })
                        .take(PER_FILE)
                        .map(|(i, s)| Hit {
                            score: (s * 1000.0) as usize,
                            ..candidates[i].clone()
                        })
                        .collect();
                    self.matches.by_path.insert(file.path.clone(), hits);
                }
                Err(_) => {
                    tracing::warn!("workspace reranker unavailable; using diff term matches");
                    break;
                }
            }
            calls += 1;
            if calls >= limit {
                break;
            }
        }
    }
}

impl Matches {
    pub fn select<'a>(
        &'a self,
        files: &[ChangedFile],
        required: &'a [KnowledgePassage],
    ) -> Vec<&'a KnowledgePassage> {
        let mut out: Vec<_> = required.iter().collect();
        let mut seen = BTreeSet::new();
        let mut bytes = 0;
        // Take one passage per file per round before assigning another to any file.
        let paths: BTreeSet<_> = files.iter().map(|f| &f.path).collect();
        for rank in 0..PER_FILE {
            for path in &paths {
                if let Some(hit) = self.by_path.get(*path).and_then(|hits| hits.get(rank)) {
                    if bytes + hit.passage.title.len() + hit.passage.content.len() <= 24_000
                        && seen.insert(hit.id)
                    {
                        bytes += hit.passage.title.len() + hit.passage.content.len();
                        out.push(&hit.passage);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn change(path: &str, patch: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            base_path: path.into(),
            kind: "modified".into(),
            edits: vec![],
            unknown: false,
            hunk_text: format!("@@ -1 +1 @@\n{patch}"),
            excerpt: String::new(),
        }
    }

    #[test]
    fn uses_changed_code_and_keeps_required_rules_in_each_batch() {
        let corpus = [
            json!({"title":"General", "content":"Keep compatibility.\n\nExplain exceptions.","alwaysInclude":true}),
            json!({"title":"Guidelines", "content":"# Refunds\n\nRequire an idempotency key when replaying.\n\n# Layout\n\nRespect minimum contrast."}),
            json!({"title":"Shipping", "content":"Verify the delivery address."}),
        ].map(|d|d.to_string()).join("\n");
        let files = [
            change("src/a.ts", "-tryRefund()\n+refundPayment()"),
            change("src/b.ts", "+updateLayout()"),
            change("src/c.ts", " shipping\n+unknownSymbol()"),
        ];
        let mut pinned = vec![];
        let search = search(corpus.as_bytes(), &files, &mut pinned).unwrap();
        for (index, expected) in [(0, Some("idempotency")), (1, Some("contrast")), (2, None)] {
            let selected = search.matches.select(&files[index..index + 1], &pinned);
            assert_eq!(
                selected[0].content,
                "Keep compatibility.\n\nExplain exceptions."
            );
            assert_eq!(selected.len(), 1 + usize::from(expected.is_some()));
            if let Some(term) = expected {
                assert!(selected[1].content.contains(term));
            }
        }
        assert_eq!(search.matches.select(&files, &pinned).len(), 3);
    }

    #[test]
    fn reranks_semantic_matches_without_shared_identifiers() {
        struct Rank;
        impl Reranker for Rank {
            fn rerank(&self, query: &str, documents: &[String]) -> Result<Vec<(usize, f64)>> {
                assert!(query.contains("chargeCard"));
                assert!(documents[1].contains("çift tahsilat"));
                assert_eq!(documents.len(), 3);
                Ok(vec![(1, 0.268), (0, 0.075), (2, 0.070)])
            }
        }
        let files = [change("src/a.ts", "+chargeCard()")];
        let corpus = [
            json!({"title":"A","content":"Font choices"}),
            json!({"title":"B","content":"Tekrar denemelerde çift tahsilat önlenmeli."}),
            json!({"title":"C","content":"Required","alwaysInclude":true}),
            json!({"title":"D","content":"Keep chargeCard compatible."}),
        ]
        .map(|d| d.to_string())
        .join("\n");
        let mut pinned = Vec::new();
        let mut search = search(corpus.as_bytes(), &files, &mut pinned).unwrap();
        search.rerank(&Rank, &files, 1);
        let selected = search.matches.select(&files, &pinned);
        assert_eq!(selected.len(), 3);
        assert!(selected[0].always_include);
        assert_eq!(selected[1].title, "B");
        assert_eq!(selected[2].title, "D");
    }

    #[test]
    fn retrieves_a_late_passage_from_a_large_library_on_removed_code() {
        let unrelated = json!({"title":"Typography","content":"Font choices"}).to_string() + "\n";
        let corpus=unrelated.repeat(145)+&json!({"title":"Payments","content":format!("{}\n\nUse idempotency keys.", "Typography. ".repeat(3500))}).to_string();
        let files = [change(
            "src/index.ts",
            "-validateIdempotencyKey()\n+return true",
        )];
        let mut pinned = vec![];
        let search = search(corpus.as_bytes(), &files, &mut pinned).unwrap();
        assert!(search.small_library.is_empty());
        assert_eq!(
            search.matches.select(&files, &pinned)[0].content,
            "Use idempotency keys."
        );
    }
}
