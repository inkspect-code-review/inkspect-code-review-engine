//! Translate Git failures into bounded, credential-free diagnostics.
use crate::error::{err, Code, EngineError, Result};
use serde::Serialize;
use std::collections::VecDeque;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

#[derive(Clone, Debug, Serialize)]
pub struct GitFailure {
    pub operation: &'static str,
    cause: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    os_error: Option<i32>,
}

impl GitFailure {
    fn new(operation: &'static str, cause: &'static str) -> Self {
        Self {
            operation,
            cause,
            exit_code: None,
            signal: None,
            os_error: None,
        }
    }

    fn into_error(self) -> EngineError {
        let mut error = err(
            Code::Source,
            format!("{} failed ({})", self.operation, self.cause),
        );
        error.git = Some(self);
        error
    }
}

pub fn io_error(
    operation: &'static str,
    cause: &'static str,
    error: std::io::Error,
) -> EngineError {
    let mut failure = GitFailure::new(operation, cause);
    failure.os_error = error.raw_os_error();
    failure.into_error()
}

// Only engine-owned labels leave this function. Git and remote stderr can
// include authentication material, paths and arbitrary server responses.
fn classify(stderr: &[u8]) -> &'static str {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    for (needle, cause) in [
        ("returned error: 429", "rate limited"),
        ("returned error: 403", "http 403"),
        ("returned error: 401", "http 401"),
        ("returned error: 404", "http 404"),
        ("returned error: 5", "remote server error"),
        (
            "repository not found",
            "repository not found or inaccessible",
        ),
        ("authentication failed", "authentication failed"),
        ("could not read username", "credentials unavailable"),
        ("could not resolve host", "DNS resolution failed"),
        ("failed to connect", "connection failed"),
        ("connection reset", "connection reset"),
        ("timed out", "connection timed out"),
        ("certificate", "TLS certificate error"),
        ("not our ref", "requested revision unavailable"),
        ("couldn't find remote ref", "requested revision unavailable"),
        ("no space left on device", "disk full"),
        ("read-only file system", "read-only filesystem"),
        ("permission denied", "permission denied"),
        ("not a git repository", "invalid git directory"),
        ("early eof", "incomplete transfer"),
    ] {
        if message.contains(needle) {
            return cause;
        }
    }
    "unclassified git error"
}

// Drain the whole pipe to avoid blocking Git, retaining only its last 16 KiB.
async fn stderr_tail(mut stream: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    const LIMIT: usize = 16 * 1024;
    let mut tail = VecDeque::with_capacity(LIMIT);
    let mut buffer = [0; 4096];
    loop {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            return Ok(tail.into());
        }
        tail.drain(..(tail.len() + n).saturating_sub(LIMIT));
        tail.extend(&buffer[..n]);
    }
}

pub async fn run(cmd: Command, operation: &'static str, limit: Option<u64>) -> Result<Vec<u8>> {
    run_with_input(cmd, operation, limit, None).await
}

pub async fn run_with_input(mut cmd: Command, operation: &'static str, limit: Option<u64>, input: Option<&[u8]>) -> Result<Vec<u8>> {
    if input.is_some() { cmd.stdin(Stdio::piped()); }
    let mut child = cmd
        .kill_on_drop(true)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io_error(operation, "spawn", e))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take().expect("configured stderr pipe");
    let read_stdout = async {
        let mut bytes = Vec::new();
        if let Some(stream) = stdout {
            stream
                .take(limit.unwrap_or(u64::MAX).saturating_add(1))
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| io_error(operation, "read stdout", e))?;
            if limit.is_some_and(|max| bytes.len() as u64 > max) {
                return Err(err(Code::Source, "diff exceeds worker memory allowance"));
            }
        }
        Ok(bytes)
    };
    let stdin = child.stdin.take();
    let ((), bytes, stderr, status) = tokio::try_join!(
        async move {
            use tokio::io::AsyncWriteExt;
            if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
                pipe.write_all(bytes).await.map_err(|e| io_error(operation, "write stdin", e))?;
            }
            Ok(())
        },
        read_stdout,
        async {
            stderr_tail(stderr)
                .await
                .map_err(|e| io_error(operation, "read stderr", e))
        },
        async {
            child
                .wait()
                .await
                .map_err(|e| io_error(operation, "wait", e))
        },
    )?;
    if status.success() || (operation == "source.git_grep" && status.code() == Some(1) && stderr.is_empty() && bytes.is_empty()) {
        return Ok(bytes);
    }

    let mut failure = GitFailure::new(operation, classify(&stderr));
    failure.exit_code = status.code();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        failure.signal = status.signal();
    }
    Err(failure.into_error())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    fn fixture(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]).stdout(Stdio::piped());
        cmd
    }

    #[tokio::test]
    async fn classifies_late_errors_and_excludes_private_output() {
        let cmd = fixture("head -c 131072 /dev/zero >&2; echo 'fatal: Authentication failed for private-path secret-token' >&2; exit 128");
        let failure = run(cmd, "source.clone_fetch", None).await.unwrap_err();
        assert_eq!(failure.code, Code::Source);
        assert_eq!(failure.diagnostic_code(), "source.clone_fetch");
        let detail = serde_json::to_value(failure.git.as_ref().unwrap()).unwrap();
        assert_eq!(detail["exit_code"], 128);
        assert_eq!(detail["cause"], "authentication failed");
        assert!(!format!("{failure:?}").contains("secret-token"));
        assert!(!detail.to_string().contains("private-path"));
    }

    #[tokio::test]
    async fn unknown_errors_and_signals_still_identify_the_step() {
        let failure = run(
            fixture("echo private-value >&2; exit 2"),
            "source.clone_remote",
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.git.unwrap().cause, "unclassified git error");
        let failure = run(fixture("kill -TERM $$"), "source.clone_init", None)
            .await
            .unwrap_err();
        assert_eq!(failure.git.unwrap().signal, Some(15));
    }

    #[tokio::test]
    async fn drains_both_pipes_and_preserves_stdout_limit() {
        let output = run(
            fixture("head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2"),
            "source.git_diff",
            Some(131072),
        )
        .await
        .unwrap();
        assert_eq!(output.len(), 131072);
        let failure = run(fixture("printf 12345"), "source.git_diff", Some(4))
            .await
            .unwrap_err();
        assert_eq!(failure.reason, "diff exceeds worker memory allowance");
    }
}
