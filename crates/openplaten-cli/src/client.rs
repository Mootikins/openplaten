//! Hardened loopback HTTP+JSON client for the `OpenPlaten` Hub Control API.

use std::time::Duration;

use serde_json::{Value, json};
use url::Url;
use zeroize::Zeroizing;

/// Default `OpenPlaten` Hub loopback URL.
pub const DEFAULT_HUB_URL: &str = "http://127.0.0.1:4170";

/// HTTP client talking exclusively to a loopback `platen-hub` instance.
pub struct HubClient {
    base_url: String,
    token: Zeroizing<String>,
    agent: ureq::Agent,
}

impl HubClient {
    /// Construct a new loopback-validated client.
    pub fn new(base_url: &str, token: &Zeroizing<String>) -> Result<Self, String> {
        let normalized = validate_loopback_url(base_url)?;
        if token.trim().is_empty() {
            return Err(
                "missing API token: pass --token, --token-file, or set PLATEN_HUB_API_TOKEN"
                    .to_string(),
            );
        }

        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .build();

        Ok(Self {
            base_url: normalized,
            token: Zeroizing::new(token.trim().to_string()),
            agent: ureq::Agent::new_with_config(config),
        })
    }

    /// Perform an authenticated `GET` request and parse JSON response.
    pub fn get_json(&self, path: &str) -> Result<Value, String> {
        let url = self.url_for(path);
        let response = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", self.token.as_str()))
            .call()
            .map_err(|err| format!("GET {path} failed: {err}"))?;
        parse_response("GET", path, response)
    }

    /// Perform an authenticated `POST` request with a JSON payload.
    pub fn post_json(&self, path: &str, body: &Value) -> Result<Value, String> {
        let url = self.url_for(path);
        let payload =
            serde_json::to_string(body).map_err(|err| format!("serialize body failed: {err}"))?;
        let response = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.token.as_str()))
            .header("Content-Type", "application/json")
            .send(payload.as_bytes())
            .map_err(|err| format!("POST {path} failed: {err}"))?;
        parse_response("POST", path, response)
    }

    /// Perform an authenticated `PUT` request with a JSON payload.
    pub fn put_json(&self, path: &str, body: &Value) -> Result<Value, String> {
        let url = self.url_for(path);
        let payload =
            serde_json::to_string(body).map_err(|err| format!("serialize body failed: {err}"))?;
        let response = self
            .agent
            .put(&url)
            .header("Authorization", &format!("Bearer {}", self.token.as_str()))
            .header("Content-Type", "application/json")
            .send(payload.as_bytes())
            .map_err(|err| format!("PUT {path} failed: {err}"))?;
        parse_response("PUT", path, response)
    }

    /// Perform an authenticated `DELETE` request (including required `Content-Type: application/json`).
    pub fn delete_json(&self, path: &str) -> Result<Value, String> {
        let url = self.url_for(path);
        let response = self
            .agent
            .delete(&url)
            .header("Authorization", &format!("Bearer {}", self.token.as_str()))
            .header("Content-Type", "application/json")
            .call()
            .map_err(|err| format!("DELETE {path} failed: {err}"))?;
        parse_response("DELETE", path, response)
    }

    fn url_for(&self, path: &str) -> String {
        if path.starts_with('/') {
            format!("{}{path}", self.base_url)
        } else {
            format!("{}/{path}", self.base_url)
        }
    }
}

/// Validate that `raw` is a clean `http://` loopback URL (`127.0.0.1`, `localhost`, or `[::1]`).
pub fn validate_loopback_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid --hub-url '{raw}': {err}"))?;

    if parsed.scheme() != "http" {
        return Err(format!(
            "hub Control API only supports http:// on loopback (got '{}')",
            parsed.scheme()
        ));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| format!("missing host in --hub-url '{raw}'"))?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1");
    if !is_loopback {
        return Err(format!(
            "refusing non-loopback hub URL '{raw}': platen-hub Control API is strictly loopback-only (use SSH port forwarding for remote hosts)"
        ));
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!(
            "--hub-url must not include query parameters or fragments: '{raw}'"
        ));
    }

    Ok(trimmed.to_string())
}

/// Percent-encode a single URL path segment (or query value).
pub fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Percent-encode a slash-separated relative script path while preserving `/`.
pub fn encode_rel_path(raw: &str) -> Result<String, String> {
    let cleaned = raw.trim().replace('\\', "/");
    let cleaned = cleaned.trim_start_matches('/');
    if cleaned.is_empty() {
        return Err("script path must not be empty".to_string());
    }
    let mut segments = Vec::new();
    for seg in cleaned.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("invalid script path '{raw}'"));
        }
        segments.push(encode_component(seg));
    }
    Ok(segments.join("/"))
}

fn parse_response(
    method: &str,
    path: &str,
    mut response: ureq::http::Response<ureq::Body>,
) -> Result<Value, String> {
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .unwrap_or_else(|_| String::new());

    if (200..300).contains(&status) {
        if text.trim().is_empty() {
            return Ok(json!({ "ok": true, "status": status }));
        }
        return serde_json::from_str::<Value>(&text)
            .or_else(|_| Ok(json!({ "raw": text, "status": status })));
    }

    if let Ok(err_json) = serde_json::from_str::<Value>(&text) {
        if let Some(msg) = err_json.get("error").and_then(Value::as_str) {
            let line_hint = err_json
                .get("line")
                .and_then(Value::as_u64)
                .map_or_else(String::new, |line| format!(" (line {line})"));
            return Err(format!(
                "{method} {path} -> HTTP {status}: {msg}{line_hint}"
            ));
        }
        if let Some(msg) = err_json.get("message").and_then(Value::as_str) {
            return Err(format!("{method} {path} -> HTTP {status}: {msg}"));
        }
    }

    let detail = text.trim();
    if detail.is_empty() {
        Err(format!("{method} {path} -> HTTP {status}"))
    } else {
        Err(format!("{method} {path} -> HTTP {status}: {detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_url_validation_accepts_local_and_rejects_remote() {
        assert_eq!(
            validate_loopback_url("http://127.0.0.1:4170/").unwrap(),
            "http://127.0.0.1:4170"
        );
        assert_eq!(
            validate_loopback_url("http://localhost:4170").unwrap(),
            "http://localhost:4170"
        );
        assert_eq!(
            validate_loopback_url("http://[::1]:4170").unwrap(),
            "http://[::1]:4170"
        );
        assert!(validate_loopback_url("http://192.168.1.50:4170").is_err());
        assert!(validate_loopback_url("https://127.0.0.1:4170").is_err());
        assert!(validate_loopback_url("http://127.0.0.1:4170?foo=1").is_err());
    }

    #[test]
    fn rel_path_encoding_blocks_traversal() {
        assert_eq!(
            encode_rel_path("components/pomodoro.lua").unwrap(),
            "components/pomodoro.lua"
        );
        assert_eq!(
            encode_rel_path("components\\my widget.lua").unwrap(),
            "components/my%20widget.lua"
        );
        assert!(encode_rel_path("../secret.lua").is_err());
        assert!(encode_rel_path("components/../init.lua").is_err());
        assert!(encode_rel_path("").is_err());
    }
}
