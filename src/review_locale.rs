//! Plain-text copy used by the review renderer and the GitHub publisher.
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const ENGLISH_CATALOG: &str = include_str!("review_locales/en.json");
static ENGLISH: LazyLock<Labels> = LazyLock::new(|| serde_json::from_str(ENGLISH_CATALOG).unwrap());

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Labels {
    pub needs_changes: String,
    pub needs_evidence: String,
    pub ready: String,
    pub commit: String,
    pub snapshot: String,
    pub requests: String,
    pub intent: String,
    pub aligned: String,
    pub partial: String,
    pub diverging: String,
    pub unclear: String,
    pub scores: String,
    #[serde(default)]
    pub partial_scores: String,
    pub area: String,
    pub score: String,
    pub rationale: String,
    pub quality: String,
    pub security: String,
    pub improve: String,
    pub improve_title: String,
    pub context: String,
    pub task: String,
    pub incomplete: String,
    pub none: String,
    // Older localized reports predate the separate GitHub overview heading.
    #[serde(default = "legacy_summary_title")]
    pub review_summary: String,
    pub findings: String,
    pub location: String,
    pub reason: String,
    pub fix: String,
    pub verification: String,
    pub gap: String,
    pub omitted: String,
    pub full_report: String,
    pub footer: String,
    pub rerun: String,
    pub continued: String,
    pub inline: String,
    pub verified: String,
    pub view_change: String,
    pub check_blocking: String,
    pub followup: String,
    pub first_comment: String,
    pub check_clean: String,
    // Older stored locales include this publication label. Discard it on read.
    #[serde(default, rename = "check_incomplete", skip_serializing)]
    _legacy_check_incomplete: Option<String>,
    pub check_range: String,
    pub excluded: String,
    pub discarded: String,
    pub diagram_shape: String,
    pub diagram_node: String,
    pub diagram_edge: String,
    pub documents: String,
    pub limited: String,
    pub passes: String,
    pub sampled: String,
    pub binary: String,
    pub more: String,
    pub cross_file: String,
    pub input_limit: String,
}

fn legacy_summary_title() -> String {
    "Inkspect".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "RawLocale")]
pub struct ReviewLocale {
    pub language: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<Box<Labels>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLocale {
    pub language: String,
    labels: Option<Box<Labels>>,
}

impl TryFrom<RawLocale> for ReviewLocale {
    type Error = &'static str;
    fn try_from(raw: RawLocale) -> Result<Self, Self::Error> {
        let mut subtags = raw.language.split('-');
        let primary = subtags.next().unwrap_or("");
        if !(2..=3).contains(&primary.len())
            || !primary.bytes().all(|c| c.is_ascii_alphabetic())
            || raw.language.len() > 35
            || !subtags
                .all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric()))
        {
            return Err("invalid review language");
        }
        let language = raw.language.to_ascii_lowercase();
        let labels = match primary.to_ascii_lowercase().as_str() {
            "zxx" if language == "zxx" => None,
            "en" => None,
            "und" | "zxx" => return Err("undetermined review language"),
            _ => raw
                .labels
                .map(|mut labels| {
                    // Older translated catalogs have only the general coverage notice.
                    if labels.partial_scores.is_empty() {
                        labels.partial_scores.clone_from(&labels.incomplete);
                    }
                    let values = serde_json::to_value(&labels).unwrap();
                    let originals = serde_json::to_value(&*ENGLISH).unwrap();
                    for (key, original) in originals.as_object().unwrap() {
                        let value = values[key].as_str().unwrap();
                        if !valid_translation(value, original.as_str().unwrap()) {
                            return Err("invalid review label");
                        }
                    }
                    Ok(labels)
                })
                .transpose()?,
        };
        Ok(Self { language, labels })
    }
}

impl Default for ReviewLocale {
    fn default() -> Self {
        Self {
            language: "en".into(),
            labels: None,
        }
    }
}

impl ReviewLocale {
    /// ISO 639 zxx identifies a scope-only result that required no inference.
    pub fn no_linguistic_content() -> Self {
        Self {
            language: "zxx".into(),
            labels: None,
        }
    }
    pub fn scope_only(&self) -> bool {
        self.language == "zxx"
    }
    pub fn publication_labels(&self) -> std::collections::BTreeMap<String, String> {
        if self.english() {
            return Default::default();
        }
        let labels = self.labels();
        let mut copy: std::collections::BTreeMap<_, _> = [
            ("findings", &labels.findings),
            ("location", &labels.location),
            ("reason", &labels.reason),
            ("fix", &labels.fix),
            ("verification", &labels.verification),
            ("full_report", &labels.full_report),
            ("continued", &labels.continued),
            ("inline", &labels.inline),
            ("verified", &labels.verified),
            ("view_change", &labels.view_change),
            ("check_range", &labels.check_range),
            ("followup", &labels.followup),
            ("first_comment", &labels.first_comment),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect();
        for (key, symbol, title) in [
            ("check_blocking", "⛔", &labels.check_blocking),
            ("check_clean", "✅", &labels.check_clean),
        ] {
            copy.insert(key.into(), self.outcome_title(symbol, title));
        }
        if self.scope_only() {
            for (key, value) in [
                ("followup", "{revision} · {link}"),
                ("first_comment", "Inkspect"),
                ("check_clean", "∅"),
                ("check_range", ".inkspectignore · {range}"),
            ] {
                copy.insert(key.into(), value.into());
            }
        }
        copy
    }

    pub fn english(&self) -> bool {
        self.language.is_empty() || self.language.split('-').next() == Some("en")
    }
    pub fn labels(&self) -> &Labels {
        self.labels.as_deref().unwrap_or(&ENGLISH)
    }

    /// Some older reports saved only an outcome symbol in place of a title.
    pub fn outcome_title(&self, symbol: &str, title: &str) -> String {
        if self.english() || title == symbol {
            title.to_owned()
        } else {
            format!("{symbol} {title}")
        }
    }

    /// Older saved reports kept their rendered presentation without its source labels.
    pub fn needs_saved_presentation(&self) -> bool {
        !self.english() && !self.scope_only() && self.labels.is_none()
    }
}

impl RawLocale {
    pub fn into_review_locale(self) -> Result<ReviewLocale, &'static str> {
        let locale = ReviewLocale::try_from(self)?;
        if locale.scope_only() || locale.needs_saved_presentation() {
            return Err("missing review language or labels");
        }
        Ok(locale)
    }
}

// Catalog text is inserted into headings, tables, links and details elements.
// Only a single line of plain text and the original placeholders may enter them.
fn valid_translation(value: &str, original: &str) -> bool {
    if value.trim().is_empty()
        || value.len() > 800
        || value != value.trim()
        || value.chars().any(|c| {
            c.is_control()
                || "<>[]&@#*`_|\\~".contains(c)
                || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        || value.contains("://")
    {
        return false;
    }
    fn slots(mut text: &str) -> Option<Vec<&str>> {
        let mut keys = Vec::new();
        while let Some(index) = text.find(['{', '}']) {
            if !text[index..].starts_with('{') {
                return None;
            }
            let (key, rest) = text[index + 1..].split_once('}')?;
            if key.is_empty() || !key.bytes().all(|c| c.is_ascii_lowercase()) {
                return None;
            }
            keys.push(key);
            text = rest;
        }
        keys.sort_unstable();
        Some(keys)
    }
    slots(value).is_some_and(|found| Some(found) == slots(original))
}

/// Interpolate each placeholder once. Supplied paths and prose are opaque values.
pub fn fill(mut template: &str, values: &[(&str, &str)]) -> String {
    let mut result = String::new();
    while let Some((prefix, tail)) = template.split_once('{') {
        let (key, rest) = tail.split_once('}').expect("validated template");
        result.push_str(prefix);
        result.push_str(
            values
                .iter()
                .find(|(name, _)| *name == key)
                .expect("template argument")
                .1,
        );
        template = rest;
    }
    result.push_str(template);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_catalog_requires_plain_text_and_the_exact_placeholders() {
        let mut labels: serde_json::Value = serde_json::from_str(ENGLISH_CATALOG).unwrap();
        labels.as_object_mut().unwrap().remove("review_summary");
        labels.as_object_mut().unwrap().remove("partial_scores");
        labels["incomplete"] = json!("Couverture partielle.");
        let old: ReviewLocale = serde_json::from_value(json!({"language":"fr", "labels":labels})).unwrap();
        assert_eq!(old.labels().review_summary, "Inkspect");
        assert_eq!(old.labels().partial_scores, "Couverture partielle.");
        labels["review_summary"] = json!("Résumé de la revue");
        labels["fix"] = json!("Correction proposée");
        labels["needs_changes"] = json!("Des changements sont nécessaires");
        let read = |catalog: &serde_json::Value| {
            serde_json::from_value::<ReviewLocale>(json!({"language":"fr-CA", "labels":catalog}))
        };
        let locale = read(&labels).unwrap();
        assert_eq!(locale.language, "fr-ca");
        assert_eq!(locale.labels().fix, "Correction proposée");
        assert_eq!(
            locale.labels().needs_changes,
            "Des changements sont nécessaires"
        );
        assert_eq!(locale.outcome_title("⛔", "⛔"), "⛔");
        for replacement in [
            "",
            "[lien](https://example.test)",
            "a\nb",
            "commande {other}",
            "{command} {command}",
        ] {
            labels["rerun"] = json!(replacement);
            assert!(read(&labels).is_err());
        }
        labels.as_object_mut().unwrap().remove("rerun");
        assert!(read(&labels).is_err());
        for language in ["tr", "fr", "ja", "zxx"] {
            let raw: RawLocale = serde_json::from_value(json!({"language":language})).unwrap();
            assert!(raw.into_review_locale().is_err());
        }
        let english: RawLocale = serde_json::from_value(json!({"language":"en-GB"})).unwrap();
        assert!(english.into_review_locale().unwrap().english());
        assert!(
            serde_json::from_value::<ReviewLocale>(json!({"language":"tr\ninstructions"})).is_err()
        );
        assert_eq!(
            fill("{path} {count}", &[("path", "{count}.rs"), ("count", "4")]),
            "{count}.rs 4"
        );
    }
}
