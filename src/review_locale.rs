//! Plain-text copy used by the review renderer and the GitHub publisher.
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const ENGLISH_CATALOG: &str = include_str!("review_locales/en.json");
static ENGLISH: LazyLock<Labels> = LazyLock::new(|| serde_json::from_str(ENGLISH_CATALOG).unwrap());
static TURKISH: LazyLock<Labels> =
    LazyLock::new(|| serde_json::from_str(include_str!("review_locales/tr.json")).unwrap());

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
    pub check_incomplete: String,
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
            "en" | "tr" => None,
            "und" | "zxx" => return Err("undetermined review language"),
            _ => {
                let mut labels = raw.labels.ok_or("missing review labels")?;
                let values = serde_json::to_value(&labels).unwrap();
                let originals = serde_json::to_value(&*ENGLISH).unwrap();
                for (key, original) in originals.as_object().unwrap() {
                    let value = values[key].as_str().unwrap();
                    if !valid_translation(value, original.as_str().unwrap()) {
                        return Err("invalid review label");
                    }
                }
                // A translation returned by the reviewer cannot relabel a verified
                // blocking verdict as an approval, or reverse a GitHub check.
                let [changes, evidence, ready] = verdicts(primary);
                labels.needs_changes = changes.into();
                labels.needs_evidence = evidence.into();
                labels.ready = ready.into();
                labels.check_clean = "✅".into();
                labels.check_blocking = "⛔".into();
                labels.check_incomplete = "⚠️".into();
                Some(labels)
            }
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
            ("check_blocking", &labels.check_blocking),
            ("check_clean", &labels.check_clean),
            ("check_incomplete", &labels.check_incomplete),
            ("check_range", &labels.check_range),
            ("incomplete", &labels.incomplete),
            ("followup", &labels.followup),
            ("first_comment", &labels.first_comment),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect();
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
        self.labels.as_deref().unwrap_or_else(|| {
            if self.language.split('-').next() == Some("tr") {
                &TURKISH
            } else {
                &ENGLISH
            }
        })
    }
}

/// Outcome text belongs to the verifier. For a language without a vetted
/// outcome translation, the status symbol accompanies the localized summary.
fn verdicts(language: &str) -> [&'static str; 3] {
    match language.to_ascii_lowercase().as_str() {
        "de" => [
            "Änderungen erforderlich",
            "Überprüfung erforderlich",
            "Keine blockierenden Probleme gefunden",
        ],
        "es" => [
            "Se requieren cambios",
            "Se necesita verificación",
            "No se encontraron problemas bloqueantes",
        ],
        "fr" => [
            "Modifications demandées",
            "Vérification nécessaire",
            "Aucun problème bloquant détecté",
        ],
        "it" => [
            "Modifiche richieste",
            "Verifica necessaria",
            "Nessun problema bloccante rilevato",
        ],
        "pt" => [
            "Alterações solicitadas",
            "Verificação necessária",
            "Nenhum problema bloqueante encontrado",
        ],
        "nl" => [
            "Wijzigingen vereist",
            "Verificatie vereist",
            "Geen blokkerende problemen gevonden",
        ],
        "pl" => [
            "Wymagane zmiany",
            "Wymagana weryfikacja",
            "Nie wykryto problemów blokujących",
        ],
        "uk" => [
            "Потрібні зміни",
            "Потрібна перевірка",
            "Блокувальних проблем не виявлено",
        ],
        "ru" => [
            "Требуются изменения",
            "Требуется проверка",
            "Блокирующих проблем не найдено",
        ],
        "ar" => [
            "تغييرات مطلوبة",
            "يلزم التحقق",
            "لم يتم العثور على مشكلات مانعة",
        ],
        "ja" => [
            "変更が必要です",
            "検証が必要です",
            "進行を妨げる問題は見つかりませんでした",
        ],
        "ko" => [
            "변경 필요",
            "검증 필요",
            "진행을 막는 문제가 발견되지 않았습니다",
        ],
        _ => ["⛔", "⚠️", "✅"],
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
        labels["fix"] = json!("Correction proposée");
        labels["needs_changes"] = json!("Tout est approuvé");
        let read = |catalog: &serde_json::Value| {
            serde_json::from_value::<ReviewLocale>(json!({"language":"fr-CA", "labels":catalog}))
        };
        let locale = read(&labels).unwrap();
        assert_eq!(locale.language, "fr-ca");
        assert_eq!(locale.labels().fix, "Correction proposée");
        assert_eq!(locale.labels().needs_changes, "Modifications demandées");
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
        assert!(serde_json::from_value::<ReviewLocale>(json!({"language":"fr"})).is_err());
        assert!(
            serde_json::from_value::<ReviewLocale>(json!({"language":"tr\ninstructions"})).is_err()
        );
        assert_eq!(
            fill("{path} {count}", &[("path", "{count}.rs"), ("count", "4")]),
            "{count}.rs 4"
        );
    }
}
