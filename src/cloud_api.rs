//! Direct HTTPS calls to cloud provider APIs with strict security invariants:
//! - Redirects are disabled (`Policy::none()`) so bearer tokens can never leak across 3xx.
//! - Response size is capped at 1 MiB.
//! - No error raised here carries a token, a secret, or anything the cloud answered.

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::redirect::Policy;
use serde_json::{Map, Value};
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BODY_BYTES: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct CloudError {
    pub message: String,
    pub status: u16,
}

impl CloudError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self {
            message: message.into(),
            status,
        }
    }
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CloudError {}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(HTTP_TIMEOUT)
            .https_only(true)
            .build()
            .expect("reqwest client")
    })
}

pub async fn get_json(url: &str, bearer: &str) -> Result<Map<String, Value>, CloudError> {
    let req = client()
        .get(url)
        .header(AUTHORIZATION, format!("Bearer {bearer}"));
    send_json(req).await
}

pub async fn post_json(
    url: &str,
    bearer: &str,
    body: &Value,
) -> Result<Map<String, Value>, CloudError> {
    let raw = serde_json::to_vec(body).map_err(|_| CloudError::new("encode error", 0))?;
    let req = client()
        .post(url)
        .header(AUTHORIZATION, format!("Bearer {bearer}"))
        .header(CONTENT_TYPE, "application/json")
        .body(raw);
    send_json(req).await
}

pub async fn post_form(url: &str, form: &[(&str, &str)]) -> Result<Map<String, Value>, CloudError> {
    let req = client().post(url).form(form);
    send_json(req).await
}

async fn send_json(req: reqwest::RequestBuilder) -> Result<Map<String, Value>, CloudError> {
    let mut resp = req.send().await.map_err(|e| {
        let kind = if e.is_timeout() {
            "Timeout"
        } else if e.is_connect() {
            "ConnectError"
        } else {
            "RequestError"
        };
        CloudError::new(format!("no answer ({kind})"), 0)
    })?;

    let status = resp.status().as_u16();
    if status != 200 {
        return Err(CloudError::new(format!("HTTP {status}"), status));
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| CloudError::new("no answer (ReadError)", 0))?
    {
        let remaining = MAX_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    let val: Value =
        serde_json::from_slice(&buf).map_err(|_| CloudError::new("unexpected answer", 0))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(CloudError::new("unexpected answer", 0)),
    }
}

/// One-time OneDrive drive lookup after OAuth sign-in (uses no-redirect HTTPS client).
pub async fn resolve_onedrive(token_json: &str) -> (Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(token_json) else {
        return (None, None);
    };
    let Some(token) = val.get("access_token").and_then(Value::as_str) else {
        return (None, None);
    };
    if token.is_empty() {
        return (None, None);
    }
    let Ok(data) = get_json("https://graph.microsoft.com/v1.0/me/drive", token).await else {
        return (None, None);
    };
    let id = data.get("id").and_then(Value::as_str).map(str::to_string);
    let dtype = data
        .get("driveType")
        .and_then(Value::as_str)
        .unwrap_or("personal")
        .to_string();
    (id, Some(dtype))
}

/// One-time pCloud API host lookup after OAuth sign-in (US vs EU, no-redirect HTTPS client).
pub async fn resolve_pcloud_host(token_json: &str) -> Option<String> {
    let val = serde_json::from_str::<Value>(token_json).ok()?;
    let token = val.get("access_token").and_then(Value::as_str)?;
    if token.is_empty() {
        return None;
    }
    for host in ["api.pcloud.com", "eapi.pcloud.com"] {
        let url = format!("https://{host}/userinfo");
        if let Ok(data) = get_json(&url, token).await
            && data.get("result").and_then(Value::as_i64) == Some(0)
        {
            return Some(host.to_string());
        }
    }
    None
}
