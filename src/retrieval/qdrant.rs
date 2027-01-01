//! Qdrant storage for immutable repository chunks and published snapshot manifests.
//! Both legacy single-snapshot indexes and incremental manifests are readable.
//! Connection credentials come from the worker environment.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::hash::GoJson;
use super::{chunk_point_id, Chunk, Namespace, Schema};
use crate::error::{err, Code, Result};

const MANIFEST_PREFIX: &str = "manifest";
const POINT_RETRY_MS: &[u64] = &[100, 200, 400];

#[cfg(test)]
#[path = "review_pipeline_tests.rs"]
mod review_pipeline_tests;

#[cfg(test)]
#[path = "qdrant_write_tests.rs"]
mod qdrant_write_tests;

/// Resolved manifest describing the current index snapshot for a repository.
#[derive(Default)]
pub struct Manifest {
    pub snapshot: String,
    pub revision: Option<crate::domain::SourceRevision>,
    /// Absent on older indexes, whose points all share the same snapshot ID.
    pub files: Option<SnapshotFiles>,
}

pub type SnapshotFiles = BTreeMap<String, IndexedFile>;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct IndexedFile {
    pub blob: String,
    pub text: bool,
    #[serde(default)]
    pub checked_limit: u64,
    pub input_bytes: usize,
    /// Content/location key -> immutable Qdrant point, possibly from an earlier commit.
    pub points: BTreeMap<String, String>,
}

impl Manifest {
    fn membership_filter(&self, path: Option<&str>) -> serde_json::Value {
        match &self.files {
            None => serde_json::json!({"key":"snapshot","match":{"value":self.snapshot}}),
            Some(files) => {
                let ids: Vec<_> = files.iter().filter(|(p, _)| path.is_none_or(|wanted| wanted == p.as_str()))
                    .flat_map(|(_, file)| file.points.values()).collect();
                serde_json::json!({"has_id":ids})
            }
        }
    }

    fn contains(&self, path: &str, key: &str, id: &str) -> bool {
        self.files.as_ref().is_none_or(|files| {
            files.get(path).and_then(|f| f.points.get(key)).is_some_and(|expected| expected == id)
        })
    }
}


pub struct Qdrant {
    endpoint: String,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl Qdrant {
    #[cfg(test)]
    pub(super) fn disposable() -> Self {
        let endpoint=std::env::var("INKSPECT_TEST_QDRANT_URL").unwrap();
        Self::test_server(endpoint)
    }

    #[cfg(test)]
    pub(crate) fn test_server(endpoint: String) -> Self {
        assert!(endpoint.starts_with("http://127.0.0.1:"));
        Self {endpoint,api_key:None,client:reqwest::Client::new()}
    }

    /// Build from environment. Enforces the same endpoint rules as the Go
    /// engine: https, or http only for loopback hosts.
    pub fn from_env() -> Result<Qdrant> {
        let endpoint =
            std::env::var("INKSPECT_QDRANT_URL").unwrap_or_else(|_| "http://127.0.0.1:6333".into());
        let parsed = reqwest::Url::parse(&endpoint)
            .map_err(|_| err(Code::Retrieval, "invalid qdrant endpoint"))?;
        let host = parsed.host_str().unwrap_or("");
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "::1");
        let ok = match parsed.scheme() {
            "https" => true,
            "http" => loopback,
            _ => false,
        };
        if !ok || parsed.query().is_some() {
            return Err(err(Code::Retrieval, "unsupported qdrant endpoint"));
        }
        let api_key = std::env::var("INKSPECT_QDRANT_API_KEY").ok().filter(|k| !k.is_empty());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| err(Code::Retrieval, "qdrant client build failed"))?;
        Ok(Qdrant {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            api_key,
            client,
        })
    }

    fn collection_route(&self, schema: &Schema) -> String {
        format!("/collections/{}", schema.collection())
    }

    pub(super) async fn post<B: serde::Serialize>(&self, route: &str, body: &B) -> Result<serde_json::Value> {
        let mut req = self
            .client
            .post(format!("{}{}", self.endpoint, route))
            .json(body);
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let res = req
            .send()
            .await
            .map_err(|_| err(Code::Retrieval, "qdrant unavailable"))?;
        let status = res.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(serde_json::Value::Null);
        }
        if !status.is_success() {
            let detail = res.text().await.unwrap_or_default();
            tracing::debug!(route, %status, "qdrant request failed: {}", detail.chars().take(400).collect::<String>());
            return Err(err(Code::Retrieval, "qdrant request failed"));
        }
        let envelope: QdrantEnvelope = res
            .json()
            .await
            .map_err(|_| err(Code::Retrieval, "qdrant response decode failed"))?;
        if envelope.status != "ok" {
            return Err(err(Code::Retrieval, "qdrant status not ok"));
        }
        Ok(envelope.result)
    }

    /// Fetch the repository manifest point. Returns None when no index exists.
    pub fn manifest(&self, ns: &Namespace, schema: &Schema) -> Result<Option<Manifest>> {
        self.read_manifest(ns, schema, Self::manifest_id(ns, schema), "manifest")
    }

    // A review cache is only a source of path + blob hints. It must never
    // be resolved by active or archived snapshot lookups.
    pub(super) fn review_cache_id(ns: &Namespace, schema: &Schema, base: &str) -> String {
        super::hash::point_id(&GoJson::Array(vec![GoJson::s("review-cache-v1"),
            ns.go_json(), schema.go_json(), GoJson::s(base)]))
    }

    pub(super) fn review_cache(&self, ns: &Namespace, schema: &Schema, base: &str) -> Result<Option<Manifest>> {
        self.read_manifest(ns, schema, Self::review_cache_id(ns, schema, base), "review_cache")
    }

    fn archive_id(ns: &Namespace, schema: &Schema, snapshot: &str) -> String {
        super::hash::point_id(&GoJson::Array(vec![GoJson::s("stale-manifest"),
            ns.go_json(), schema.go_json(), GoJson::s(snapshot)]))
    }

    /// An older PR can still use its exact base after a default branch refresh.
    pub(super) fn archived_manifest(&self, ns: &Namespace, schema: &Schema, snapshot: &str) -> Result<Option<Manifest>> {
        self.read_manifest(ns, schema, Self::archive_id(ns, schema, snapshot), "snapshot_manifest")
    }

    fn read_manifest(&self, ns: &Namespace, schema: &Schema, id: String, expected_kind: &str) -> Result<Option<Manifest>> {
        let route = format!("{}/points", self.collection_route(schema));
        let body = serde_json::json!({
            "ids": [id],
            "with_payload": true,
            "with_vector": false,
        });
        let result = block_on(self.post(&route, &body))?;
        if result.is_null() {
            return Ok(None);
        }
        let points: Vec<RawPoint> = serde_json::from_value(result)
            .map_err(|_| err(Code::Retrieval, "manifest decode failed"))?;
        let point = match points.into_iter().next() {
            Some(p) => p,
            None => return Ok(None),
        };
        let kind = point.payload.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let snapshot = point
            .payload
            .get("snapshot")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if kind != expected_kind || snapshot.is_empty() {
            return Err(err(Code::Retrieval, "invalid manifest payload"));
        }
        let files = if let Some(count)=point.payload.get("file_pages") {
            let pages=count.as_array().filter(|p|p.len()<=1_000_000).ok_or_else(||err(Code::Retrieval,"invalid manifest pages"))?;
            let mut files=SnapshotFiles::new();
            for page in pages {
                let hash=page.as_str().ok_or_else(||err(Code::Retrieval,"invalid manifest page key"))?;
                let id=Self::page_id(ns,schema,snapshot,hash);
                let raw=block_on(self.post(&route,&serde_json::json!({"ids":[id],"with_payload":true,"with_vector":false})))?;
                let payload=&raw[0]["payload"];
                if raw[0]["id"]!=id || payload["snapshot"]!=snapshot { return Err(err(Code::Retrieval,"missing manifest page")); }
                let batch:SnapshotFiles=serde_json::from_value(payload["files"].clone()).map_err(|_|err(Code::Retrieval,"invalid manifest page"))?;
                files.extend(batch);
            }
            Some(files)
        } else {
            point.payload.get("files_v1").filter(|v| !v.is_null()).cloned().map(serde_json::from_value).transpose()
                .map_err(|_| err(Code::Retrieval,"invalid snapshot file map"))?
        };
        Ok(Some(Manifest {
            snapshot: snapshot.to_string(),
            files,
            revision: point.payload.get("revision").cloned().map(serde_json::from_value).transpose()
                .map_err(|_| err(Code::Retrieval, "invalid manifest revision"))?,
        }))
    }

    /// Vector search within the pinned snapshot. Enforces the full scope filter
    /// (kind, namespace, schema, snapshot) exactly like the Go engine.
    pub fn query(
        &self,
        ns: &Namespace,
        schema: &Schema,
        manifest: &Manifest,
        vector: &[f32],
        limit: usize,
    ) -> Result<Vec<Chunk>> {
        Ok(self.query_inner(ns, schema, manifest, vector, limit, false)?.into_iter().map(|(chunk, _)| chunk).collect())
    }

    /// Inspection samples files, so a long generated file cannot occupy the
    /// entire candidate budget. Uses the existing payload; no re-index needed.
    pub fn query_files(
        &self, ns: &Namespace, schema: &Schema, manifest: &Manifest,
        vector: &[f32], limit: usize,
    ) -> Result<Vec<Chunk>> {
        Ok(self.query_inner(ns, schema, manifest, vector, limit, true)?.into_iter().map(|(chunk, _)| chunk).collect())
    }

    pub(super) fn query_inner(
        &self, ns: &Namespace, schema: &Schema, manifest: &Manifest,
        vector: &[f32], limit: usize, grouped: bool,
    ) -> Result<Vec<(Chunk, f64)>> {
        if manifest.files.as_ref().is_some_and(|files| files.values().all(|f| f.points.is_empty())) {
            return Ok(Vec::new());
        }
        let filter = serde_json::json!({
            "must": [
                {"key": "kind", "match": {"value": "chunk"}},
                {"key": "namespace.tenant", "match": {"value": ns.tenant}},
                {"key": "namespace.repository", "match": {"value": ns.repository}},
                {"key": "embedding_schema.model", "match": {"value": schema.model}},
                {"key": "embedding_schema.version", "match": {"value": schema.version}},
                {"key": "embedding_schema.dimensions", "match": {"value": schema.dimensions}},
                manifest.membership_filter(None),
            ]
        });
        let route = format!("{}/points/query{}", self.collection_route(schema), if grouped { "/groups" } else { "" });
        let mut body = serde_json::json!({
            "query": vector,
            "filter": filter,
            "limit": limit,
            "with_payload": true,
            "with_vector": false,
        });
        if grouped {
            body["group_by"] = serde_json::json!("chunk.path");
            body["group_size"] = serde_json::json!(1);
        }
        let ids=body["filter"]["must"][6]["has_id"].as_array().filter(|ids|ids.len()>8192).cloned();
        let mut points=Vec::new();
        let batches=ids.as_ref().map_or(1,|all|all.len().div_ceil(8192));
        for page in 0..batches {
            if let Some(all)=&ids {
                body["filter"]["must"][6]["has_id"]=serde_json::json!(all[page*8192..all.len().min((page+1)*8192)]);
            }
            let result=block_on(self.post(&route,&body))?;
            if result.is_null(){continue;}
            let batch=query_points(result,grouped,limit)?;
            if batch.len()>limit{return Err(err(Code::Retrieval,"query returned too many points"));}
            points.extend(batch);
        }
        if batches>1 {
            points.sort_by(|a,b|b.score.total_cmp(&a.score).then_with(||a.id.cmp(&b.id)));
            if grouped {
                let mut seen=std::collections::HashSet::new();
                points.retain(|p|seen.insert(p.payload["chunk"]["path"].as_str().unwrap_or("").to_owned()));
            }
            points.truncate(limit);
        }

        let mut chunks = Vec::with_capacity(points.len());
        for p in points {
            let payload = p.payload;
            if payload.get("kind").and_then(|v| v.as_str()) != Some("chunk") {
                return Err(err(Code::Retrieval, "non-chunk in query scope"));
            }
            let chunk_obj = payload
                .get("chunk")
                .ok_or_else(|| err(Code::Retrieval, "payload missing chunk"))?;
            let content = payload
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let chunk = Chunk {
                key: field_str(chunk_obj, "key")?,
                path: field_str(chunk_obj, "path")?,
                start_line: field_u32(chunk_obj, "start_line")?,
                end_line: field_u32(chunk_obj, "end_line")?,
                file_sha256: chunk_obj
                    .get("file_sha256")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                content,
            };
            // Validate the id matches the Go-derived chunk point id.
            let origin = if manifest.files.is_some() { field_str(&payload, "snapshot")? } else { manifest.snapshot.clone() };
            let expected = chunk_point_id(ns, schema, &origin, &chunk.key);
            if p.id != expected || !manifest.contains(&chunk.path, &chunk.key, &p.id) {
                return Err(err(Code::Retrieval, "chunk point id mismatch"));
            }
            chunks.push((chunk, p.score));
        }
        Ok(chunks)
    }

    /// Read an exact cited chunk from the saved snapshot without GitHub.
    pub fn source(&self, ns: &Namespace, schema: &Schema, manifest: &Manifest, path: &str, start: u32, end: u32) -> Result<Option<String>> {
        if manifest.files.as_ref().is_some_and(|files| files.get(path).is_none_or(|f| f.points.is_empty())) {
            return Ok(None);
        }
        let route = format!("{}/points/scroll", self.collection_route(schema));
        let body = serde_json::json!({"limit": 1, "with_payload": true, "with_vector": false,
            "filter": {"must": [
                {"key":"kind","match":{"value":"chunk"}},
                {"key":"namespace.tenant","match":{"value":ns.tenant}},
                {"key":"namespace.repository","match":{"value":ns.repository}},
                {"key":"embedding_schema.model","match":{"value":schema.model}},
                {"key":"embedding_schema.version","match":{"value":schema.version}},
                {"key":"embedding_schema.dimensions","match":{"value":schema.dimensions}},
                manifest.membership_filter(Some(path)),
                {"key":"chunk.path","match":{"value":path}},
                {"key":"chunk.start_line","match":{"value":start}},
                {"key":"chunk.end_line","match":{"value":end}}
            ]}});
        let result = block_on(self.post(&route, &body))?;
        if result.is_null() { return Ok(None); }
        let result: QueryResult = serde_json::from_value(result).map_err(|_| err(Code::Retrieval, "source decode failed"))?;
        if result.points.len() > 1 { return Err(err(Code::Retrieval, "too many source chunks")); }
        let Some(point) = result.points.into_iter().next() else { return Ok(None); };
        let chunk = Chunk {key:field_str(&point.payload["chunk"],"key")?,path:path.into(),start_line:start,end_line:end,
            file_sha256:String::new(),content:field_str(&point.payload,"content")?};
        let origin = if manifest.files.is_some() { field_str(&point.payload, "snapshot")? } else { manifest.snapshot.clone() };
        if !manifest.contains(path, &chunk.key, &point.id) || point.payload["kind"] != "chunk" || point.payload["chunk"]["path"] != path
            || point.payload["chunk"]["start_line"] != start || point.payload["chunk"]["end_line"] != end
            || chunk.key != chunk.computed_key() || point.id != chunk_point_id(ns,schema,&origin,&chunk.key) {
            return Err(err(Code::Retrieval, "saved source integrity failed"));
        }
        Ok(Some(chunk.content))
    }

    // ---- Write path (repository indexing) --------------------------------
    //
    pub(super) async fn put(&self, route: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.put_with_backoff(route, body, &[]).await
    }

    // PR points are keyed by content or by review scope. Replaying the same
    // batch after a lost response never repeats embedding or moves a manifest.
    pub(super) async fn put_review_points(
        &self, collection: &str, points: Vec<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.put_with_backoff(
            &format!("{collection}/points?wait=true"),
            &serde_json::json!({"points":points}),
            POINT_RETRY_MS,
        ).await
    }

    async fn put_with_backoff(
        &self, route: &str, body: &serde_json::Value, delays_ms: &[u64],
    ) -> Result<serde_json::Value> {
        let url = format!("{}{}", self.endpoint, route);
        let mut delays = delays_ms.iter();
        let bytes = loop {
            let mut req = self.client.put(&url).json(body);
            if let Some(key) = &self.api_key {
                req = req.header("api-key", key);
            }
            let retryable = match req.send().await {
                Ok(res) if res.status() == reqwest::StatusCode::NOT_FOUND => {
                    return Ok(serde_json::Value::Null);
                }
                Ok(res) if !delays_ms.is_empty()
                    && matches!(res.status().as_u16(), 408 | 502 | 503 | 504)
                    && !res.headers().contains_key(reqwest::header::RETRY_AFTER) => true,
                Ok(res) if !res.status().is_success() => {
                    return Err(err(Code::Retrieval, "qdrant put failed"));
                }
                Ok(res) => match res.bytes().await {
                    Ok(bytes) => break bytes,
                    // A body read can fail after a successful HTTP header.
                    // Only parse JSON after receiving the complete body.
                    Err(_) => true,
                },
                Err(e) => e.is_request() || e.is_timeout() || e.is_body(),
            };
            let Some(&delay) = delays.next().filter(|_| retryable) else {
                return Err(err(Code::Retrieval, "qdrant unavailable"));
            };
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        };
        let envelope: QdrantEnvelope = serde_json::from_slice(&bytes)
            .map_err(|_| err(Code::Retrieval, "qdrant response decode failed"))?;
        if envelope.status != "ok" {
            return Err(err(Code::Retrieval, "qdrant status not ok"));
        }
        Ok(envelope.result)
    }

    async fn get_collection(&self, route: &str) -> Result<Option<serde_json::Value>> {
        let mut req = self
            .client
            .get(format!("{}{}", self.endpoint, route));
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let res = req
            .send()
            .await
            .map_err(|_| err(Code::Retrieval, "qdrant unavailable"))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(err(Code::Retrieval, "qdrant collection read failed"));
        }
        let envelope: QdrantEnvelope = res
            .json()
            .await
            .map_err(|_| err(Code::Retrieval, "qdrant response decode failed"))?;
        Ok(Some(envelope.result))
    }

    /// Ensure the collection exists with the exact size/distance/metadata the Go
    /// engine requires. Creates it if missing (create=true).
    pub async fn ensure(&self, schema: &Schema) -> Result<()> {
        self.ensure_at(schema, &self.collection_route(schema)).await
    }

    pub(super) async fn ensure_at(&self, schema: &Schema, route: &str) -> Result<()> {
        if let Some(cfg) = self.get_collection(route).await? {
            let size = cfg
                .pointer("/config/params/vectors/size")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let distance = cfg
                .pointer("/config/params/vectors/distance")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if size != schema.dimensions || distance != "Cosine" {
                return Err(err(Code::Retrieval, "collection schema mismatch"));
            }
            return Ok(());
        }
        // Create, then re-check.
        let body = serde_json::json!({
            "vectors": {"size": schema.dimensions, "distance": "Cosine"},
            "metadata": {"inkspect_embedding": {
                "version": schema.version,
                "model": schema.model,
                "dimensions": schema.dimensions,
                "normalize": schema.normalize,
            }},
        });
        if let Err(e) = self.put(route, &body).await {
            // Another worker may have created this collection concurrently.
            let concurrent = self.get_collection(route).await?;
            if !concurrent.is_some_and(|cfg| cfg.pointer("/config/params/vectors/size").and_then(|v|v.as_i64()) == Some(schema.dimensions)
                && cfg.pointer("/config/params/vectors/distance").and_then(|v|v.as_str()) == Some("Cosine")) { return Err(e); }
        }
        Ok(())
    }

    /// Upsert points (chunk or manifest). Each `point` is a full JSON object
    /// `{id, vector, payload}`. Waits for completion.
    pub async fn upsert(&self, schema: &Schema, points: Vec<serde_json::Value>) -> Result<()> {
        // Point upsert is PUT; POST /points is the "retrieve by ids" endpoint.
        let route = format!("{}/points?wait=true", self.collection_route(schema));
        // A lost response can follow a successful write. Only immutable chunks
        // can be replayed here. A manifest retry could overwrite a newer index.
        let chunks = !points.is_empty() && points.iter().all(|p| {
            p["payload"]["kind"] == "chunk" && p["id"].as_str().is_some_and(|id| !id.is_empty())
        });
        let body = serde_json::json!({ "points": points });
        let delays = if chunks { POINT_RETRY_MS } else { &[] };
        let result = self.put_with_backoff(&route, &body, delays).await?;
        if result.get("status").and_then(|v| v.as_str()) != Some("completed") {
            return Err(err(Code::Retrieval, "qdrant write incomplete"));
        }
        Ok(())
    }

    fn page_id(ns:&Namespace,schema:&Schema,snapshot:&str,page:&str)->String {
        super::hash::point_id(&GoJson::Array(vec![GoJson::s("manifest-page-v1"),ns.go_json(),schema.go_json(),
            GoJson::s(snapshot),GoJson::s(page.to_string())]))
    }

    pub(super) async fn attach_files(&self,ns:&Namespace,schema:&Schema,snapshot:&str,manifest:&mut serde_json::Value,files:&SnapshotFiles)->Result<()> {
        if files.len()<512 && files.values().map(|f|f.points.len()).sum::<usize>()<8_192 {
            manifest["payload"]["files_v1"]=serde_json::json!(files);
            return Ok(());
        }
        let mut entries=files.iter().peekable();
        let mut pages=Vec::new();
        while entries.peek().is_some() {
            let mut page=BTreeMap::new();
            let mut points=0;
            while page.len()<512 && points<8192 {
                let Some((path,file))=entries.next() else {break};
                points+=file.points.len();page.insert(path,file);
            }
            use sha2::{Digest,Sha256};
            let hash=hex::encode(Sha256::digest(serde_json::to_vec(&page).map_err(|_|err(Code::Retrieval,"invalid manifest page"))?));
            self.upsert(schema,vec![serde_json::json!({"id":Self::page_id(ns,schema,snapshot,&hash),
                "vector":vec![0.0f32;schema.dimensions as usize],
                "payload":{"kind":"manifest_page","namespace":{"tenant":ns.tenant,"repository":ns.repository},"snapshot":snapshot,"files":page}})]).await?;
            pages.push(hash);
        }
        manifest["payload"]["file_pages"]=serde_json::json!(pages);
        Ok(())
    }

    /// Point IDs bind the tenant, repository, schema, revision snapshot and chunk key.
    pub async fn saved_chunk_ids(&self, schema: &Schema, ids: &[String]) -> Result<std::collections::HashSet<String>> {
        let route = format!("{}/points", self.collection_route(schema));
        let mut saved = std::collections::HashSet::new();
        for batch in ids.chunks(256) {
            let result = self.post(&route, &serde_json::json!({
                "ids": batch, "with_payload": false, "with_vector": false
            })).await?;
            let points = result.as_array().ok_or_else(|| err(Code::Retrieval, "invalid checkpoint response"))?;
            for point in points {
                let id = field_str(point, "id")?;
                if !batch.contains(&id) { return Err(err(Code::Retrieval, "unexpected checkpoint point")); }
                saved.insert(id);
            }
        }
        Ok(saved)
    }

    /// Preserve the previous complete manifest before replacing the active pointer.
    pub async fn archive_previous(&self, ns: &Namespace, schema: &Schema, previous: &Manifest, next: &str) -> Result<()> {
        if previous.snapshot == next { return Ok(()); }
        let id = Self::archive_id(ns, schema, &previous.snapshot);
        self.upsert(schema, vec![serde_json::json!({
            "id": id, "vector": vec![0.0f32; schema.dimensions as usize],
            "payload": { "kind": "snapshot_manifest", "freshness": "stale", "snapshot": previous.snapshot,
                "revision": previous.revision, "files_v1": previous.files, "namespace": {"tenant": ns.tenant, "repository": ns.repository} }
        })]).await
    }

    /// The manifest point id, matching Go `pointID(["manifest", ns, schema])`.
    pub fn manifest_id(ns: &Namespace, schema: &Schema) -> String {
        super::hash::point_id(&GoJson::Array(vec![
            GoJson::s(MANIFEST_PREFIX),
            ns.go_json(),
            schema.go_json(),
        ]))
    }
}

fn field_str(v: &serde_json::Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| err(Code::Retrieval, "chunk field missing"))
}

fn field_u32(v: &serde_json::Value, key: &str) -> Result<u32> {
    v.get(key)
        .and_then(|x| x.as_u64())
        .map(|n| n as u32)
        .ok_or_else(|| err(Code::Retrieval, "chunk field missing"))
}

#[derive(Deserialize)]
struct QdrantEnvelope {
    #[serde(default)]
    status: String,
    #[serde(default)]
    result: serde_json::Value,
}

#[derive(Deserialize)]
struct RawPoint {
    #[serde(default)]
    score: f64,
    #[serde(default)]
    id: String,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Deserialize)]
struct QueryResult {
    #[serde(default)]
    points: Vec<RawPoint>,
}

/// Bridge the async reqwest calls into the sync trait surface. The pipeline
/// runs inside a Tokio runtime; `block_on` uses a handle to the current one.
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut))
}

// Bound and validate grouped replies before using the existing scope/id checks.
fn query_points(result: serde_json::Value, grouped: bool, limit: usize) -> Result<Vec<RawPoint>> {
    if !grouped {
        let result: QueryResult = serde_json::from_value(result)
            .map_err(|_| err(Code::Retrieval, "query decode failed"))?;
        return Ok(result.points);
    }
    let result: GroupResult = serde_json::from_value(result)
        .map_err(|_| err(Code::Retrieval, "group query decode failed"))?;
    if result.groups.len() > limit {
        return Err(err(Code::Retrieval, "too many candidate files"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut points = Vec::new();
    for group in result.groups {
        if group.hits.len() != 1 || !seen.insert(group.id.clone())
            || group.hits[0].payload.pointer("/chunk/path").and_then(|v| v.as_str()) != Some(group.id.as_str()) {
            return Err(err(Code::Retrieval, "invalid candidate file group"));
        }
        points.extend(group.hits);
    }
    Ok(points)
}

#[derive(Deserialize)]
struct GroupResult { groups: Vec<PointGroup> }
#[derive(Deserialize)]
struct PointGroup { id: String, hits: Vec<RawPoint> }

#[cfg(test)]
mod group_tests {
    use super::*;
    use serde_json::json;
    fn group(path: &str) -> serde_json::Value {
        json!({"id":path,"hits":[{"id":"point","payload":{"chunk":{"path":path}}}]})
    }
    #[tokio::test(flavor="multi_thread", worker_threads=2)]
    async fn grouped_http_query_keeps_repository_snapshot_scope() {
        use std::io::{Read,Write};
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint=format!("http://{}",listener.local_addr().unwrap());
        let ns=Namespace{tenant:"tenant-hash".into(),repository:"repo-hash".into()};
        let schema=Schema::cohere(1024);
        let mut chunk=Chunk{key:"".into(),path:"src/main.ts".into(),start_line:1,end_line:1,file_sha256:"".into(),content:"export const n=1;".into()};
        chunk.key=chunk.computed_key();
        let point=json!({"id":chunk_point_id(&ns,&schema,"snapshot",&chunk.key),"payload":{"kind":"chunk","chunk":{"key":chunk.key,"path":chunk.path,"start_line":1,"end_line":1},"content":chunk.content}});
        let response=json!({"status":"ok","result":{"groups":[{"id":"src/main.ts","hits":[point]}]}}).to_string();
        let server=std::thread::spawn(move||{
            let (mut stream,_)=listener.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut bytes=Vec::new();let mut buffer=[0u8;4096];
            let header_end=loop {
                let n=stream.read(&mut buffer).unwrap();assert!(n>0);bytes.extend_from_slice(&buffer[..n]);
                if let Some(i)=bytes.windows(4).position(|w|w==b"\r\n\r\n"){break i+4;}
            };
            let header=String::from_utf8(bytes[..header_end].to_vec()).unwrap();
            assert!(header.starts_with("POST /collections/inkspect_cohere_embed_v4_1024_v1/points/query/groups "));
            let length=header.lines().find_map(|line|line.to_lowercase().strip_prefix("content-length:").map(|v|v.trim().parse::<usize>().unwrap())).unwrap();
            while bytes.len()<header_end+length {let n=stream.read(&mut buffer).unwrap();assert!(n>0);bytes.extend_from_slice(&buffer[..n]);}
            let body:serde_json::Value=serde_json::from_slice(&bytes[header_end..header_end+length]).unwrap();
            assert_eq!(body["group_by"],"chunk.path");assert_eq!(body["group_size"],1);assert_eq!(body["limit"],40);
            let filters=body["filter"]["must"].as_array().unwrap();
            assert_eq!(filters.len(),7);
            for (key,value) in [("namespace.tenant",json!("tenant-hash")),("namespace.repository",json!("repo-hash")),("snapshot",json!("snapshot")),("kind",json!("chunk")),("embedding_schema.model",json!("cohere.embed-v4:0")),("embedding_schema.version",json!(1)),("embedding_schema.dimensions",json!(1024))] {
                assert!(filters.contains(&json!({"key":key,"match":{"value":value}})));
            }
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",response.len(),response).unwrap();
        });
        let client=Qdrant{endpoint,api_key:None,client:reqwest::Client::new()};
        let result=client.query_files(&ns,&schema,&Manifest {snapshot:"snapshot".into(), ..Default::default()},&[0.1,0.2],40).unwrap();
        assert_eq!(result.len(),1);assert_eq!(result[0].path,"src/main.ts");
        server.join().unwrap();
    }

    #[test]
    fn groups_are_bounded_and_match_the_payload_path() {
        assert_eq!(query_points(json!({"groups":[group("src/main.ts"),group("package-lock.json")]}),true,2).unwrap().len(),2);
        assert!(query_points(json!({"groups":[group("a"),group("a")]}),true,2).is_err());
        assert!(query_points(json!({"groups":[group("a"),group("b")]}),true,1).is_err());
        let mut bad=group("a"); bad["hits"][0]["payload"]["chunk"]["path"]=json!("b");
        assert!(query_points(json!({"groups":[bad]}),true,2).is_err());
        let mut bad=group("a"); bad["hits"]=json!([]);
        assert!(query_points(json!({"groups":[bad]}),true,2).is_err());
    }

    #[tokio::test(flavor="multi_thread", worker_threads=2)]
    async fn saved_sources_read_scoped_content_and_reject_tampering() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let ns = Namespace { tenant:"tenant-hash".into(), repository:"repo-hash".into() };
        let schema = Schema::cohere(1024);
        let mut chunk = Chunk { key:String::new(), path:"src/a.ts".into(), start_line:10, end_line:11,
            file_sha256:String::new(), content:"saved code\nsecond line\n".into() };
        chunk.key = chunk.computed_key();
        let point = json!({"id":chunk_point_id(&ns,&schema,"snapshot",&chunk.key),
            "payload":{"kind":"chunk","chunk":{"key":chunk.key,"path":chunk.path,"start_line":10,"end_line":11},"content":chunk.content}});
        let mut tampered = point.clone(); tampered["payload"]["content"] = json!("changed code");
        let mut foreign = point.clone(); foreign["id"] = json!(chunk_point_id(&Namespace { tenant:"other".into(), repository:ns.repository.clone() },&schema,"snapshot",&chunk.key));
        let server = std::thread::spawn(move || {
            for points in [json!([point]), json!([tampered]), json!([foreign]), json!([])] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut bytes = Vec::new(); let mut buffer = [0;4096];
                let end = loop {
                    let n = stream.read(&mut buffer).unwrap(); assert!(n > 0); bytes.extend_from_slice(&buffer[..n]);
                    if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") { break i+4; }
                };
                let header = String::from_utf8(bytes[..end].to_vec()).unwrap();
                assert!(header.contains("/points/scroll "));
                let length = header.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap();
                while bytes.len() < end+length { let n=stream.read(&mut buffer).unwrap(); assert!(n>0); bytes.extend_from_slice(&buffer[..n]); }
                let body:serde_json::Value = serde_json::from_slice(&bytes[end..end+length]).unwrap();
                let filters = body["filter"]["must"].as_array().unwrap();
                assert_eq!(body["limit"], 1);
                assert_eq!(filters.len(), 10);
                for (key, value) in [("namespace.tenant",json!("tenant-hash")),("namespace.repository",json!("repo-hash")),
                    ("snapshot",json!("snapshot")),("chunk.path",json!("src/a.ts")),("chunk.start_line",json!(10)),("chunk.end_line",json!(11))] {
                    assert!(filters.contains(&json!({"key":key,"match":{"value":value}})));
                }
                let response = json!({"status":"ok","result":{"points":points}}).to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",response.len(),response).unwrap();
            }
        });
        let client = Qdrant { endpoint, api_key:None, client:reqwest::Client::new() };
        assert_eq!(client.source(&ns,&schema,&Manifest {snapshot:"snapshot".into(), ..Default::default()},"src/a.ts",10,11).unwrap(),Some(chunk.content));
        assert!(client.source(&ns,&schema,&Manifest {snapshot:"snapshot".into(), ..Default::default()},"src/a.ts",10,11).is_err());
        assert!(client.source(&ns,&schema,&Manifest {snapshot:"snapshot".into(), ..Default::default()},"src/a.ts",10,11).is_err());
        assert!(client.source(&ns,&schema,&Manifest {snapshot:"snapshot".into(), ..Default::default()},"src/a.ts",10,11).unwrap().is_none());
        server.join().unwrap();
    }
}
