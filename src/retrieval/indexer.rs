//! Repository indexing (RAG write path).
//!
//! The Rust engine owns this index end to end; it does not need to match the
//! Go engine's byte-exact snapshot derivation (Go is being retired). It only
//! needs internal consistency: what we write here must be readable by the
//! reader in `qdrant.rs` / `mod.rs`, which keys chunks by `chunk_point_id` and
//! finds the index through the manifest point.
//!
//! Flow:
//!   1. Walk the pinned head tree in the prepared clone, select eligible text
//!      files, and window them into chunks (80 lines / 2400 bytes, 8 overlap).
//!   2. Reuse unchanged blobs and verified chunk identities. Embed new chunk inputs.
//!   3. Upsert chunk points, then the manifest point LAST so a reader never
//!      sees a snapshot whose chunks are incomplete.
//!   4. Retain prior complete snapshots for verified fallback.
//!
//! The snapshot id is simply derived from the indexed commit and schema; it is
//! opaque to readers (they take it from the manifest).

use std::path::Path;
use futures_util::{stream, StreamExt};

use super::hash::{digest, digest_string, GoJson};
use super::qdrant::{IndexedFile, Manifest, Qdrant, SnapshotFiles};
use super::{chunk_point_id, Chunk, Namespace, Schema};
use crate::domain::SourceRevision;
use crate::error::{err, Code, Result};
use crate::ignore::IgnorePolicy;
use crate::index_progress::{IndexProgress, Scan};

use super::scratch::ScratchRecords;
mod blobs;
mod delta;
mod source;
pub(crate) use source::{accepts, candidate};
pub mod slice;
pub mod description;

const CHUNK_LINES: usize = 80;
const CHUNK_BYTES: usize = 2400;
const OVERLAP_LINES: usize = 8;
const EMBED_BATCH: usize = 32;
const EMBED_BATCH_BYTES: usize = 48_000;
// Keep the smaller limit for review caches, auxiliary reads and edits.
// Indexing and transient review reads both check the entire pinned source.
pub(crate) const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_REVIEW_BYTES: u64 = 8 * 1024 * 1024;

fn reusable(file: &IndexedFile) -> bool {
    // Older maps used text=false for both oversized and rejected files.
    file.text || file.checked_limit >= MAX_INDEX_BYTES
}

/// Index the repository at `head_sha` from the prepared bare clone into Qdrant.
/// Returns the number of chunks indexed. A repository with no eligible files
/// still publishes an (empty) manifest so readers see a valid, up-to-date index.
pub async fn index_repository(
    repo_dir: &Path,
    head_sha: &str,
    rev: &SourceRevision,
    schema: &Schema,
    embedder: &impl super::pull::DocumentVectors,
    qdrant: &Qdrant,
    token: &str,
    ignore: Option<&IgnorePolicy>,
    progress: &mut IndexProgress,
    max_input_bytes: usize,
) -> Result<usize> {

    let ns = Namespace::for_revision(rev);
    qdrant.ensure(schema).await?;
    let previous = qdrant.manifest(&ns, schema)?;
    let (changed, files) = collect_snapshot(repo_dir, head_sha, token, ignore, progress, max_input_bytes, previous.as_ref(), embedder.index_concurrency()).await?;
    persist_changes(changed, files, previous.as_ref(), rev, schema, embedder, qdrant, progress).await?;
    Ok(progress.chunks)
}

async fn collect_snapshot(
    repo_dir: &Path, head_sha: &str, token: &str, ignore: Option<&IgnorePolicy>,
    progress: &mut IndexProgress, max_input_bytes: usize, previous: Option<&Manifest>, concurrency: usize,
) -> Result<(ScratchRecords<Chunk>, SnapshotFiles)> {
    let tree = list_blobs(repo_dir, head_sha, token).await?;
    collect_files(repo_dir, tree, SnapshotFiles::new(), token, ignore, progress, max_input_bytes, previous, concurrency).await
}

async fn collect_files(
    repo_dir: &Path, mut tree: Vec<(String, String)>, mut files: SnapshotFiles, token: &str,
    ignore: Option<&IgnorePolicy>, progress: &mut IndexProgress, max_input_bytes: usize,
    previous: Option<&Manifest>, concurrency: usize,
) -> Result<(ScratchRecords<Chunk>, SnapshotFiles)> {
    let previous_files = previous.and_then(|m| m.files.as_ref());
    // A delta normally never visits unchanged paths. Recheck old negative
    // entries too, but only after deletions and exclusions have been applied.
    files.retain(|path, file| {
        if reusable(file) { return true; }
        tree.push((path.clone(), file.blob.clone()));
        false
    });
    let inherited: usize = files.values().map(|f| f.points.len()).sum();
    progress.chunks += inherited;
    progress.reused += inherited;
    let mut changed = ScratchRecords::new()?;
    progress.scan = Scan { measured: true, stage: "reading".into(), total: tree.len(), ..Scan::default() };
    progress.stage("reading", "Checking files against the previous index.".into());
    // Filter before touching Git. Each window needs at most one network fetch.
    // Keep scratch writes ordered regardless of the order readers finish.
    let promisor = !tree.is_empty() && crate::git::index_git(repo_dir,
        &["config", "--bool", "--default=false", "remote.origin.promisor"], "").await? == b"true\n";
    let mut entries = tree.into_iter().map(|(path, blob)| {
        let eligible = candidate(&path) && !ignore.is_some_and(|policy| policy.excluded(&path));
        let cached = previous_files.and_then(|fs| fs.get(&path)).filter(|f| f.blob == blob && reusable(f));
        blobs::Entry { path, blob, eligible, cached }
    });
    loop {
        let window: Vec<_> = entries.by_ref().take(blobs::WINDOW).collect();
        if window.is_empty() { break; }
        let objects = window.iter().filter_map(blobs::Entry::needed).collect();
        let sizes = &blobs::prepare(repo_dir, objects, promisor, token).await?;
        let mut reads = stream::iter(blobs::groups(&window, sizes)).map(|group| async move {
            let ids: std::collections::BTreeSet<_> = group.iter().filter_map(blobs::Entry::needed)
                .filter(|id| sizes[*id] <= MAX_INDEX_BYTES).collect();
            (group, blobs::read(repo_dir, &ids.into_iter().collect::<Vec<_>>(), sizes).await)
        }).buffered(concurrency.clamp(1, 4));
        while let Some((group, contents)) = reads.next().await {
            let contents = contents?;
            for entry in group {
                let (path, blob) = (&entry.path, &entry.blob);
                progress.scan.processed += 1;
                let mut count = 0;
                if entry.eligible {
                    if let Some(cached) = entry.cached {
                        count = cached.points.len();
                        progress.reused += count;
                        progress.scan.read += usize::from(cached.text);
                        files.insert(path.clone(), cached.clone());
                    } else {
                        let content = contents.get(blob).filter(|s| accepts(path, s));
                        let mut file = IndexedFile { blob: blob.clone(), text: content.is_some(), checked_limit: MAX_INDEX_BYTES, ..Default::default() };
                        if let Some(content) = content {
                            let chunks = chunk_file(path, content);
                            count = chunks.len();
                            file.input_bytes = chunks.iter().map(|c| c.input().len()).sum();
                            progress.scan.read += 1;
                            changed.write(&chunks)?;
                        }
                        files.insert(path.clone(), file);
                    }
                }
                if count == 0 { progress.scan.skipped += 1; }
                progress.chunks += count;
                progress.reading(false);
            }
        }
    }
    progress.scan.stage = "completed".into();
    progress.reading(true);
    check_input_budget(files.values().map(|file| file.input_bytes).sum(), max_input_bytes)?;
    Ok((changed, files))
}

async fn persist_changes(chunks: ScratchRecords<Chunk>, mut files: SnapshotFiles, previous: Option<&Manifest>,
    rev: &SourceRevision, schema: &Schema, embedder: &impl super::pull::DocumentVectors,
    qdrant: &Qdrant, progress: &mut IndexProgress) -> Result<()> {
    let namespace = Namespace::for_revision(rev);
    let snapshot = snapshot_id(rev, schema);
    let total = progress.chunks;
    progress.stage("embedding", format!("Indexing changed chunks for {total} repository chunks."));
    if let Some(m) = previous { qdrant.archive_previous(&namespace, schema, m, &snapshot).await?; }

    persist_store(chunks, &mut files, previous, rev, schema, embedder, qdrant, progress).await?;
    publish_files(files, rev, schema, qdrant, progress).await
}

/// Only a complete file map for the verified merge base can seed a PR delta.
/// A branch tip may already contain changes that the PR does not have.
pub(crate) fn review_base<'a>(previous: Option<&'a Manifest>, rev: &SourceRevision,
    schema: &Schema, merge_base: &str) -> Option<&'a SnapshotFiles> {
    let manifest = previous?;
    let base = manifest.revision.as_ref()?;
    if !base.same_repository(rev) || base.revision_id != merge_base || manifest.snapshot != snapshot_id(base, schema) {
        return None;
    }
    manifest.files.as_ref()
}

/// Prefer the active index. If the branch advanced, use only a verified
/// archive for this exact base, without changing the active pointer.
pub(crate) fn archived_review_base(db: &Qdrant, active: Option<&Manifest>, rev: &SourceRevision,
    schema: &Schema, merge_base: &str) -> Option<Manifest> {
    let current = active?.revision.as_ref()?;
    if !current.same_repository(rev) || current.revision_id == merge_base { return None; }
    let base = SourceRevision { revision_id: merge_base.to_owned(), ..rev.clone() };
    let archived = db.archived_manifest(&Namespace::for_revision(rev), schema, &snapshot_id(&base, schema)).ok()??;
    review_base(Some(&archived), rev, schema, merge_base)?;
    Some(archived)
}

async fn save_review_cache(db: &Qdrant, rev: &SourceRevision, schema: &Schema,
    base: &str, files: &SnapshotFiles, total: usize) -> Result<()> {
    let ns = Namespace::for_revision(rev);
    let snapshot = snapshot_id(rev, schema);
    let mut point = manifest_point(&ns, schema, &snapshot, rev, total);
    point["id"] = Qdrant::review_cache_id(&ns, schema, base).into();
    point["payload"]["kind"] = "review_cache".into();
    db.attach_files(&ns, schema, &snapshot, &mut point, files).await?;
    db.upsert(schema, vec![point]).await
}

/// Only a verified base may supply inherited membership. On other branches
/// re-list the pinned tree and recheck exclusions, paths and exact blob IDs
/// against the latest completed review for this base. Concurrent writers can
/// affect hit rate, never which files belong to a review.
pub async fn review_snapshot(
    repo_dir: &Path, rev: &SourceRevision, schema: &Schema,
    embedder: &impl super::pull::DocumentVectors, qdrant: &Qdrant, token: &str,
    ignore: Option<&IgnorePolicy>, progress: &mut IndexProgress, max_input_bytes: usize,
    previous: Option<&Manifest>, merge_base: &str,
) -> Result<Manifest> {
    qdrant.ensure(schema).await?;
    let base = review_base(previous, rev, schema, merge_base);
    let cacheable = base.is_none() && !merge_base.is_empty();
    let cache = if cacheable {
        qdrant.review_cache(&Namespace::for_revision(rev), schema, merge_base).ok().flatten()
            .filter(|m| m.files.is_some() && m.revision.as_ref().is_some_and(|r|
                r.same_repository(rev) && m.snapshot == snapshot_id(r, schema)))
    } else { None };
    let previous = cache.as_ref().or(previous);
    let readers = 4;
    let (changed, mut files) = if let Some(base) = base {
        let (tree, inherited) = delta::changes(repo_dir, merge_base, &rev.revision_id, token, base, ignore).await?;
        collect_files(repo_dir, tree, inherited, token, ignore, progress, max_input_bytes, previous, readers).await?
    } else {
        collect_snapshot(repo_dir, &rev.revision_id, token, ignore, progress, max_input_bytes, previous, readers).await?
    };
    progress.stage("embedding", format!("Indexing changes for {} review chunks.", progress.chunks));
    persist_store(changed, &mut files, previous, rev, schema, embedder, qdrant, progress).await?;
    if cacheable && cache.as_ref().and_then(|m| m.revision.as_ref()) != Some(rev)
        && save_review_cache(qdrant, rev, schema, merge_base, &files, progress.chunks).await.is_err() {
        tracing::warn!("could not save review index cache");
    }
    Ok(Manifest { snapshot: snapshot_id(rev, schema), revision: Some(rev.clone()), files: Some(files) })
}

async fn persist_store(store: ScratchRecords<Chunk>, files: &mut SnapshotFiles, previous: Option<&Manifest>,
    rev: &SourceRevision, schema: &Schema, embedder: &impl super::pull::DocumentVectors,
    qdrant: &Qdrant, progress: &mut IndexProgress) -> Result<()> {
    let mut records = store.records()?;
    // Even a page of tiny chunks should supply a full wave of requests.
    let page_size = 256.max(96 * embedder.index_concurrency().clamp(1, 8));
    loop {
        let batch = records.by_ref().take(page_size).collect::<Result<Vec<_>>>()?;
        if batch.is_empty() { break; }
        persist_points(&batch, files, previous, rev, schema, embedder, qdrant, progress, None).await?;
    }
    Ok(())
}

pub(super) async fn shared_page_lock(ns: &Namespace, schema: &Schema) -> Result<Option<std::fs::File>> {
    let Some(dir) = std::env::var_os("INKSPECT_EMBEDDING_RATE_DIR") else { return Ok(None) };
    let dir = std::path::PathBuf::from(dir).join("index-locks");
    let key = digest(&GoJson::Array(vec![ns.go_json(), schema.go_json()]));
    tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(key))?;
        file.lock()?;
        Ok(Some(file))
    }).await.map_err(|_| err(Code::Internal, "index lock worker unavailable"))?
        .map_err(|_| err(Code::Internal, "index lock unavailable"))
}

async fn persist_points(chunks: &[Chunk], files: &mut SnapshotFiles, previous: Option<&Manifest>,
    rev: &SourceRevision, schema: &Schema, embedder: &impl super::pull::DocumentVectors,
    qdrant: &Qdrant, progress: &mut IndexProgress, mut remaining: Option<&mut usize>) -> Result<bool> {
    let namespace = Namespace::for_revision(rev);
    let snapshot = snapshot_id(rev, schema);
    let total = progress.chunks;
    // Workers sharing storage coordinate only the check-and-write of this page.
    // File membership and the manifest stay pinned to each caller's revision.
    let guard = shared_page_lock(&namespace, schema).await?;
    let shared_origin = "index-content-v1";
    // A legacy manifest has one physical snapshot. Newer manifests may reference
    // immutable points from multiple commits. The target revision can also have
    // already persisted points from an interrupted run.
    let mut candidates = Vec::with_capacity(chunks.len() * 2);
    let ids: Vec<_> = chunks.iter().map(|chunk| {
        let legacy = chunk_point_id(&namespace, schema, &snapshot, &chunk.key);
        let target = if guard.is_some() {
            chunk_point_id(&namespace, schema, shared_origin, &chunk.key)
        } else { legacy.clone() };
        if target != legacy { candidates.push(legacy.clone()); }
        let prior = previous.and_then(|m| match &m.files {
            Some(fs) => fs.get(&chunk.path)?.points.get(&chunk.key).cloned(),
            None => Some(chunk_point_id(&namespace, schema, &m.snapshot, &chunk.key)),
        });
        candidates.push(target.clone());
        if let Some(id) = &prior { if id != &target { candidates.push(id.clone()); } }
        (target, prior, legacy)
    }).collect();
    let saved = qdrant.saved_chunk_ids(schema, &candidates).await?;
    let mut pending = Vec::new();
    for (chunk, (target, prior, legacy)) in chunks.iter().zip(ids) {
        let point = prior.filter(|id| saved.contains(id))
            .or_else(|| saved.contains(&legacy).then_some(legacy)).unwrap_or(target);
        if saved.contains(&point) { progress.reused += 1; } else { pending.push(chunk); }
        files.get_mut(&chunk.path).ok_or_else(|| err(Code::Retrieval, "missing indexed file"))?
            .points.insert(chunk.key.clone(), point);
    }
    progress.embedding();
    let adaptive = embedder.adaptive_batches();
    let (batch_size, batch_bytes) = if adaptive && remaining.is_none() { (96, 120_000) }
        else { (EMBED_BATCH, EMBED_BATCH_BYTES) };
    let mut batches = Vec::new();
    let mut complete = true;
    let mut i = 0;
    while i < pending.len() {
        let mut batch: Vec<&Chunk> = Vec::new();
        let mut bytes = 0usize;
        while i < pending.len() && batch.len() < batch_size {
            let input_len = pending[i].input().len();
            if !batch.is_empty() && bytes + input_len > batch_bytes {
                break;
            }
            bytes += input_len;
            batch.push(pending[i]);
            i += 1;
        }
        if let Some(left) = remaining.as_deref_mut() {
            if bytes > *left { complete = false; break; }
            *left -= bytes;
        }
        batches.push(batch);
    }
    let origin = if guard.is_some() { shared_origin } else { &snapshot };
    let namespace = &namespace;
    let work = batches.into_iter().map(|batch| async move {
        let inputs: Vec<String> = batch.iter().map(|c| c.input()).collect();
        let vectors = embedder.documents(&inputs).await?;
        // Pace requests to stay under the Bedrock tokens-per-minute quota.
        if !adaptive { tokio::time::sleep(std::time::Duration::from_millis(400)).await; }
        if vectors.len() != batch.len() {
            return Err(err(Code::Retrieval, "embedding count mismatch"));
        }
        let points: Vec<serde_json::Value> = batch
            .iter()
            .zip(vectors)
            .map(|(c, vector)| chunk_point(namespace, schema, origin, c, vector))
            .collect();
        // Upsert in smaller sub-batches to keep each request well under any
        // request-size limit (96 points * 1024 floats + content can be several MB).
        for sub in points.chunks(16) {
            qdrant.upsert(schema, sub.to_vec()).await?;
        }
        Ok(batch.len())
    });
    write_batches(work, embedder.index_concurrency(), progress, total).await?;
    Ok(complete)
}

// Stop issuing work on the first failure, but finish already paid requests
// and their durable writes before releasing the page lock. A failed page
// never reaches manifest publication.
async fn write_batches(
    mut work: impl Iterator<Item = impl std::future::Future<Output = Result<usize>>>,
    concurrency: usize, progress: &mut IndexProgress, total: usize,
) -> Result<()> {
    let mut running = stream::FuturesUnordered::new();
    let mut failure = None;
    loop {
        while failure.is_none() && running.len() < concurrency.clamp(1, 8) {
            let Some(batch) = work.next() else { break };
            running.push(batch);
        }
        match running.next().await {
            Some(Ok(count)) => {
                progress.embedded += count;
                progress.embedding();
                tracing::info!(embedded = progress.embedded, total, "indexing progress");
            }
            Some(Err(e)) => { failure.get_or_insert(e); }
            None => return failure.map_or(Ok(()), Err),
        }
    }
}

async fn publish_files(files: SnapshotFiles, rev: &SourceRevision, schema: &Schema, qdrant: &Qdrant,
    progress: &mut IndexProgress) -> Result<()> {
    let namespace = Namespace::for_revision(rev);
    let snapshot = snapshot_id(rev, schema);
    let total = progress.chunks;
    // 3. Manifest LAST: this is what flips the active snapshot for readers.
    progress.stage("publishing", "Publishing the completed repository index.".into());
    let mut manifest = manifest_point(&namespace, schema, &snapshot, rev, total);
    qdrant.attach_files(&namespace,schema,&snapshot,&mut manifest,&files).await?;
    qdrant.upsert(schema, vec![manifest]).await?;
    progress.indexed = true;
    progress.stage("summarizing", "Index saved. Preparing the repository description.".into());
    Ok(())
}

#[cfg(test)]
pub(super) async fn persist_chunks(chunks: &[Chunk], rev: &SourceRevision, schema: &Schema,
    embedder: &impl super::pull::DocumentVectors, qdrant: &Qdrant, progress: &mut IndexProgress) -> Result<()> {
    qdrant.ensure(schema).await?;
    let previous = qdrant.manifest(&Namespace::for_revision(rev), schema)?;
    let mut files = SnapshotFiles::new();
    for c in chunks { files.entry(c.path.clone()).or_default().input_bytes += c.input().len(); }
    progress.chunks = chunks.len();
    let mut store = ScratchRecords::new()?;
    store.write(chunks)?;
    persist_changes(store, files, previous.as_ref(), rev, schema, embedder, qdrant, progress).await
}

/// Count files with exactly the same filters and chunking as a full index.
/// Used to repair old counters without embedding or writing vector points.
pub async fn scan_repository(
    repo_dir: &Path,
    head_sha: &str,
    token: &str,
    ignore: Option<&IgnorePolicy>,
    progress: &mut IndexProgress,
) -> Result<()> {
    // 1. Discover eligible files and build chunks. Paths the repository's
    //    `.inkspectignore` excludes are never read or embedded.
    progress.stage("discovering", "Scanning repository files.".into());
    let files = list_blobs(repo_dir, head_sha, token).await?;
    progress.scan = Scan { measured: true, stage: "reading".into(), total: files.len(), ..Scan::default() };
    progress.stage("discovering", format!("Scanning files: {} found.", files.len()));
    progress.stage("reading", "Reading repository files.".into());
    for (path, blob) in files {
        if !candidate(&path) || ignore.is_some_and(|policy| policy.excluded(&path)) {
            count_file(&path, None, progress);
            continue;
        }
        let content = checked_blob(repo_dir, &blob, token, MAX_INDEX_BYTES).await?;
        count_file(&path, content.as_deref().filter(|s| accepts(&path, s)), progress);
    }
    progress.scan.stage = "completed".into();
    progress.reading(true);
    Ok(())
}

fn count_file(path: &str, content: Option<&str>, progress: &mut IndexProgress) {
    progress.scan.processed += 1;
    if let Some(content) = content {
        progress.scan.read += 1;
        let file_chunks = chunk_file(path, content);
        // "read" counts safe text files loaded, including empty files;
        // "skipped" counts files that contribute no searchable chunks.
        if file_chunks.is_empty() { progress.scan.skipped += 1; }
        progress.chunks += file_chunks.len();
    } else {
        progress.scan.skipped += 1;
    }
    progress.reading(false);
}

/// Opaque snapshot id for a repository index: hash of the indexed commit and
/// the embedding schema. Readers never recompute it; they read it from the
/// manifest.
fn snapshot_id(rev: &SourceRevision, schema: &Schema) -> String {
    digest(&GoJson::Array(vec![
        GoJson::s("rust-repo-index-v1"),
        GoJson::s(rev.revision_id.clone()),
        schema.go_json(),
    ]))
}

/// Build a chunk point JSON object matching the reader's expectations.
fn chunk_point(
    ns: &Namespace,
    schema: &Schema,
    snapshot: &str,
    c: &Chunk,
    vector: Vec<f32>,
) -> serde_json::Value {
    serde_json::json!({
        "id": chunk_point_id(ns, schema, snapshot, &c.key),
        "vector": vector,
        "payload": {
            "kind": "chunk",
            "namespace": {"tenant": ns.tenant, "repository": ns.repository},
            "embedding_schema": {
                "version": schema.version, "model": schema.model,
                "dimensions": schema.dimensions, "normalize": schema.normalize,
            },
            "snapshot": snapshot,
            "chunk": {
                "key": c.key, "path": c.path,
                "start_line": c.start_line, "end_line": c.end_line,
                "file_sha256": c.file_sha256,
            },
            "content": c.content,
        }
    })
}

/// Build the manifest point. Its vector is all zeros; readers only use its
/// payload (snapshot + revision).
fn manifest_point(
    ns: &Namespace,
    schema: &Schema,
    snapshot: &str,
    rev: &SourceRevision,
    chunks: usize,
) -> serde_json::Value {
    serde_json::json!({
        "id": Qdrant::manifest_id(ns, schema),
        "vector": vec![0.0f32; schema.dimensions as usize],
        "payload": {
            "kind": "manifest",
            "revision": {
                "tenant_id": rev.tenant_id, "provider": rev.provider,
                "provider_instance": rev.provider_instance,
                "repository_id": rev.repository_id, "revision_id": rev.revision_id,
            },
            "namespace": {"tenant": ns.tenant, "repository": ns.repository},
            "embedding_schema": {
                "version": schema.version, "model": schema.model,
                "dimensions": schema.dimensions, "normalize": schema.normalize,
            },
            "snapshot": snapshot,
            "chunks": chunks,
        }
    })
}

/// Window a file into chunks: up to 80 lines / 2400 bytes per window, 8-line
/// overlap, skipping whitespace-only windows. Lines keep their trailing '\n'.
/// A single line over 2400 bytes causes the whole file to be skipped.
pub(crate) fn chunk_file(path: &str, content: &str) -> Vec<Chunk> {
    let file_sha = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(content.as_bytes());
        hex::encode(h.finalize())
    };
    // Keep at most one window of offsets even for millions of short lines.
    if content.split_inclusive('\n').any(|line| line.len() > CHUNK_BYTES) {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut rest = content;
    while !rest.is_empty() {
        let mut offsets = [0; CHUNK_LINES + 1];
        let mut count = 0;
        for line in rest.split_inclusive('\n').take(CHUNK_LINES) {
            let next = offsets[count] + line.len();
            if next > CHUNK_BYTES { break; }
            count += 1;
            offsets[count] = next;
        }
        let end = start + count;
        let text = &rest[..offsets[count]];
        if !text.trim().is_empty() {
            let mut c = Chunk {
                key: String::new(),
                path: path.to_string(),
                start_line: (start + 1) as u32,
                end_line: end as u32,
                file_sha256: file_sha.clone(),
                content: text.to_owned(),
            };
            c.key = digest_string(&c.input());
            chunks.push(c);
        }
        if text.len() == rest.len() { break; }
        let advance = count.saturating_sub(OVERLAP_LINES).max(1);
        start += advance;
        rest = &rest[offsets[advance]..];
    }
    chunks
}

/// Blob identity comes from the pinned tree, including on force-pushes and
/// non-linear merges. NUL delimiters preserve tabs and newlines in file names.
pub(crate) async fn list_blobs(repo_dir: &Path, sha: &str, token: &str) -> Result<Vec<(String, String)>> {
    let raw = crate::git::index_git(repo_dir, &["ls-tree", "-r", "-z", sha], token).await?;
    let mut entries = Vec::new();
    for record in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|b| *b == b'\t').ok_or_else(|| err(Code::Source, "invalid tree entry"))?;
        let meta = std::str::from_utf8(&record[..tab]).map_err(|_| err(Code::Source, "invalid tree metadata"))?;
        let fields: Vec<_> = meta.split_ascii_whitespace().collect();
        if fields.len() != 3 { return Err(err(Code::Source, "invalid tree entry")); }
        if fields[1] != "blob" || !matches!(fields[0], "100644" | "100755") { continue; }
        if let Ok(path) = std::str::from_utf8(&record[tab+1..]) { entries.push((path.to_owned(), fields[2].to_owned())); }
    }
    Ok(entries)
}

/// Read a blob at the pinned commit; return None for binary/oversized/unreadable.
///
/// Unlike the diff reader, indexing reads arbitrary repository files and the
/// clone is a `blob:none` partial clone, so a blob may need lazy-fetching from
/// the promisor remote. `index_git` permits that (network on), which is safe:
/// indexing only ever reads immutable objects of the pinned commit.
pub(crate) async fn read_blob(repo_dir: &Path, sha: &str, path: &str, token: &str) -> Result<Option<String>> {
    // Best-effort lookup for a possibly deleted path at a review head.
    Ok(read_pinned_blob(repo_dir, &format!("{sha}:{path}"), token).await.unwrap_or(None))
}

async fn read_pinned_blob(repo_dir: &Path, spec: &str, token: &str) -> Result<Option<String>> {
    checked_blob(repo_dir, spec, token, MAX_FILE_BYTES).await
}

pub(crate) async fn review_blob(repo_dir: &Path, sha: &str, path: &str, token: &str) -> Result<Option<String>> {
    if !candidate(path) { return Ok(None); }
    Ok(checked_blob(repo_dir, &format!("{sha}:{path}"), token, MAX_REVIEW_BYTES)
        .await.unwrap_or(None).filter(|s| accepts(path, s)))
}

async fn checked_blob(repo_dir: &Path, spec: &str, token: &str, limit: u64) -> Result<Option<String>> {
    let bytes = crate::git::index_git(repo_dir, &["cat-file", "-s", spec], token).await?;
    let size = String::from_utf8_lossy(&bytes).trim().parse::<u64>()
        .map_err(|_| err(Code::Source, "invalid blob size"))?;
    if size > limit { return Ok(None); }
    let raw = crate::git::index_git(repo_dir, &["cat-file", "blob", spec], token).await?;
    if raw.contains(&0) {
        return Ok(None); // binary
    }
    match String::from_utf8(raw) {
        Ok(s) if !contains_secret(&s) => Ok(Some(s)),
        _ => Ok(None),
    }
}

/// Keep complete lines around literal hits without building a line table for
/// a large file. Offsets refer to the original revision, including CRLF lines.
pub(crate) fn matching_windows<'a>(text: &'a str, query: &str) -> Vec<(u32, &'a str)> {
    let mut windows = Vec::new();
    let mut offset = 0;
    let mut covered = 0;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        if start < covered || line.len() > 4800 || !line.contains(query) {
            continue;
        }
        let mut first = i + 1;
        let mut left = start;
        let mut right = offset;
        for previous in text[..start].rsplit_terminator('\n').take(8) {
            let next = left - previous.len() - 1;
            if right - next > 4800 {
                break;
            }
            left = next;
            first -= 1;
        }
        for next in text[offset..].split_inclusive('\n').take(9) {
            if right + next.len() - left > 4800 {
                break;
            }
            right += next.len();
        }
        windows.push((first as u32, &text[left..right]));
        covered = right;
        if windows.len() == 12 {
            break;
        }
    }
    windows
}

fn safe_name(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    if base.starts_with('.') || sensitive(base) || base.ends_with(".min.js") || base.ends_with(".min.css") {
        return false;
    }
    // Excluded directories anywhere in the path.
    for seg in path.split('/') {
        if BLOCKED_DIRS.contains(&seg) || sensitive(seg) {
            return false;
        }
    }
    true
}

pub(crate) fn eligible(path: &str) -> bool {
    if !safe_name(path) { return false; }
    let base = path.rsplit('/').next().unwrap_or(path);
    const SPECIAL: &[&str] = &["go.mod", "Dockerfile", "Makefile", "CMakeLists.txt", "Gemfile"];
    if SPECIAL.contains(&base) || base.eq_ignore_ascii_case("README") || base == "project.godot" {
        return true;
    }
    let ext = base.rsplit('.').next().map(|e| format!(".{}", e.to_lowercase()));
    matches!(
        ext.as_deref(),
        Some(
            ".txt" | ".xml" | ".ini" | ".cfg" | ".conf" | ".csv" | ".tsv" | ".go" | ".js" | ".jsx"
            | ".ts" | ".tsx" | ".mjs" | ".cjs" | ".py" | ".rb" | ".rs" | ".swift" | ".kt" | ".kts"
            | ".java" | ".c" | ".h" | ".cpp" | ".hpp" | ".cs" | ".php" | ".sql" | ".md" | ".mdx"
            | ".rst" | ".proto" | ".graphql" | ".gql" | ".yml" | ".yaml" | ".toml" | ".json"
            | ".html" | ".css" | ".scss" | ".vue" | ".svelte" | ".sh" | ".rt" | ".antt" | ".gd" | ".tres" | ".tscn"
        )
    )
}

const BLOCKED_DIRS: &[&str] = &[
    "node_modules", "vendor", "dist", "build", "out", "output", "outputs", "coverage", "bin",
    "target", "venv", "__pycache__", "Pods", "DerivedData", "Carthage", "backups", "logs",
    "captures", "qdrant-data", "ollama-data", "postgres-data",
];

fn sensitive(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("secret")
        || n.contains("credential")
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.contains("private-key")
        || n.ends_with(".local.json")
        || n.ends_with(".tfstate")
}

/// Refuse to index files that contain obvious secrets.
pub(crate) fn contains_secret(s: &str) -> bool {
    s.contains("-----BEGIN")
        && (s.contains("PRIVATE KEY-----"))
        || s.contains("github_pat_")
        || has_token_prefix(s, "ghp_")
        || has_token_prefix(s, "gho_")
        || has_token_prefix(s, "ABSK")
}

fn has_token_prefix(s: &str, prefix: &str) -> bool {
    s.match_indices(prefix).any(|(i, _)| {
        s[i + prefix.len()..]
            .chars()
            .take(30)
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .count()
            >= 30
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_large_pinned_snapshot_keeps_every_chunk_in_order() {
        use std::process::{Command, Stdio};
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let object = |args: &[&str], data: &[u8]| {
            let mut child = Command::new("git").current_dir(dir.path()).args(args)
                .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(data).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        object(&["init","--quiet","--bare"], b"");
        let blob = object(&["hash-object","-w","--stdin"], "x\n".repeat(144_000).as_bytes());
        let listing: String = (0..16).map(|i| format!("100644 blob {blob}\tf{i:02}.rs\n")).collect();
        let tree = object(&["mktree"], listing.as_bytes());
        let mut progress = IndexProgress::default();
        let (store, files) = collect_snapshot(dir.path(), &tree, "", None, &mut progress, 0, None, 4).await.unwrap();
        assert_eq!(files.len(), 16);
        assert!(progress.chunks > 30_000);
        let mut count = 0;
        for record in store.records().unwrap() {
            let chunk = record.unwrap();
            assert_eq!(chunk.computed_key(), chunk.key);
            count += 1;
        }
        assert_eq!(count, progress.chunks);
    }

    #[test]
    fn scan_counts_read_and_omitted_files_without_inventing_chunks() {
        let mut progress = IndexProgress::default();
        count_file("code.rs", Some("fn main() {}\n"), &mut progress);
        count_file("binary.rs", None, &mut progress);
        count_file("empty.rs", Some(" \n"), &mut progress);
        count_file("long.rs", Some(&"x".repeat(CHUNK_BYTES + 1)), &mut progress);
        assert_eq!(progress.scan.processed, 4);
        assert_eq!(progress.scan.read, 3);
        assert_eq!(progress.scan.skipped, 3);
        assert_eq!(progress.chunks, 1);
    }

    #[test]
    fn windows_overlap_and_skip_blank() {
        let content = (1..=10)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        let chunks = chunk_file("a.rs", &content);
        assert!(!chunks.is_empty());
        assert_eq!(chunks[0].start_line, 1);
    }

    #[test]
    fn large_windows_keep_exact_ranges_and_overlap_across_byte_boundaries() {
        let line = "x".repeat(119) + "\r\n";
        let content = line.repeat(5_500) + "last line";
        let chunks = chunk_file("src/large.py", &content);
        assert!(content.len() > MAX_FILE_BYTES as usize);
        assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 19));
        assert_eq!(chunks[1].start_line, 12);
        assert!(chunks.iter().all(|c| c.content.len() <= CHUNK_BYTES && c.key == c.computed_key()));
        let last = chunks.last().unwrap();
        assert_eq!(last.end_line, 5501);
        assert!(last.content.ends_with("\r\nlast line"));
        assert!(chunk_file("src/large.py", &(content + &"z".repeat(CHUNK_BYTES))).is_empty());
    }

    #[test]
    fn eligible_filters() {
        assert!(eligible("scripts/ui/hud.gd"));
        assert!(eligible("src/main.rs"));
        assert!(!eligible("node_modules/x/index.js"));
        assert!(!eligible("secrets.env.local.json"));
        assert!(!eligible("assets/foo.png"));
    }
}

fn check_input_budget(bytes: usize, limit: usize) -> Result<()> {
    if limit > 0 && bytes > limit {
        return Err(err(Code::Retrieval, "repository exceeds indexing input allowance"));
    }
    Ok(())
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn input_allowance_is_checked_before_embedding_and_counts_metadata() {
        let mut chunk = Chunk { path:"src/a.rs".into(), start_line:1, end_line:1,
            content:"fn main() {}".into(), file_sha256:String::new(), key:String::new() };
        chunk.key=chunk.computed_key();
        let exact=chunk.input().len();
        assert!(check_input_budget(exact,exact).is_ok());
        assert!(check_input_budget(exact,exact-1).is_err());
        assert!(check_input_budget(exact,0).is_ok());
    }
}

#[cfg(test)]
mod parallel_tests;
