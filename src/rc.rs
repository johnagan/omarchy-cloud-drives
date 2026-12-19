//! Async client for rclone's remote-control API over a private Unix socket.
//!
//! All credentials and tokens travel in request bodies on a socket inside the user's
//! 0700 runtime directory, never on command lines.

use serde_json::{Value, json};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Bisync returns its whole log on completion; bound what we are willing to hold.
pub const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RcError {
    pub message: String,
    pub status: u16,
    pub unavailable: bool,
}

impl RcError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self {
            message: message.into(),
            status,
            unavailable: false,
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: 0,
            unavailable: true,
        }
    }
}

impl fmt::Display for RcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RcError {}

#[derive(Debug, Clone)]
pub struct RcClient {
    pub socket_path: PathBuf,
}

impl RcClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RcError> {
        let body = serde_json::to_vec(&params).unwrap_or_else(|_| b"{}".to_vec());
        let req = format!(
            "POST /{method} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );

        let fut = async {
            let mut stream = UnixStream::connect(&self.socket_path)
                .await
                .map_err(|e| RcError::unavailable(format!("rclone is not reachable: {e}")))?;

            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| RcError::unavailable(format!("rclone is not reachable: {e}")))?;
            stream
                .write_all(&body)
                .await
                .map_err(|e| RcError::unavailable(format!("rclone is not reachable: {e}")))?;
            stream
                .flush()
                .await
                .map_err(|e| RcError::unavailable(format!("rclone is not reachable: {e}")))?;

            let mut raw = Vec::new();
            let mut buf = [0u8; 16 * 1024];
            let max_total = MAX_RESPONSE_BYTES + 64 * 1024;
            loop {
                let n = stream
                    .read(&mut buf)
                    .await
                    .map_err(|e| RcError::unavailable(format!("rclone is not reachable: {e}")))?;
                if n == 0 {
                    break;
                }
                if raw.len() + n > max_total {
                    return Err(RcError::new(
                        format!("rclone {method} returned too much data"),
                        0,
                    ));
                }
                raw.extend_from_slice(&buf[..n]);
            }

            parse_http_response(method, &raw)
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| RcError::new(format!("rclone {method} timed out"), 0))?
    }

    pub async fn ping(&self, timeout: Duration) -> bool {
        self.call("rc/noop", json!({}), timeout).await.is_ok()
    }
}

fn parse_http_response(method: &str, raw: &[u8]) -> Result<Value, RcError> {
    let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(RcError::unavailable("rclone returned malformed HTTP"));
    };
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| RcError::unavailable("rclone returned empty HTTP response"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RcError::unavailable("rclone returned invalid HTTP status"))?;

    let is_chunked = lines.any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });

    let body_raw = &raw[header_end + 4..];
    let body = if is_chunked {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };

    if body.len() > MAX_RESPONSE_BYTES {
        return Err(RcError::new(
            format!("rclone {method} returned too much data"),
            0,
        ));
    }

    let trimmed = String::from_utf8_lossy(&body);
    let data = if trimmed.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(&trimmed) {
            Ok(Value::Object(m)) => Value::Object(m),
            Ok(other) => json!({ "result": other }),
            Err(_) => json!({}),
        }
    };

    if status != 200 {
        // rclone echoes request parameters under "input"; only the error text is safe to surface.
        let err_msg = data
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("rclone {method} failed (HTTP {status})"));
        return Err(RcError::new(err_msg, status));
    }

    Ok(data)
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, RcError> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&data[..crlf]);
        let hex_part = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| RcError::unavailable("rclone returned invalid chunked encoding"))?;
        data = &data[crlf + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            return Err(RcError::unavailable("rclone chunked response truncated"));
        }
        if out.len() + size > MAX_RESPONSE_BYTES + 1 {
            return Err(RcError::new("rclone returned too much data", 0));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}
