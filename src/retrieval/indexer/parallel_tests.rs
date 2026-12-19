use super::*;
use std::cell::Cell;
use std::time::{Duration, Instant};

#[tokio::test]
async fn parallel_batches_are_bounded_and_count_each_write_once() {
    for (setting, expected) in [(0, 1), (2, 2), (64, 8)] {
        let active = Cell::new(0);
        let peak = Cell::new(0);
        let work = (1..=16).map(|size| {
            let (active, peak) = (&active, &peak);
            async move {
                active.set(active.get() + 1);
                peak.set(peak.get().max(active.get()));
                tokio::time::sleep(Duration::from_millis(15)).await;
                active.set(active.get() - 1);
                Ok(size)
            }
        });
        let mut progress = IndexProgress::default();
        let start = Instant::now();
        write_batches(work, setting, &mut progress, 136)
            .await
            .unwrap();
        eprintln!(
            "16 simulated writes, peak {}, elapsed {:?}",
            peak.get(),
            start.elapsed()
        );
        assert_eq!(
            (peak.get(), active.get(), progress.embedded),
            (expected, 0, 136)
        );
    }
}

#[tokio::test]
async fn failed_batch_drains_pending_writes_and_stops_admission() {
    let admitted = Cell::new(0);
    let work = (1..=20).map(|id| {
        admitted.set(admitted.get() + 1);
        async move {
            if id == 2 {
                return Err(err(Code::Retrieval, "interrupted"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(id)
        }
    });
    let mut progress = IndexProgress::default();
    let failure = write_batches(work, 3, &mut progress, 210)
        .await
        .unwrap_err();
    assert_eq!(failure.reason, "interrupted");
    assert_eq!((admitted.get(), progress.embedded), (3, 4));
}

#[tokio::test]
async fn out_of_order_embeddings_preserve_point_identity_and_reuse() {
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    struct Vectors(Cell<usize>);
    impl crate::retrieval::pull::DocumentVectors for Vectors {
        fn adaptive_batches(&self) -> bool {
            true
        }
        fn index_concurrency(&self) -> usize {
            3
        }
        async fn documents(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
            let i = self.0.get();
            self.0.set(i + 1);
            assert!(inputs.len() <= 96);
            tokio::time::sleep(Duration::from_millis([60, 25, 1][i])).await;
            Ok(inputs.iter().map(|text| vec![text.len() as f32]).collect())
        }
    }
    let chunks: Vec<_> = (0..205)
        .map(|i| {
            let mut chunk = Chunk {
                key: String::new(),
                path: format!("f{i}.rs"),
                start_line: 1,
                end_line: 1,
                file_sha256: String::new(),
                content: "x".repeat(i + 1),
            };
            chunk.key = chunk.computed_key();
            chunk
        })
        .collect();
    let mut files = SnapshotFiles::new();
    for c in &chunks {
        files.insert(c.path.clone(), IndexedFile::default());
    }
    let rev = SourceRevision {
        tenant_id: "test".into(),
        provider: "github".into(),
        provider_instance: "github.com".into(),
        repository_id: "repo".into(),
        revision_id: "head".into(),
    };
    let schema = Schema::cohere(1);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let db = Qdrant::test_server(format!("http://{}", listener.local_addr().unwrap()));
    let server = std::thread::spawn(move || {
        let mut writes = Vec::new();
        let mut reused = false;
        while writes.len() < 204 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut length = 0;
            for line in reader.by_ref().lines() {
                let header = line.unwrap().to_ascii_lowercase();
                if header.is_empty() {
                    break;
                }
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut data = vec![0; length];
            reader.read_exact(&mut data).unwrap();
            let body: Value = serde_json::from_slice(&data).unwrap();
            let result = if let Some(ids) = body["ids"].as_array() {
                if reused {
                    json!([])
                } else {
                    reused = true;
                    json!([{"id": ids[0]}])
                }
            } else {
                writes.extend(body["points"].as_array().unwrap().iter().cloned());
                json!({"status":"completed"})
            };
            let response = json!({"status":"ok","result":result}).to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",response.len(),response).unwrap();
        }
        writes
    });
    let embedder = Vectors(Cell::new(0));
    let mut progress = IndexProgress::default();
    progress.chunks = chunks.len();
    assert!(persist_points(
        &chunks,
        &mut files,
        None,
        &rev,
        &schema,
        &embedder,
        &db,
        &mut progress,
        None
    )
    .await
    .unwrap());
    assert_eq!(
        (embedder.0.get(), progress.reused, progress.embedded),
        (3, 1, 204)
    );
    let mut written = std::collections::HashSet::new();
    for point in server.join().unwrap() {
        let payload = &point["payload"];
        let i = payload["content"].as_str().unwrap().len() - 1;
        assert!(i > 0 && written.insert(i));
        let chunk = &chunks[i];
        assert_eq!(point["vector"], json!([chunk.input().len() as f32]));
        assert_eq!(point["id"], files[&chunk.path].points[&chunk.key]);
    }
    assert_eq!(written.len(), 204);
}
