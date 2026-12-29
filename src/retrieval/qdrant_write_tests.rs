use super::*;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const OK: &str = r#"{"status":"ok","result":{"status":"completed"}}"#;

#[derive(Clone, Copy)]
enum Write {
    Review,
    Chunk,
    Manifest,
}

// Read the entire PUT before dropping a connection. The client cannot
// know whether the server already applied that batch.
async fn writes(kind: Write, replies: &[&str]) -> Result<serde_json::Value> {
    tokio::time::timeout(std::time::Duration::from_secs(8), run_writes(kind, replies))
        .await
        .expect("local Qdrant fixture timed out")
}

async fn run_writes(kind: Write, replies: &[&str]) -> Result<serde_json::Value> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = Qdrant::test_server(format!("http://{}", listener.local_addr().unwrap()));
    let schema = Schema::cohere(2);
    let (route, payload) = match kind {
        Write::Review => ("/collections/test".to_owned(), json!({"expires":12345})),
        Write::Chunk => (
            db.collection_route(&schema),
            json!({"kind":"chunk","content":"example"}),
        ),
        Write::Manifest => (db.collection_route(&schema), json!({"kind":"manifest"})),
    };
    let points =
        vec![json!({"id":"00000000-0000-0000-0000-000000000017","vector":[1,0],"payload":payload})];
    let expected = serde_json::to_vec(&json!({"points":points})).unwrap();
    let mut request = tokio::spawn(async move {
        if matches!(kind, Write::Review) {
            db.put_review_points("/collections/test", points).await
        } else {
            db.upsert(&schema, points).await?;
            Ok(json!({"status":"completed"}))
        }
    });
    let mut replies = replies.iter();
    loop {
        let socket = tokio::select! {
            result = &mut request => {
                assert_eq!(replies.len(), 0, "missing attempts");
                return result.unwrap();
            }
            socket = listener.accept() => socket.unwrap().0,
        };
        let reply = *replies.next().expect("unexpected extra PUT");
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, format!("PUT {route}/points?wait=true HTTP/1.1\r\n"));
        let mut length = None;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                length = Some(size.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        reader.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, expected);
        let response = match reply {
            "disconnect" => continue,
            "partial" => "HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n{".to_string(),
            "denied" => "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_string(),
            "unavailable" => {
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_string()
            }
            "busy" => {
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 30\r\nContent-Length: 0\r\n\r\n"
                    .to_string()
            }
            body => format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        };
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn interrupted_review_upsert_replays_only_the_identical_batch() {
    let result = writes(Write::Review, &["disconnect", "partial", "disconnect", OK])
        .await
        .unwrap();
    assert_eq!(result["status"], "completed");
}

#[tokio::test]
async fn interrupted_index_chunk_replays_the_same_embedding_batch() {
    writes(Write::Chunk, &["disconnect", "partial", "unavailable", OK])
        .await
        .unwrap();
}

#[tokio::test]
async fn interrupted_upserts_stop_after_three_retries() {
    for kind in [Write::Review, Write::Chunk] {
        let error = writes(kind, &["disconnect"; 4]).await.unwrap_err();
        assert_eq!(error.reason, "qdrant unavailable");
    }
}

#[tokio::test]
async fn rejected_invalid_and_manifest_writes_are_not_replayed() {
    for (kind, reply, reason) in [
        (Write::Review, "denied", "qdrant put failed"),
        (Write::Chunk, "denied", "qdrant put failed"),
        (Write::Chunk, "busy", "qdrant put failed"),
        (Write::Review, "{", "qdrant response decode failed"),
        (
            Write::Review,
            r#"{"status":"error","result":null}"#,
            "qdrant status not ok",
        ),
        (Write::Manifest, "disconnect", "qdrant unavailable"),
        (Write::Manifest, "unavailable", "qdrant put failed"),
    ] {
        assert_eq!(writes(kind, &[reply]).await.unwrap_err().reason, reason);
    }
}
