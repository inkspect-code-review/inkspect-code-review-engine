use super::*;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const OK: &str = r#"{"status":"ok","result":{"status":"completed"}}"#;

// Read the entire PUT before dropping a connection. The client cannot
// know whether the server already applied that batch.
async fn writes(review: bool, replies: &[&str]) -> Result<serde_json::Value> {
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        run_writes(review, replies),
    )
    .await
    .expect("local Qdrant fixture timed out")
}

async fn run_writes(review: bool, replies: &[&str]) -> Result<serde_json::Value> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = Qdrant::test_server(format!("http://{}", listener.local_addr().unwrap()));
    let points = vec![json!({"id":17,"vector":[1,0],"payload":{"expires":12345}})];
    let expected = serde_json::to_vec(&json!({"points":points})).unwrap();
    let mut request = tokio::spawn(async move {
        if review {
            db.put_review_points("/collections/test", points).await
        } else {
            db.put(
                "/collections/test/points?wait=true",
                &json!({"points":points}),
            )
            .await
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
        assert_eq!(line, "PUT /collections/test/points?wait=true HTTP/1.1\r\n");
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
    let result = writes(true, &["disconnect", "partial", "disconnect", OK])
        .await
        .unwrap();
    assert_eq!(result["status"], "completed");
}

#[tokio::test]
async fn interrupted_review_upsert_stops_after_three_retries() {
    let error = writes(true, &["disconnect"; 4]).await.unwrap_err();
    assert_eq!(error.reason, "qdrant unavailable");
}

#[tokio::test]
async fn rejected_invalid_and_non_review_writes_are_not_replayed() {
    for (review, reply, reason) in [
        (true, "denied", "qdrant put failed"),
        (true, "{", "qdrant response decode failed"),
        (
            true,
            r#"{"status":"error","result":null}"#,
            "qdrant status not ok",
        ),
        (false, "disconnect", "qdrant unavailable"),
    ] {
        assert_eq!(writes(review, &[reply]).await.unwrap_err().reason, reason);
    }
}
