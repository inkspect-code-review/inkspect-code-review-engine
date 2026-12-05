//! Choose representative text at the same pinned revision as the index.
use std::{collections::HashMap, path::Path};

use serde_json::{json, Value};

use super::{eligible, list_blobs, read_pinned_blob};
use crate::{error::Result, ignore::IgnorePolicy, retrieval::chat};

// The description API accepts up to twelve files and 80,000 serialized bytes.
const FILES: usize = 12;

fn category(path: &str) -> u8 {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let stem = name.split('.').next().unwrap_or(&name);
    if matches!(stem, "readme" | "overview" | "architecture") {
        return 0;
    }
    if chat::is_lockfile(path) {
        return 5;
    }
    if matches!(
        name.as_str(),
        "package.json"
            | "cargo.toml"
            | "go.mod"
            | "pyproject.toml"
            | "requirements.txt"
            | "composer.json"
            | "gemfile"
            | "project.godot"
            | "cmakelists.txt"
    ) {
        return 1;
    }
    if chat::implementation(path) {
        if matches!(
            stem,
            "main" | "program" | "app" | "server" | "application" | "lib"
        ) {
            return 2;
        }
        return 3;
    }
    4
}

fn candidates(tree: Vec<(String, String)>, ignore: Option<&IgnorePolicy>) -> Vec<(String, String)> {
    let mut files: Vec<_> = tree
        .into_iter()
        .filter(|(path, _)| eligible(path) && !ignore.is_some_and(|policy| policy.excluded(path)))
        .collect();
    files.sort_by_cached_key(|(path, _)| (path.matches('/').count(), path.clone()));
    let mut directories = HashMap::new();
    let mut categories = [0usize; 6];
    let mut ranked: Vec<_> = files
        .into_iter()
        .map(|(path, blob)| {
            let kind = category(&path);
            let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            let count = directories
                .entry((kind, parent.to_owned()))
                .or_insert(0usize);
            let rank = (*count, path.matches('/').count(), path, blob);
            *count += 1;
            (kind, rank)
        })
        .collect();
    ranked.sort_unstable();
    // Interleave documentation, build metadata, entry points and application
    // code; within each category visit distinct directories before siblings.
    let mut ordered: Vec<_> = ranked
        .into_iter()
        .map(|(kind, (_, _, path, blob))| {
            let round = categories[kind as usize];
            categories[kind as usize] += 1;
            ((kind == 5, round, kind), (path, blob))
        })
        .collect();
    ordered.sort_unstable();
    ordered.into_iter().map(|(_, file)| file).collect()
}

pub async fn sources(
    repo: &Path,
    head: &str,
    token: &str,
    ignore: Option<&IgnorePolicy>,
) -> Result<Vec<Value>> {
    let mut sources = Vec::new();
    let mut bytes = 2; // JSON array delimiters.
    for (path, blob) in candidates(list_blobs(repo, head, token).await?, ignore) {
        let Some(content) = read_pinned_blob(repo, &blob, token).await? else {
            continue;
        };
        let text = content.trim();
        if text.is_empty() {
            continue;
        }
        let mut end = 4000.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let source = json!({"path":path,"content":&text[..end]});
        let size = source.to_string().len() + 1;
        if bytes + size > 80000 {
            continue;
        }
        bytes += size;
        sources.push(source);
        if sources.len() == FILES {
            break;
        }
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn samples_source_only_projects_and_respects_exclusions() {
        let paths = [
            "backend/domain/Orders.cs",
            "backend/domain/Pricing.cs",
            "worker/jobs/Send.cs",
            "backend/Program.cs",
            "private/Billing.cs",
            "vendor/sdk/File.cs",
            "secrets/key.rs",
        ];
        let tree = paths
            .iter()
            .map(|s| (s.to_string(), String::new()))
            .collect();
        let ignore = IgnorePolicy::parse(b"private/\n").unwrap();
        let got: Vec<_> = candidates(tree, Some(&ignore))
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(
            got,
            [
                "backend/Program.cs",
                "backend/domain/Orders.cs",
                "worker/jobs/Send.cs",
                "backend/domain/Pricing.cs"
            ]
        );
    }
}
