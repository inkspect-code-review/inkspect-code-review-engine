//! Content-addressed PR document vectors. No source or path in the payload.
//! The caller always reconstructs membership and excerpts from its trusted diff.
use super::*;
use crate::retrieval::{qdrant::Qdrant, Schema};
const LIFETIME: u64 = 86_400;
const MIN_REMAINING: u64 = 3_600;

#[derive(Default)]
pub(super) struct Totals {
    hits: usize,
    misses: usize,
}
impl Totals {
    pub fn add(&mut self, page: &Page) {
        self.misses += page.embedded;
        self.hits += page.ids.len() - page.embedded;
    }
    pub fn record(&self) -> Result<()> {
        crate::telemetry::record(
            json!({"kind":"review.pr_vectors","reused":self.hits,"embedded":self.misses}),
        )
    }
}

pub(super) struct Page {
    pub ids: Vec<String>,
    pub vectors: Vec<Vec<f32>>,
    embedded: usize,
}

fn key(ns: &Namespace, schema: &Schema, model: &str, input: &str) -> String {
    point_id(&GoJson::Array(vec![
        GoJson::s("review-document-v1"),
        ns.go_json(),
        schema.go_json(),
        GoJson::s(model),
        GoJson::s(input),
    ]))
}
fn invalid() -> crate::error::EngineError {
    err(Code::Retrieval, "invalid PR vector cache response")
}

fn valid(v: &[f32], schema: &Schema) -> bool {
    v.len() == schema.dimensions as usize
        && v.iter().all(|n| n.is_finite())
        && v.iter().any(|n| *n != 0.)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn page(
    db: &Qdrant,
    ns: &Namespace,
    schema: &Schema,
    model: &str,
    provider: &impl DocumentVectors,
    route: &str,
    batch: &[Part],
    now: u64,
    need_vectors: bool,
) -> Result<Page> {
    let ids: Vec<_> = batch
        .iter()
        .map(|p| key(ns, schema, model, &p.input))
        .collect();
    let _guard = indexer::shared_page_lock(ns, schema).await?;
    let unique = ids.iter().collect::<std::collections::BTreeSet<_>>();
    let rows = db
        .post(
            &format!("{route}/points"),
            &json!({"ids":unique,"with_payload":true,"with_vector":need_vectors}),
        )
        .await?;
    let mut saved = HashMap::new();
    for row in rows.as_array().ok_or_else(invalid)? {
        let id = row["id"].as_str().ok_or_else(invalid)?.to_owned();
        if !ids.contains(&id) || saved.contains_key(&id) {
            return Err(invalid());
        }
        let payload = &row["payload"];
        if payload["kind"] != "review_document_v1"
            || payload["expires"].as_u64().unwrap_or_default() <= now + MIN_REMAINING
        {
            continue;
        }
        let v = if need_vectors {
            let v: Vec<f32> =
                serde_json::from_value(row["vector"].clone()).map_err(|_| invalid())?;
            if !valid(&v, schema) {
                return Err(invalid());
            }
            v
        } else {
            vec![]
        };
        saved.insert(id, v);
    }
    let mut pending = Vec::new();
    let mut inputs = Vec::new();
    for (id, part) in ids.iter().zip(batch) {
        if !saved.contains_key(id) && !pending.contains(id) {
            pending.push(id.clone());
            inputs.push(part.input.clone());
        }
    }
    if !pending.is_empty() {
        let vectors = provider.documents(&inputs).await?;
        if vectors.len() != pending.len() || vectors.iter().any(|v| !valid(v, schema)) {
            return Err(invalid());
        }
        let mut points = Vec::new();
        for (id, v) in pending.iter().zip(vectors) {
            points.push(json!({"id":id,"vector":v,"payload":{"kind":"review_document_v1","expires":now+LIFETIME}}));
            saved.insert(id.clone(), v);
        }
        completed(
            db.put(
                &format!("{route}/points?wait=true"),
                &json!({"points":points}),
            )
            .await?,
        )?;
    }
    let vectors = if need_vectors {
        ids.iter().map(|id| saved[id].clone()).collect()
    } else {
        vec![]
    };
    Ok(Page {
        ids,
        vectors,
        embedded: pending.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_embedding_input_and_owner_determine_membership() {
        let mut ns = Namespace {
            tenant: "first".into(),
            repository: "one".into(),
        };
        let schema = Schema::cohere(3);
        let id = key(&ns, &schema, "model", "a");
        assert_eq!(id, key(&ns, &schema, "model", "a"));
        assert_ne!(id, key(&ns, &schema, "model", "a\n"));
        assert_ne!(id, key(&ns, &schema, "different", "a"));
        assert_ne!(id, key(&ns, &Schema::cohere(4), "model", "a"));
        ns.repository = "two".into();
        assert_ne!(id, key(&ns, &schema, "model", "a"));
        ns.repository = "one".into();
        ns.tenant = "second".into();
        assert_ne!(id, key(&ns, &schema, "model", "a"));
    }
}
