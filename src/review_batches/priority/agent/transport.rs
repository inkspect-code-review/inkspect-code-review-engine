//! Each paid exchange is separately metered. Only the local worker can supply
//! credentials and a destination. Never follow a redirect or replay a turn.
use crate::{
    config::AgenticVerifier,
    error::{err, Code, Result},
    telemetry,
};
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Value};
use std::time::Duration;

pub(super) const MAX_REQUEST: usize = 490_000;
const MAX_RESPONSE: usize = 1024 * 1024;
// A batched verdict may spend several minutes reasoning before its first byte.
// Leave time for the local gateway to report a timeout after five minutes.
const MODEL_DEADLINE: Duration = Duration::from_secs(315);
const BROKER_DEADLINE: Duration = Duration::from_secs(120);

pub(super) struct Transport {
    model_client: reqwest::Client,
    cli_client: reqwest::Client,
    url: String,
    cli_url: String,
    authorization: HeaderValue,
    config: AgenticVerifier,
}

impl Transport {
    pub(super) fn new(config: &AgenticVerifier) -> Result<Self> {
        Self::connect(
            config,
            &std::env::var("AWS_ENDPOINT_URL_BEDROCK_RUNTIME").unwrap_or_default(),
            &std::env::var("AWS_BEARER_TOKEN_BEDROCK").unwrap_or_default(),
        )
    }

    fn connect(config: &AgenticVerifier, endpoint: &str, token: &str) -> Result<Self> {
        let unavailable = || err(Code::Model, "provider client unavailable");
        let port = endpoint
            .strip_prefix("http://127.0.0.1:")
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|port| *port > 0 && endpoint == format!("http://127.0.0.1:{port}"))
            .ok_or_else(unavailable)?;
        if !(1..=8192).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(unavailable());
        }
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| unavailable())?;
        authorization.set_sensitive(true);
        let client = || {
            reqwest::Client::builder()
                .no_proxy()
                .no_gzip()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(BROKER_DEADLINE)
        };
        Ok(Self {
            model_client: client().build().map_err(|_| unavailable())?,
            cli_client: client()
                .read_timeout(BROKER_DEADLINE)
                .build()
                .map_err(|_| unavailable())?,
            url: format!("http://127.0.0.1:{port}/openai/v1/responses"),
            cli_url: format!("http://127.0.0.1:{port}/verifier/claude-code"),
            authorization,
            config: config.clone(),
        })
    }

    fn expected(&self, value: &Value) -> bool {
        value["model"] == self.config.model_id && value["reasoning"]["effort"] == "high"
    }

    /// The local broker owns the isolated CLI process. This exchange is
    /// never a paid request. The CLI has no provider or repository credentials.
    pub(super) async fn cli(&self, message: Value) -> Result<Value> {
        let starting = message["type"] == "start";
        let unavailable = || err(Code::Container, "verification CLI unavailable");
        let body = serde_json::to_vec(&message).map_err(|_| unavailable())?;
        if body.len() > 1_200_000 {
            return Err(unavailable());
        }
        let request = self
            .cli_client
            .post(&self.cli_url)
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        // Only admission can wait for capacity. A silent broker still trips
        // the read timeout. All active turns retain their total deadline.
        let request = if starting {
            request
        } else {
            request.timeout(BROKER_DEADLINE)
        };
        let mut response = request.send().await.map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            let mut chunk = chunk.as_ref();
            if starting && bytes.is_empty() && chunk.first() == Some(&b'\n') {
                // Progress pulses may be coalesced with the first JSON frame.
                telemetry::record(json!({"kind":"review.verification_waiting"}))?;
                chunk = chunk.trim_ascii_start();
            }
            if chunk.len() > 600_000 - bytes.len() {
                return Err(unavailable());
            }
            bytes.extend_from_slice(chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| unavailable())
    }

    pub(super) async fn send(&self, body: Vec<u8>) -> Result<(Value, u128)> {
        self.exchange(body, telemetry::record).await
    }

    fn model_request(&self, body: Vec<u8>) -> reqwest::RequestBuilder {
        self.model_client
            .post(&self.url)
            .timeout(MODEL_DEADLINE)
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body)
    }

    async fn exchange(
        &self,
        body: Vec<u8>,
        mut record: impl FnMut(Value) -> Result<()>,
    ) -> Result<(Value, u128)> {
        let invalid = || err(Code::Model, "invalid provider response");
        if body.len() > MAX_REQUEST
            || !serde_json::from_slice::<Value>(&body).is_ok_and(|v| self.expected(&v))
        {
            return Err(err(Code::Model, "invalid verifier request"));
        }
        let id = telemetry::next_id();
        let mut receipt = json!({
            "kind":"model.started", "id":id, "phase":"priority_verification",
            "model":self.config.model_id, "region":self.config.region, "measurement_source":"bedrock_responses",
        });
        record(receipt.clone())?;
        let timed_out = || err(Code::Model, "verification request timed out");
        let mut response = self.model_request(body).send().await.map_err(|e| {
            if e.is_timeout() {
                timed_out()
            } else {
                err(Code::Model, "provider request failed")
            }
        })?;
        if response.status() == reqwest::StatusCode::GATEWAY_TIMEOUT {
            return Err(timed_out());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            if e.is_timeout() {
                timed_out()
            } else {
                err(Code::Model, "provider response interrupted")
            }
        })? {
            if chunk.len() > MAX_RESPONSE - bytes.len() {
                return Err(err(Code::Model, "provider response too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let parsed = serde_json::from_slice::<Value>(&bytes);
        let rejected = || err(Code::Model, "provider rejected the request");
        let success = response.status().is_success();
        let value = parsed.map_err(|_| if success { invalid() } else { rejected() })?;
        // Settle measured tokens even for truncated, refused or unexpected
        // completions. Never include provider prose, output, or tools in the journal.
        let cost = if let Some((input, output, read, write)) = usage(&value["usage"]) {
            let request_id = response
                .headers()
                .get("x-amzn-requestid")
                .and_then(|v| v.to_str().ok())
                .filter(|s| valid_id(s))
                .or_else(|| value["id"].as_str().filter(|s| valid_id(s)));
            receipt["kind"] = json!("model.usage");
            receipt["request_id"] = json!(request_id);
            receipt["input_tokens"] = json!(input);
            receipt["output_tokens"] = json!(output);
            receipt["cached_input_tokens"] = json!(read);
            receipt["cache_write_input_tokens"] = json!(write);
            receipt["uncached_input_tokens"] = json!(input - read - write);
            record(receipt)?;
            self.config
                .pricing_for(request_id)
                .cost(input, output, read, write)
        } else {
            None
        };
        if !success {
            return Err(rejected());
        }
        if !self.expected(&value) {
            return Err(invalid());
        }
        if value["status"] == "incomplete"
            && value["incomplete_details"]["reason"] == "max_output_tokens"
        {
            // Only a definitive, fully metered token cutoff can request a compact
            // final answer. Discard all partial data before the CLI sees it.
            return Ok((
                json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}),
                cost.ok_or_else(invalid)?,
            ));
        }
        if value["status"] != "completed" {
            return Err(err(Code::Model, "provider response incomplete or refused"));
        }
        Ok((value, cost.ok_or_else(invalid)?))
    }
}

fn valid_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:/.".contains(&b))
}

fn usage(value: &Value) -> Option<(u64, u64, u64, u64)> {
    let input = value["input_tokens"].as_u64()?;
    let output = value["output_tokens"].as_u64()?;
    let details = &value["input_tokens_details"];
    if (!details.is_null() && !details.is_object()) || input == 0 {
        return None;
    }
    let read = match details.get("cached_tokens") {
        Some(v) => v.as_u64()?,
        None => 0,
    };
    // Different Responses versions use aliases for the same write count.
    // A duplicated field must agree, and is never billed twice.
    let mut write = None;
    for field in [
        details.get("cache_write_tokens"),
        details.get("cache_creation_tokens"),
        details.get("cache_creation_input_tokens"),
        value.get("cache_creation_input_tokens"),
    ]
    .into_iter()
    .flatten()
    {
        let count = field.as_u64()?;
        if write.replace(count).is_some_and(|prev| prev != count) {
            return None;
        }
    }
    let write = write.unwrap_or(0);
    input.checked_sub(read)?.checked_sub(write)?;
    Some((input, output, read, write))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_focus::{Pricing, TokenRates};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    fn config() -> AgenticVerifier {
        let rates = TokenRates {
            input: 3,
            output: 10,
            read: 1,
            write: 5,
        };
        AgenticVerifier {
            model_id: "test-model".into(),
            region: "test-region".into(),
            receipt_pricing: Default::default(),
            pricing: Pricing {
                model: "test-model".into(),
                standard: rates.clone(),
                long_after: 200,
                long: rates,
            },
            start_nano_usd: 1_000,
        }
    }

    #[tokio::test]
    async fn only_explicit_local_endpoints_and_expected_requests_are_allowed() {
        let local = "http://127.0.0.1:1234";
        for endpoint in [
            "",
            "http://localhost:1234",
            "http://127.0.0.1:0",
            "http://127.0.0.1:1234@example.com",
            "http://127.0.0.1:1234/",
            "http://127.0.0.1:1234?url=x",
            "https://example.com",
        ] {
            assert!(Transport::connect(&config(), endpoint, "local-token").is_err());
        }
        assert!(Transport::connect(&config(), local, "").is_err());
        let client = Transport::connect(&config(), local, "local-token").unwrap();
        for body in [
            vec![0; MAX_REQUEST + 1],
            br#"{"model":"test-model","reasoning":{"effort":"low"}}"#.to_vec(),
            br#"{"model":"other","reasoning":{"effort":"high"}}"#.to_vec(),
        ] {
            assert!(client
                .exchange(body, |_| panic!("must not start"))
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn admission_accepts_progress_before_a_single_complete_frame() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = Transport::connect(&config(), &url, "local-token").unwrap();
        let server = std::thread::spawn(move || {
            for body in ["\n\n{\"type\":\"model\"}", "\n\n"] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut input = [0; br#"{"type":"start"}"#.len()];
                reader.read_exact(&mut input).unwrap();
                assert_eq!(&input, br#"{"type":"start"}"#);
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let start = json!({"type":"start"});
        assert_eq!(client.cli(start.clone()).await.unwrap()["type"], "model");
        assert!(client.cli(start).await.is_err());
        server.join().unwrap();
    }

    #[test]
    fn optional_cache_counters_are_counted_once_or_rejected() {
        let mut v = json!({"input_tokens":10,"output_tokens":2});
        assert_eq!(usage(&v), Some((10, 2, 0, 0)));
        v["cache_creation_input_tokens"] = json!(5);
        assert_eq!(usage(&v), Some((10, 2, 0, 5)));
        for name in [
            "cache_write_tokens",
            "cache_creation_tokens",
            "cache_creation_input_tokens",
        ] {
            v["input_tokens_details"] = json!({name:5,"cached_tokens":3});
            assert_eq!(usage(&v), Some((10, 2, 3, 5)));
            v["input_tokens_details"][name] = json!(4);
            assert!(usage(&v).is_none());
        }
        v["input_tokens_details"] = json!({"cached_tokens":6});
        assert!(usage(&v).is_none());
        v["input_tokens_details"] = json!({"cached_tokens":"3"});
        assert!(usage(&v).is_none());
    }

    #[tokio::test]
    async fn paid_turns_outlast_the_gateway_and_do_not_replay_a_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = Transport::connect(&config(), &url, "local-token").unwrap();
        let body = br#"{"model":"test-model","reasoning":{"effort":"high"}}"#.to_vec();
        let request = client.model_request(body.clone()).build().unwrap();
        assert_eq!(request.timeout(), Some(&Duration::from_secs(315)));
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
            }
            let mut data = vec![0; request.body().unwrap().as_bytes().unwrap().len()];
            reader.read_exact(&mut data).unwrap();
            write!(
                socket,
                "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
        });
        let mut events = Vec::new();
        let error = client
            .exchange(body, |event| {
                events.push(event);
                Ok(())
            })
            .await
            .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.reason, "verification request timed out");
        assert_eq!(error.diagnostic_code(), "model.request_failed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "model.started");
    }

    #[tokio::test]
    async fn paid_turns_are_metered_before_accepting_the_verdict() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut profile = config();
        let mut alternate = profile.pricing.clone();
        alternate.model = "other-route".into();
        alternate.standard = TokenRates { input: 2, output: 4, read: 1, write: 3 };
        profile.receipt_pricing.insert("alternate".into(), alternate);
        let client = Transport::connect(&profile, &url, "local-token").unwrap();
        let server = std::thread::spawn(move || {
            for i in 0..6 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, "POST /openai/v1/responses HTTP/1.1\r\n");
                let mut headers = std::collections::HashMap::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_lowercase(), value.trim().to_string());
                }
                assert_eq!(headers["authorization"], "Bearer local-token");
                let mut body = vec![0; headers["content-length"].parse().unwrap()];
                reader.read_exact(&mut body).unwrap();
                let mut value = json!({
                    "id":"resp_id","model":"test-model","reasoning":{"effort":"high"},
                    "status":"completed","output":"private-output",
                    "usage":{"input_tokens":100,"output_tokens":15,
                             "input_tokens_details":{"cached_tokens":60,"cache_write_tokens":10}}
                });
                match i {
                    1 => value["status"] = json!("incomplete"),
                    2 => value["model"] = json!("other"),
                    3 => value["reasoning"]["effort"] = json!("low"),
                    4 => {
                        value["status"] = json!("incomplete");
                        value["incomplete_details"] = json!({"reason":"max_output_tokens"});
                    }
                    _ => (),
                }
                let header = match i {
                    0 => "x-amzn-requestid: native-id\r\n",
                    4 | 5 => "x-amzn-requestid: alternate:turn-id\r\n",
                    _ => "",
                };
                let text = value.to_string();
                write!(socket, "HTTP/1.1 200 OK\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len()).unwrap();
            }
        });
        for i in 0..6 {
            let mut events = Vec::new();
            let request =
                json!({"model":"test-model","reasoning":{"effort":"high"},"input":"private-input"});
            let result = client
                .exchange(request.to_string().into_bytes(), |v| {
                    events.push(v);
                    Ok(())
                })
                .await;
            if i >= 4 {
                let (reply, charged) = result.unwrap();
                if i == 4 {
                    assert_eq!(reply["status"], "incomplete");
                    assert!(reply.get("output").is_none());
                }
                assert_eq!(charged, 30 * 2 + 15 * 4 + 60 + 10 * 3);
            } else if i == 0 {
                assert_eq!(result.unwrap().1, 30 * 3 + 15 * 10 + 60 + 10 * 5);
            } else {
                assert_eq!(result.unwrap_err().code, Code::Model);
            }
            assert_eq!(events.len(), 2);
            let (start, usage) = (&events[0], &events[1]);
            assert_eq!(start["kind"], "model.started");
            assert_eq!(start["phase"], "priority_verification");
            assert_eq!(start["id"], usage["id"]);
            assert_eq!(usage["kind"], "model.usage");
            assert_eq!(usage["measurement_source"], "bedrock_responses");
            assert_eq!(
                usage["request_id"],
                match i {
                    0 => "native-id",
                    4 | 5 => "alternate:turn-id",
                    _ => "resp_id",
                }
            );
            assert_eq!(usage["uncached_input_tokens"], 30);
            let journal = serde_json::to_string(&events).unwrap();
            assert!(!journal.contains("private-") && !journal.contains("local-token"));
        }
        server.join().unwrap();
    }
}
