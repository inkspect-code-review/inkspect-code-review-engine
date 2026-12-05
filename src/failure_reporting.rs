//! Failure destinations consume only the versioned engine-owned event.
use crate::{
    error::{err, Code, EngineError},
    render::ENGINE_VERSION,
    telemetry,
};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

trait FailureReporter {
    async fn send(&self, event: &Value) -> crate::error::Result<()>;
}

struct JsonLines<'a>(&'a Path);
impl FailureReporter for JsonLines<'_> {
    async fn send(&self, event: &Value) -> crate::error::Result<()> {
        telemetry::append(self.0, event)
    }
}

struct Webhook {
    url: String,
    token: Option<String>,
}

impl FailureReporter for Webhook {
    async fn send(&self, event: &Value) -> crate::error::Result<()> {
        let failed = || err(Code::Internal, "failure webhook delivery failed");
        let url = reqwest::Url::parse(&self.url).map_err(|_| failed())?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(failed());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .map_err(|_| failed())?;
        self.post(&client, url, event).await
    }
}

impl Webhook {
    async fn post(
        &self,
        client: &reqwest::Client,
        url: reqwest::Url,
        event: &Value,
    ) -> crate::error::Result<()> {
        let failed = || err(Code::Internal, "failure webhook delivery failed");
        let mut request = client.post(url).json(event);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if !request
            .send()
            .await
            .map_err(|_| failed())?
            .status()
            .is_success()
        {
            return Err(failed());
        }
        Ok(())
    }
}

fn event(error: &EngineError) -> Value {
    let mut value = json!({
        "kind": "engine.failed", "schema_version": 1, "engine_version": ENGINE_VERSION,
        "event_id": format!("{:032x}", rand::random::<u128>()),
        "occurred_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        "code": error.code.as_str(), "diagnostic_code": error.diagnostic_code(),
    });
    if let Some(file) = error.origin.file().strip_prefix("src/") {
        value["engine_source"] = json!(format!("src/{file}:{}", error.origin.line()));
    }
    if let Some(git) = &error.git {
        value["git"] = json!(git);
    }
    value
}

pub async fn report(error: &EngineError, run_id: Option<&str>) {
    let mut event = event(error);
    if let Some(id) = run_id.filter(|s| {
        !s.is_empty()
            && s.len() <= 100
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    }) {
        event["run_id"] = json!(id);
    }
    let journal = std::env::var_os("INKSPECT_USAGE_FILE");
    let feed = std::env::var_os("INKSPECT_ERROR_FEED");
    let destinations = [
        journal.as_deref(),
        feed.as_deref()
            .filter(|path| Some(*path) != journal.as_deref()),
    ];
    for path in destinations.into_iter().flatten() {
        if let Err(failure) = JsonLines(Path::new(path)).send(&event).await {
            tracing::error!(%failure, "could not write engine failure event");
        }
    }
    if let Ok(url) = std::env::var("INKSPECT_ERROR_WEBHOOK_URL") {
        let adapter = Webhook {
            url,
            token: std::env::var("INKSPECT_ERROR_WEBHOOK_TOKEN").ok(),
        };
        if let Err(failure) = adapter.send(&event).await {
            tracing::error!(%failure, "could not forward engine failure event");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn destinations_share_an_id_and_never_receive_the_private_reason() {
        let temp = tempfile::tempdir().unwrap();
        let event = event(&err(Code::Source, "private repository text"));
        let path = temp.path().join("errors.jsonl");
        JsonLines(&path).send(&event).await.unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved, event);
        assert_eq!(saved["event_id"].as_str().unwrap().len(), 32);
        assert!(!saved.to_string().contains("private repository text"));
        let invalid = Webhook {
            url: "http://example.invalid".into(),
            token: Some("private bearer".into()),
        };
        assert_eq!(
            invalid.send(&event).await.unwrap_err().reason,
            "failure webhook delivery failed"
        );
    }
    #[tokio::test]
    async fn webhook_posts_the_same_json_with_optional_authentication() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/errors", listener.local_addr().unwrap()))
            .unwrap();
        let event = event(&err(Code::Source, "private repo"));
        let receiver = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buffer = [0; 1024];
            let length = serde_json::to_vec(&event).unwrap().len();
            let start = loop {
                let n = socket.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buffer[..n]);
                if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    if raw.len() >= i + 4 + length {
                        break i + 4;
                    }
                }
            };
            let headers = String::from_utf8_lossy(&raw[..start]).to_ascii_lowercase();
            assert!(headers.starts_with("post /errors "));
            assert!(headers.contains("authorization: bearer test-only"));
            assert_eq!(
                serde_json::from_slice::<Value>(&raw[start..]).unwrap(),
                event
            );
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        };
        let reporter = Webhook {
            url: url.to_string(),
            token: Some("test-only".into()),
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (sent, ()) = tokio::join!(reporter.post(&client, url, &event), receiver);
        sent.unwrap();
    }
}
