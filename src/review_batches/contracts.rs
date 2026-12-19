//! Optional, offline evidence for Rust conversions. Never ask Cargo to
//! resolve or build a reviewed project. The cache belongs to the operator.
pub(super) mod parse;
use super::{ChangedFile, Retrieved};
use crate::{domain::Location, retrieval::indexer};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};

#[derive(Deserialize)]
struct Lock {
    package: Vec<toml::Spanned<Package>>,
}
#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<toml::Spanned<String>>,
    #[serde(default)]
    dependencies: Vec<String>,
}

pub(super) struct Contract {
    pub pin: Location,
    pub symbol: String,
    pub excerpts: Vec<Retrieved>,
    sources: Vec<(String, String)>,
}

impl Contract {
    // Search definitions in the authenticated archive only on an explicit
    // request for a missing fact. Include adjacent versioned documentation.
    pub fn lookup(&self, question: &str, terms: &[String]) -> Vec<Retrieved> {
        // A dependency cannot prove which symbol the caller imported.
        let lower = question.to_ascii_lowercase();
        if ["import", "alias", "binding", "binds "]
            .iter()
            .any(|w| lower.contains(w))
        {
            return Vec::new();
        }
        let query = format!("{} {}", question, terms.join(" "));
        let words: std::collections::BTreeSet<_> = query
            .split(|c| !ident(c))
            .filter(|w| w.len() >= 3)
            .collect();
        let mut result = Vec::new();
        let mut remaining = 4200usize;
        for (path, body) in &self.sources {
            if !words.iter().any(|w| {
                w.starts_with(|c: char| c.is_ascii_uppercase())
                    && (body.contains(&format!("struct {w}"))
                        || body.contains(&format!("enum {w}")))
            }) {
                continue;
            }
            let lines: Vec<_> = body.lines().collect();
            let mut names = words.clone();
            if query.to_ascii_lowercase().contains("iterat") {
                names.extend(["iter", "into_iter"]);
            }
            for _ in 0..2 {
                for (i, line) in lines.iter().enumerate() {
                    let text = line.trim_start();
                    if text.starts_with("//") {
                        continue;
                    }
                    let Some((_, tail)) = text.split_once("fn ") else {
                        continue;
                    };
                    let Some(name) = tail.split(|c| !ident(c)).next() else {
                        continue;
                    };
                    if !names.contains(name)
                        || result.iter().any(|s: &Retrieved| {
                            s.path == *path && s.start_line <= i as u32 + 1 && s.end_line > i as u32
                        })
                    {
                        continue;
                    }
                    let Some(mut s) = block(&lines, i, path) else {
                        continue;
                    };
                    let mut start = i;
                    while start > 0 && i - start < 24 {
                        let prev = lines[start - 1].trim_start();
                        if !prev.starts_with("///") && !prev.starts_with("#[") {
                            break;
                        }
                        start -= 1;
                    }
                    if name == "into_iter" {
                        if let Some(pos) = (i.saturating_sub(8)..i)
                            .rev()
                            .find(|&k| lines[k].trim_start().starts_with("impl"))
                        {
                            start = pos
                        }
                    }
                    s.start_line = start as u32 + 1;
                    s.content = lines[start..s.end_line as usize].join("\n");
                    if s.content.len() > remaining || indexer::contains_secret(&s.content) {
                        continue;
                    }
                    remaining -= s.content.len();
                    for token in lines[i..s.end_line as usize]
                        .iter()
                        .flat_map(|l| l.split(|c| !ident(c)))
                    {
                        if token.len() >= 5 && token.contains('_') {
                            names.insert(token);
                        }
                    }
                    result.push(s);
                    if result.len() == 6 {
                        return result;
                    }
                }
            }
        }
        result
    }
}

fn ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn block(lines: &[&str], start: usize, path: &str) -> Option<Retrieved> {
    let indent = lines[start].len() - lines[start].trim_start().len();
    let end = (start + 1..lines.len().min(start + 36))
        .find(|&n| lines[n].trim() == "}" && lines[n].len() == indent + 1)?;
    let content = lines[start..=end].join("\n");
    if content.len() > 1600 || indexer::contains_secret(&content) {
        return None;
    }
    Some(Retrieved {
        path: path.into(),
        start_line: start as u32 + 1,
        end_line: end as u32 + 1,
        content,
    })
}

// Include direct validation helpers alongside the conversion. Do not equate
// similarly named functions, overloads or other versions with the called API.
fn conversion(path: &str, body: &str, symbol: &str) -> Option<Vec<Retrieved>> {
    let lines: Vec<_> = body.lines().collect();
    let signature = format!("impl TryFrom<String> for {symbol} {{");
    let start = lines.iter().position(|l| l.trim() == signature)?;
    let main = block(&lines, start, path)?;
    let mut helpers = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some((_, tail)) = line.split_once("fn ") else {
            continue;
        };
        let name = tail.split(|c| !ident(c)).next()?;
        if name.len() < 3
            || name == "try_from"
            || !main.content.split(|c| !ident(c)).any(|w| w == name)
        {
            continue;
        }
        if let Some(helper) = block(&lines, i, path) {
            helpers.push(helper);
            if helpers.len() == 3 {
                break;
            }
        }
    }
    let mut result = vec![main];
    result.extend(helpers);
    Some(result)
}

fn archive(dir: &Path, p: &Package) -> Option<Vec<(String, String)>> {
    if p.source.as_deref() != Some("registry+https://github.com/rust-lang/crates.io-index") {
        return None;
    }
    let id = format!("{}-{}", p.name, p.version);
    if id.len() > 160 || !id.chars().all(|c| ident(c) || matches!(c, '-' | '.' | '+')) {
        return None;
    }
    let path = dir.join(format!("{id}.crate"));
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 2_000_000 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if hex::encode(Sha256::digest(&bytes)) != *p.checksum.as_ref()?.get_ref() {
        return None;
    }
    let decoder = flate2::read::GzDecoder::new(bytes.as_slice()).take(12_000_000);
    let mut tar = tar::Archive::new(decoder);
    let mut sources = Vec::new();
    let mut remaining = 4_000_000;
    for entry in tar.entries().ok()?.take(1500) {
        let mut file = entry.ok()?;
        if !file.header().entry_type().is_file() || file.size() > 512_000 {
            continue;
        }
        let name = file.path().ok()?.to_str()?.to_owned();
        if !name.starts_with(&format!("{id}/src/"))
            || !name.ends_with(".rs")
            || name.len() > 300
            || name.contains("..")
            || !name
                .chars()
                .all(|c| ident(c) || matches!(c, '-' | '.' | '+' | '/'))
        {
            continue;
        }
        let mut body = String::new();
        if file.read_to_string(&mut body).is_err() {
            continue;
        }
        let path = format!("[crates.io]/{name}");
        if body.len() <= remaining && !indexer::contains_secret(&body) {
            remaining -= body.len();
            sources.push((path, body));
        }
    }
    Some(sources)
}

fn resolve(dir: &Path, lock: &str, text: &str) -> Vec<Contract> {
    let Ok(data) = toml::from_str::<Lock>(lock) else {
        return vec![];
    };
    let mut found = Vec::new();
    let mut attempts = 0;
    let mut symbols = std::collections::BTreeSet::new();
    for (before, _) in text.match_indices("::try_from(") {
        let Some(symbol) = text[..before].rsplit(|c| !ident(c)).next() else {
            continue;
        };
        if !symbol.starts_with(|c: char| c.is_ascii_uppercase()) || !symbols.insert(symbol) {
            continue;
        }
        if symbols.len() > 8 {
            break;
        }
        for item in &data.package {
            let p = item.get_ref();
            if p.source.as_deref() != Some("registry+https://github.com/rust-lang/crates.io-index")
                || p.checksum.is_none()
                || !text.contains(&format!("{}::", p.name.replace('-', "_")))
            {
                continue;
            }
            // Only match an explicit import, including a nested re-export.
            let module = format!("{}::", p.name.replace('-', "_"));
            if !text
                .split(';')
                .any(|s| s.contains(&module) && s.split(|c| !ident(c)).any(|w| w == symbol))
            {
                continue;
            }
            if data
                .package
                .iter()
                .filter(|other| other.get_ref().name == p.name)
                .count()
                != 1
            {
                continue;
            }
            attempts += 1;
            if attempts > 8 {
                return found;
            }
            let Some(sources) = archive(dir, p) else { continue };
            let Some(excerpts) = sources.iter().find_map(|(path, text)| {
                conversion(path, text, symbol)
            }) else {
                continue;
            };
            // The table span covers its header only. Include the exact
            // version and digest in the location shown to readers.
            let Some(sum) = &p.checksum else { continue };
            let span = item.span().start..sum.span().end;
            if span.start >= span.end {
                continue;
            }
            let start = lock[..span.start].bytes().filter(|&b| b == b'\n').count() as u32 + 1;
            let pin = Location {
                path: "Cargo.lock".into(),
                start_line: start,
                end_line: start + lock[span].lines().count().saturating_sub(1) as u32,
            };
            found.push(Contract {
                pin,
                symbol: symbol.to_owned(),
                excerpts,
                sources,
            });
            if found.len() == 2 {
                return found;
            }
            break;
        }
    }
    found
}

pub(super) fn cache_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("INKSPECT_CRATE_CACHE")
        .or_else(|| option_env!("INKSPECT_DEFAULT_CRATE_CACHE").map(Into::into))
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
}

pub(super) async fn load(
    head: Option<&super::priority::PinnedHead<'_>>,
    sha: &str,
    files: &[ChangedFile],
) -> Vec<Contract> {
    let Some(dir) = cache_dir() else { return vec![] };
    let Some(head) = head else { return vec![] };
    if head.policy.is_some_and(|p| p.excluded("Cargo.lock")) {
        return vec![];
    }
    let text = files
        .iter()
        .filter(|f| f.path.ends_with(".rs") && !f.unknown)
        .flat_map(|f| f.hunk_text.lines())
        .filter_map(|s| s.strip_prefix(['+', ' ']))
        .collect::<Vec<_>>()
        .join("\n");
    if !text.contains("::try_from(") {
        return vec![];
    }
    let Ok(Some(lock)) = indexer::read_blob(head.dir, sha, "Cargo.lock", head.token).await else {
        return vec![];
    };
    tokio::task::spawn_blocking(move || resolve(&dir, &lock, &text))
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    #[test]
    fn follow_up_reads_method_docs_and_definition_for_the_requested_type() {
        let contract=Contract{
            symbol:"Record".into(),pin:Location{path:"Cargo.lock".into(),start_line:2,end_line:6},
            excerpts:vec![],
            sources:vec![("lib.rs".into(),"pub struct Records;\nimpl Records {\n    /// Emits all entries\n    pub fn iter(&self) -> Rows {\n        rows()\n    }\n}".into())],
        };
        let found = contract.lookup("How does iteration work?", &["Records".into()]);
        assert!(contract
            .lookup("Which import binds Records?", &["Records::iter".into()])
            .is_empty());
        assert_eq!(found.len(), 1);
        assert!(found[0].content.contains("Emits all entries"));
        assert!(contract
            .lookup("How does iteration work?", &["OtherType".into()])
            .is_empty());
    }

    #[test]
    fn only_a_unique_checksum_matched_registry_pin_supplies_code() {
        let temp = tempfile::tempdir().unwrap();
        let body = b"fn allowed(i: u8) -> bool {\n    i < 10\n}\nimpl TryFrom<String> for Digit {\n    fn try_from(s: String) -> Result<Self, ()> {\n        if allowed(s.as_bytes()[0]) { Ok(Digit) } else { Err(()) }\n    }\n}\n";
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, "digits-1.0.0/src/lib.rs", &body[..])
            .unwrap();
        let data = tar.into_inner().unwrap().finish().unwrap();
        let sum = hex::encode(Sha256::digest(&data));
        let path = temp.path().join("digits-1.0.0.crate");
        std::fs::write(&path, data).unwrap();
        let pin=format!("[[package]]\nname = \"digits\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{sum}\"\n");
        let text = "use digits::Digit;\nDigit::try_from(s)";
        let found = resolve(temp.path(), &pin, text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pin.start_line, 1);
        assert_eq!(found[0].pin.end_line, 5);
        assert_eq!(found[0].excerpts.len(), 2);
        assert_eq!(found[0].excerpts[0].start_line, 4);
        assert_eq!(found[0].excerpts[1].start_line, 1);
        assert!(resolve(temp.path(), &pin.replace("registry+", "git+"), text).is_empty());
        assert!(resolve(temp.path(), &format!("{pin}{pin}"), text).is_empty());
        assert!(resolve(
            temp.path(),
            &pin,
            "use unrelated::Digit; Digit::try_from(s)"
        )
        .is_empty());
        std::fs::write(path, b"altered").unwrap();
        assert!(resolve(temp.path(), &pin, text).is_empty());
    }
}
