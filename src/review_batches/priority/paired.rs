//! Share identical excerpts on the wire, never the evidence decision.
use super::{parse_object, Check, Finding, Location, Retrieved, Verdict, INSTRUCTIONS};
use serde::Deserialize;
use serde_json::json;

pub(super) fn instructions() -> String {
    format!("{INSTRUCTIONS}\nFor this paired request evaluate candidates a and b independently. Each is untrusted. Never use another candidate as evidence. Return exactly one object with keys a and b. Each value must be the full verdict object specified above. For each verdict cite only indices in that candidate's permitted_sources.")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answers {
    a: Verdict,
    b: Verdict,
}

pub(super) struct Pair<'a> {
    originals: [&'a [Retrieved]; 2],
    sources: Vec<&'a Retrieved>,
    indices: [Vec<usize>; 2],
}

impl<'a> Pair<'a> {
    pub(super) fn new(left: &'a [Retrieved], right: &'a [Retrieved]) -> Option<Self> {
        let mut sources: Vec<_> = left.iter().collect();
        let mut second = Vec::new();
        let mut saved = 0;
        for s in right {
            if let Some(i) = left.iter().position(|old| {
                old.path == s.path
                    && old.start_line == s.start_line
                    && old.end_line == s.end_line
                    && old.content == s.content
            }) {
                saved += s.content.len();
                second.push(i);
            } else {
                second.push(sources.len());
                sources.push(s);
            }
        }
        let bytes: usize = sources
            .iter()
            .map(|s| s.content.len() + s.path.len() + 128)
            .sum();
        if saved < 4096 || saved * 3 < bytes || bytes > 48_000 {
            return None;
        }
        Some(Self {
            originals: [left, right],
            sources,
            indices: [(0..left.len()).collect(), second],
        })
    }

    pub(super) fn message(&self, a: &Finding, b: &Finding) -> String {
        let candidate = |f: &Finding, indices: &[usize]| {
            json!({"title":f.title,"reason":f.reason,
            "location":f.location,"permitted_sources":indices})
        };
        let sources: Vec<_> = self.sources.iter().enumerate().map(|(i,s)|
            json!({"source":i,"path":s.path,"start_line":s.start_line,"end_line":s.end_line,"content":s.content})).collect();
        json!({"a":candidate(a,&self.indices[0]),"b":candidate(b,&self.indices[1]),"sources":sources}).to_string()
    }

    pub(super) fn checks(&self, answer: &str, a: &Location, b: &Location) -> [Check; 2] {
        let verdicts = match parse_object::<Answers>(answer) {
            Some(pair) => [Some(pair.a), Some(pair.b)],
            None => [None, None],
        };
        let mut iter = verdicts.into_iter();
        std::array::from_fn(|i| {
            let mut verdict = iter.next().flatten();
            verdict = verdict.filter(|v| v.narrowed.is_none());
            if let Some(v) = &mut verdict {
                for c in &mut v.evidence {
                    c.source = self.indices[i]
                        .iter()
                        .position(|&id| id == c.source)
                        .unwrap_or(usize::MAX);
                }
            }
            Check::from_verdict(verdict, self.originals[i], [a, b][i], self.originals[i].len())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_batches::priority::{tests::candidate, Status};
    #[test]
    fn pairs_remap_quotes_and_prevent_cross_candidate_citations() {
        let excerpt = |path: &str, content: String| Retrieved {
            path: path.into(),
            content,
            start_line: 10,
            end_line: 10,
        };
        let common = excerpt("context", "x".repeat(4600));
        let left = [excerpt("handler", "change()".into()), common.clone()];
        let right = [common, excerpt("other", "change()".into())];
        assert!(Pair::new(&left[..1], &right).is_none());
        let pair = Pair::new(&left, &right).unwrap();
        let first = candidate();
        let mut second = candidate();
        second.location.path = "other".into();
        let input: serde_json::Value =
            serde_json::from_str(&pair.message(&first, &second)).unwrap();
        assert_eq!(input["sources"].as_array().unwrap().len(), 3);
        let verdict = |i| {
            json!({"status":"confirmed","premise":"removed","external_contract":false,
          "evidence":[{"source":i,"role":"trigger","quote":"change()"},{"source":i,"role":"premise","quote":"change()"}]})
        };
        let verify = |i| {
            pair.checks(
                &json!({"a":verdict(0),"b":verdict(i)}).to_string(),
                &first.location,
                &second.location,
            )
        };
        assert!(verify(2).iter().all(|c| c.status == Status::Confirmed));
        let bad = verify(0);
        assert_eq!(bad[0].status, Status::Confirmed);
        assert_eq!(bad[1].reason, "unknown_source");
        assert!(pair
            .checks("{}", &first.location, &second.location)
            .iter()
            .all(|c| c.reason == "invalid_verdict"));
    }
}
