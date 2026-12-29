//! Async host-bridge trait, HTTP SSRF/size policy, and Rust-owned versioned [`StateStore`].
//!
//! Matches `docs/ARCHITECTURE.md` (§6.2 & §6.3).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use openplaten_agent::ActionContext;
use openplaten_protocol::OverlayShow;
use serde::{Deserialize, Serialize};
use url::{Host, Url};
use uuid::Uuid;

use crate::error::LuaHostErr;

/// Default maximum HTTP request body size (256 KiB).
pub const DEFAULT_HTTP_MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Default maximum HTTP response body size (1 MiB).
pub const DEFAULT_HTTP_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Default maximum HTTP timeout (10 seconds).
pub const DEFAULT_HTTP_MAX_TIMEOUT_MS: u64 = 10_000;
/// Default HTTP timeout when omitted by script (5 seconds).
pub const DEFAULT_HTTP_DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Default maximum HTTP headers per request or response.
pub const DEFAULT_HTTP_MAX_HEADERS: usize = 32;
/// Default maximum HTTP header name length in bytes.
pub const DEFAULT_HTTP_MAX_HEADER_KEY_BYTES: usize = 128;
/// Default maximum HTTP header value length in bytes.
pub const DEFAULT_HTTP_MAX_HEADER_VALUE_BYTES: usize = 4096;
/// Default maximum cumulative HTTP headers byte size (keys + values) per request or response (16 KiB).
pub const DEFAULT_HTTP_MAX_HEADERS_TOTAL_BYTES: usize = 16 * 1024;

/// Default maximum state entries per script scope.
pub const DEFAULT_STATE_MAX_ENTRIES: usize = 256;
/// Default maximum number of distinct script scopes in [`StateStore`].
pub const DEFAULT_STATE_MAX_SCOPES: usize = 128;
/// Default maximum UTF-8 key length in [`StateStore`].
pub const DEFAULT_STATE_MAX_KEY_BYTES: usize = 128;
/// Default maximum JSON-serialized value size in [`StateStore`] (64 KiB).
pub const DEFAULT_STATE_MAX_VALUE_BYTES: usize = 64 * 1024;

/// Default timeout for allowlisted `ctx:exec(...)` calls (1.5 seconds).
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 1_500;
/// Maximum permitted timeout for `ctx:exec(...)` calls (5 seconds).
pub const MAX_EXEC_TIMEOUT_MS: u64 = 5_000;
/// Default stdout/stderr cap for `ctx:exec(...)` calls (256 KiB).
pub const DEFAULT_EXEC_MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum stdout/stderr cap for `ctx:exec(...)` calls (512 KiB).
pub const MAX_EXEC_MAX_OUTPUT_BYTES: usize = 512 * 1024;
/// Maximum number of arguments accepted by `ctx:exec(...)`.
pub const MAX_EXEC_ARGS: usize = 64;
/// Maximum byte length of a single argument passed to `ctx:exec(...)`.
pub const MAX_EXEC_ARG_BYTES: usize = 4096;
/// Maximum byte length of the `program` name passed to `ctx:exec(...)`.
pub const MAX_EXEC_PROGRAM_BYTES: usize = 256;

/// Maximum raw image/SVG bytes accepted by `ctx:ui():upload_image(opts)` (4 MiB).
pub const MAX_UPLOAD_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Default width/height for `ctx:ui():upload_image(opts)` when omitted (96 px).
pub const DEFAULT_UPLOAD_IMAGE_DIM: u16 = 96;
/// Maximum width/height accepted by `ctx:ui():upload_image(opts)` (600 px).
pub const MAX_UPLOAD_IMAGE_DIM: u16 = 600;

/// Boxed `Send` future returned by [`LuaHostBridge`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Immutable interaction metadata captured at widget-event start (`docs/ARCHITECTURE.md` §2.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionMeta {
    /// Persistent identifier of the originating deck.
    pub deck_id: String,
    /// Unique identifier for this user interaction.
    pub interaction_id: Uuid,
    /// Committed scene revision active when the interaction started.
    pub scene_revision: u64,
    /// Active target computer ID captured at interaction start (`ctx:host("active")` resolves here).
    pub active_target_id: String,
    /// Monotonic Hub↔Agent session identifier for the active target.
    pub target_session: u64,
    /// Originating widget ID, if triggered by a widget interaction.
    pub widget_id: Option<String>,
    /// Originating input event kind (e.g. `"press"`, `"long_press"`, `"slider_move"`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<String>,
    /// Optional wall-clock execution deadline as Unix epoch milliseconds.
    pub deadline_unix_ms: Option<u64>,
}

impl InteractionMeta {
    /// Creates a new [`InteractionMeta`] for a widget or timer interaction.
    #[must_use]
    pub fn new(
        deck_id: impl Into<String>,
        active_target_id: impl Into<String>,
        scene_revision: u64,
    ) -> Self {
        Self {
            deck_id: deck_id.into(),
            interaction_id: Uuid::new_v4(),
            scene_revision,
            active_target_id: active_target_id.into(),
            target_session: 0,
            widget_id: None,
            event_kind: None,
            deadline_unix_ms: None,
        }
    }

    /// Converts this interaction metadata into a [`openplaten_agent::ActionContext`] targeting `resolved_target_id`.
    #[must_use]
    pub fn to_action_context(&self, resolved_target_id: impl Into<String>) -> ActionContext {
        let deadline = self
            .deadline_unix_ms
            .map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
        ActionContext {
            deck_id: self.deck_id.clone(),
            interaction_id: self.interaction_id,
            scene_revision: self.scene_revision,
            target_id: resolved_target_id.into(),
            target_session: self.target_session,
            deadline,
        }
    }

    /// Returns `true` if `deadline_unix_ms` is set and has already elapsed.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        let Some(deadline_ms) = self.deadline_unix_ms else {
            return false;
        };
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        now_ms > deadline_ms
    }
}

/// Typed host commands exposed via `ctx:host(id):<method>(...)` (`docs/ARCHITECTURE.md` §6.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostActionCmd {
    /// Invoke a keyboard shortcut (physical/logical key + modifier list).
    Hotkey {
        /// Primary key name (e.g. `"m"`, `"f13"`, `"space"`).
        key: String,
        /// Modifier list (e.g. `["ctrl", "shift"]` or `["mod"]`).
        #[serde(default)]
        mods: Vec<String>,
    },
    /// Inject Unicode text on the target host.
    TypeText { text: String },
    /// Launch a locally allowlisted application by ID or name.
    Launch { app: String },
    /// Media transport command (`"play_pause"`, `"play"`, `"pause"`, `"stop"`, `"next"`, `"previous"`, `"mute_toggle"`).
    Media { cmd: String },
    /// Set absolute volume (`0.0..=1.0` or `0..=1000` normalized to `0.0..=1.0`).
    VolumeSet {
        level: f64,
        #[serde(default)]
        target: Option<String>,
    },
    /// Enumerate available audio output devices on the target host.
    AudioOutputs,
    /// Query host resource/health telemetry.
    Stats,
    /// Generic/extensible host action for future capabilities or integrations.
    Custom {
        action: String,
        #[serde(default)]
        params: serde_json::Value,
    },
}

/// Outbound HTTP request options passed from Lua `ctx:http():request(opts)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRequestOpts {
    /// HTTP verb (e.g. `"GET"`, `"POST"`, `"PUT"`, `"PATCH"`, `"DELETE"`, `"HEAD"`).
    pub method: String,
    /// Destination URL (`http://` or `https://`; canonicalized by [`HttpPolicy::validate_request`]).
    pub url: String,
    /// Request headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Optional UTF-8 request body.
    #[serde(default)]
    pub body: Option<String>,
    /// Effective timeout in milliseconds (clamped to [`HttpPolicy::max_timeout_ms`]).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Effective response size ceiling in bytes (clamped to [`HttpPolicy::max_response_bytes`]).
    #[serde(default)]
    pub max_response_bytes: Option<usize>,
    /// Whether the HTTP client may follow 3xx redirects (default: `false` to prevent SSRF redirect bypasses).
    #[serde(default)]
    pub follow_redirects: bool,
}

/// Outbound HTTP response returned to Lua scripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`, `404`).
    pub status: u16,
    /// Response headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Response body string.
    pub body: String,
}

/// Request payload for capability-gated, zero-shell `ctx:exec(program, args, opts)` invocations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Allowlisted executable name (no shell interpretation).
    pub program: String,
    /// Command-line arguments passed directly to `argv`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Wall-clock timeout in milliseconds (clamped to [`MAX_EXEC_TIMEOUT_MS`]).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Maximum stdout/stderr bytes captured per stream (clamped to [`MAX_EXEC_MAX_OUTPUT_BYTES`]).
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

/// Response returned to Lua scripts from `ctx:exec(program, args, opts)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResponse {
    /// `true` when the process exited with status code `0`.
    pub ok: bool,
    /// Process exit code, or `None` if terminated by signal.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Captured UTF-8 stdout (lossy-converted if non-UTF-8, truncated to `max_output_bytes`).
    pub stdout: String,
    /// Captured UTF-8 stderr (lossy-converted if non-UTF-8, truncated to `max_output_bytes`).
    pub stderr: String,
}

/// Options passed to `ctx:ui():upload_image(opts)` to fetch or ingest and transcode an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadImageOpts {
    /// Remote image URL (`http://` or `https://`), mutually exclusive with `bytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Raw PNG/JPEG/WebP/SVG bytes from Lua, mutually exclusive with `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<Vec<u8>>,
    /// Target width in pixels (default `96`, clamped `1..=600`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u16>,
    /// Target height in pixels (default `96`, clamped `1..=600`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u16>,
    /// Resize/fit mode (`"cover" | "contain" | "stretch"`, default `"contain"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit: Option<String>,
    /// Target LVGL format (`"rgb565" | "rgb565a8"`, default `"rgb565"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Optional fetch timeout in milliseconds when `url` is provided (clamped via `HttpPolicy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Metadata returned to Lua scripts from `ctx:ui():upload_image(opts)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedImageInfo {
    /// 32-character lowercase hex `hash16` cache key.
    pub hash16: String,
    /// Encoded image width in pixels.
    pub width: u16,
    /// Encoded image height in pixels.
    pub height: u16,
    /// Total encoded LVGL binary length in bytes.
    pub byte_len: usize,
}

/// Live media snapshot returned to Lua scripts from `ctx:get_media()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LuaMediaSnapshot {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub is_playing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    pub source_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_hash16: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_src_w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_src_h: Option<u32>,
    pub art_target_dim: u16,
}

/// Security and resource limits enforced on `ctx:http()` requests before calling the bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpPolicy {
    /// Allow connecting to private/loopback/link-local hosts (default: `false`, SSRF-safe).
    pub allow_private_networks: bool,
    /// Allow following HTTP redirects (default: `false` to prevent SSRF redirect bypasses).
    pub follow_redirects: bool,
    /// Explicit host allowlist (exact case-insensitive hostname/IP match).
    /// When non-empty, ONLY listed hosts are permitted (and allowed even if private).
    pub allowed_hosts: Vec<String>,
    /// Additional hosts permitted to resolve to private/loopback/link-local IPs without
    /// restricting public internet requests (used by `HubConfig::lua_allowed_http_hosts`).
    pub allow_private_hosts: Vec<String>,
    /// Maximum outbound request body size in bytes.
    pub max_request_bytes: usize,
    /// Maximum inbound response body size in bytes.
    pub max_response_bytes: usize,
    /// Maximum timeout in milliseconds.
    pub max_timeout_ms: u64,
    /// Default timeout in milliseconds when script omits `timeout_ms`.
    pub default_timeout_ms: u64,
    /// Maximum number of request or response headers.
    pub max_headers: usize,
    /// Maximum byte length of a single HTTP header name.
    pub max_header_key_bytes: usize,
    /// Maximum byte length of a single HTTP header value.
    pub max_header_value_bytes: usize,
    /// Maximum cumulative byte size of all HTTP header keys + values.
    pub max_headers_total_bytes: usize,
}

impl Default for HttpPolicy {
    fn default() -> Self {
        Self {
            allow_private_networks: false,
            follow_redirects: false,
            allowed_hosts: Vec::new(),
            allow_private_hosts: Vec::new(),
            max_request_bytes: DEFAULT_HTTP_MAX_REQUEST_BYTES,
            max_response_bytes: DEFAULT_HTTP_MAX_RESPONSE_BYTES,
            max_timeout_ms: DEFAULT_HTTP_MAX_TIMEOUT_MS,
            default_timeout_ms: DEFAULT_HTTP_DEFAULT_TIMEOUT_MS,
            max_headers: DEFAULT_HTTP_MAX_HEADERS,
            max_header_key_bytes: DEFAULT_HTTP_MAX_HEADER_KEY_BYTES,
            max_header_value_bytes: DEFAULT_HTTP_MAX_HEADER_VALUE_BYTES,
            max_headers_total_bytes: DEFAULT_HTTP_MAX_HEADERS_TOTAL_BYTES,
        }
    }
}

impl HttpPolicy {
    /// Validates and normalizes `opts` against SSRF, scheme, size, header, redirect, and timeout limits.
    ///
    /// Uses the canonical WHATWG URL parser (`url::Url::parse`) and writes the normalized URL back
    /// into `opts.url` so shorthand IPs (`127.1`, `0177.0.0.1`, `0x7f.0.0.1`) and authority
    /// backslashes (`127.0.0.1\foo`) cannot bypass SSRF checks.
    #[allow(clippy::too_many_lines)]
    pub fn validate_request(
        &self,
        mut opts: HttpRequestOpts,
    ) -> Result<HttpRequestOpts, LuaHostErr> {
        let method = opts.method.trim().to_ascii_uppercase();
        if !matches!(
            method.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
        ) {
            return Err(LuaHostErr::script_error(format!(
                "unsupported HTTP method `{}`",
                opts.method
            )));
        }
        opts.method = method;

        if opts.follow_redirects && !self.follow_redirects {
            return Err(LuaHostErr::permission_denied(
                "HTTP redirects are disabled by SSRF policy",
            ));
        }

        let raw_url = opts.url.trim();
        if raw_url.is_empty()
            || raw_url.len() > 4096
            || raw_url.bytes().any(|b| b < 0x20 || b == 0x7F)
        {
            return Err(LuaHostErr::script_error("invalid or malformed URL"));
        }

        let parsed = Url::parse(raw_url)
            .map_err(|e| LuaHostErr::script_error(format!("invalid or malformed URL: {e}")))?;

        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(LuaHostErr::permission_denied(
                "only http:// and https:// URL schemes are permitted",
            ));
        }

        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(LuaHostErr::permission_denied(
                "embedded URL credentials are not permitted",
            ));
        }

        let Some(host) = parsed.host() else {
            return Err(LuaHostErr::script_error("URL is missing a host"));
        };

        // Reject raw IPv6 zone IDs (`%`) or percent-encoded host bypasses in the parsed host.
        let host_str = parsed.host_str().unwrap_or("");
        if host_str.is_empty() || host_str.contains('%') {
            return Err(LuaHostErr::permission_denied(
                "IPv6 zone IDs and percent-encoded hostnames are not permitted",
            ));
        }

        let host_canonical = match &host {
            Host::Ipv4(v4) => v4.to_string(),
            Host::Ipv6(v6) => v6.to_string(),
            Host::Domain(d) => d.to_ascii_lowercase(),
        };

        let explicitly_allowed = self.allowed_hosts.iter().any(|h| {
            let trimmed = h.trim().trim_start_matches('[').trim_end_matches(']');
            trimmed.eq_ignore_ascii_case(&host_canonical)
        });
        let private_host_allowed = self.allow_private_hosts.iter().any(|h| {
            let trimmed = h.trim().trim_start_matches('[').trim_end_matches(']');
            trimmed.eq_ignore_ascii_case(&host_canonical)
        });

        if !self.allowed_hosts.is_empty() && !explicitly_allowed {
            return Err(LuaHostErr::permission_denied(format!(
                "HTTP host `{host_canonical}` is not in the configured allowlist"
            )));
        }

        if !explicitly_allowed && !private_host_allowed && !self.allow_private_networks {
            match host {
                Host::Ipv4(v4) => {
                    if is_blocked_ipv4(v4) {
                        return Err(LuaHostErr::permission_denied(format!(
                            "HTTP access to reserved/private IPv4 host `{v4}` is blocked by SSRF policy"
                        )));
                    }
                }
                Host::Ipv6(v6) => {
                    if is_blocked_ipv6(v6) {
                        return Err(LuaHostErr::permission_denied(format!(
                            "HTTP access to reserved/private IPv6 host `{v6}` is blocked by SSRF policy"
                        )));
                    }
                }
                Host::Domain(domain) => {
                    if is_blocked_ssrf_domain(&domain.to_ascii_lowercase()) {
                        return Err(LuaHostErr::permission_denied(format!(
                            "HTTP access to private/loopback/metadata host `{domain}` is blocked by SSRF policy"
                        )));
                    }
                }
            }
        }

        // Write canonicalized URL back so the transport sees the exact validated target.
        opts.url = parsed.into();

        self.validate_headers(&opts.headers, "request")?;

        if let Some(body) = &opts.body
            && body.len() > self.max_request_bytes
        {
            return Err(LuaHostErr::budget_exceeded(format!(
                "HTTP request body ({} bytes) exceeds limit ({} bytes)",
                body.len(),
                self.max_request_bytes
            )));
        }

        let requested_timeout = opts.timeout_ms.unwrap_or(self.default_timeout_ms);
        if requested_timeout == 0 {
            return Err(LuaHostErr::script_error("HTTP timeout_ms must be > 0"));
        }
        opts.timeout_ms = Some(requested_timeout.min(self.max_timeout_ms));

        let requested_max_resp = opts.max_response_bytes.unwrap_or(self.max_response_bytes);
        if requested_max_resp == 0 {
            return Err(LuaHostErr::script_error(
                "HTTP max_response_bytes must be > 0",
            ));
        }
        opts.max_response_bytes = Some(requested_max_resp.min(self.max_response_bytes));

        Ok(opts)
    }

    /// Validates a DNS-resolved IP address immediately before TCP connection (defeats DNS rebinding).
    pub fn validate_ip(&self, ip: IpAddr) -> Result<(), LuaHostErr> {
        let ip_str = ip.to_string();
        let explicitly_allowed = self.allowed_hosts.iter().any(|h| {
            let trimmed = h.trim().trim_start_matches('[').trim_end_matches(']');
            trimmed.eq_ignore_ascii_case(&ip_str)
        });
        if explicitly_allowed || self.allow_private_networks {
            return Ok(());
        }
        if is_blocked_ip(ip) {
            return Err(LuaHostErr::permission_denied(format!(
                "resolved IP `{ip}` is in a reserved/private range blocked by SSRF policy"
            )));
        }
        Ok(())
    }

    /// Validates an HTTP response against body size, header count, and header length limits.
    pub fn validate_response(
        &self,
        resp: HttpResponse,
        effective_max_bytes: usize,
    ) -> Result<HttpResponse, LuaHostErr> {
        let cap = effective_max_bytes.min(self.max_response_bytes);
        if resp.body.len() > cap {
            return Err(LuaHostErr::budget_exceeded(format!(
                "HTTP response body ({} bytes) exceeds limit ({cap} bytes)",
                resp.body.len()
            )));
        }
        self.validate_headers(&resp.headers, "response")?;
        Ok(resp)
    }

    fn validate_headers(
        &self,
        headers: &BTreeMap<String, String>,
        kind: &str,
    ) -> Result<(), LuaHostErr> {
        if headers.len() > self.max_headers {
            return Err(LuaHostErr::budget_exceeded(format!(
                "HTTP {kind} exceeded maximum header count ({})",
                self.max_headers
            )));
        }
        let mut total_bytes: usize = 0;
        for (k, v) in headers {
            if k.is_empty()
                || k.len() > self.max_header_key_bytes
                || k.bytes().any(|b| b <= 0x20 || b == b':' || b >= 0x7F)
            {
                return Err(LuaHostErr::script_error(format!(
                    "invalid or oversized HTTP {kind} header name"
                )));
            }
            if v.len() > self.max_header_value_bytes
                || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            {
                return Err(LuaHostErr::script_error(format!(
                    "invalid or oversized HTTP {kind} header value"
                )));
            }
            total_bytes = total_bytes.saturating_add(k.len()).saturating_add(v.len());
            if total_bytes > self.max_headers_total_bytes {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "HTTP {kind} cumulative header size exceeds limit ({} bytes)",
                    self.max_headers_total_bytes
                )));
            }
        }
        Ok(())
    }
}

#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_blocked_ssrf_domain(host_lower: &str) -> bool {
    let trimmed = host_lower.trim_end_matches('.');
    if trimmed == "localhost"
        || trimmed.ends_with(".localhost")
        || trimmed.ends_with(".local")
        || trimmed.ends_with(".internal")
        || trimmed == "metadata.google.internal"
    {
        return true;
    }

    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return is_blocked_ip(ip);
    }

    // Reject numeric integer / octal / hex IPv4 bypasses.
    trimmed.starts_with("0x") || trimmed.chars().all(|c| c.is_ascii_digit())
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        // "This network" 0.0.0.0/8
        || octets[0] == 0
        // Shared CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // IETF Protocol Assignments 192.0.0.0/24
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // Benchmarking 198.18.0.0/15
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        // Reserved for future use 240.0.0.0/4
        || octets[0] >= 240
}

fn is_blocked_ipv6(v6: Ipv6Addr) -> bool {
    let seg = v6.segments();
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // IPv4-mapped ::ffff:0:0/96
        || v6.to_ipv4_mapped().is_some()
        // IPv4-compatible ::/96 (covers ::a.b.c.d)
        || seg[0..6] == [0, 0, 0, 0, 0, 0]
        // IPv4-translated ::ffff:0:0:0/96
        || (seg[0..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0)
        // NAT64 well-known prefix 64:ff9b::/96
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0])
        // NAT64 local-use prefix 64:ff9b:1::/48
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
        // 6to4 2002::/16
        || seg[0] == 0x2002
        // Teredo 2001::/32
        || (seg[0] == 0x2001 && seg[1] == 0x0000)
        // Documentation 2001:db8::/32
        || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        // Unique Local Addresses fc00::/7
        || (seg[0] & 0xfe00) == 0xfc00
        // Link-Local fe80::/10
        || (seg[0] & 0xffc0) == 0xfe80
        // Deprecated Site-Local fec0::/10
        || (seg[0] & 0xffc0) == 0xfec0
}

/// Async host-bridge interface implemented by `openplaten-hub` (and mocked deterministically in tests).
pub trait LuaHostBridge: Send + Sync + 'static {
    /// Dispatches a host action to `target_id` using the immutable [`InteractionMeta`].
    fn host_action<'a>(
        &'a self,
        ctx_meta: &'a InteractionMeta,
        target_id: &'a str,
        cmd: HostActionCmd,
    ) -> BoxFuture<'a, Result<serde_json::Value, LuaHostErr>>;

    /// Emits a coalesced widget UI patch.
    fn ui_patch<'a>(
        &'a self,
        widget_id: &'a str,
        patch_json: serde_json::Value,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>>;

    /// Displays a transient toast notification on the deck.
    fn ui_toast<'a>(
        &'a self,
        message: &'a str,
        duration_ms: u32,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>>;

    /// Switches the active deck tab.
    fn ui_switch_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>>;

    /// Pushes a dynamic layer onto the active tab's layer stack.
    fn ui_push_layer(&self, layer_json: serde_json::Value)
    -> BoxFuture<'_, Result<(), LuaHostErr>>;

    /// Pops the topmost dynamic/folder layer from `tab_id`.
    fn ui_pop_layer<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>>;

    /// Displays a modal overlay sheet/drawer on the deck.
    fn ui_push_overlay(
        &self,
        overlay_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>>;

    /// Displays a selectable picker modal overlay (`OverlayShow`, `msg_type = 40`) on the deck.
    ///
    /// When `broadcast` is `false` and `deck_id` is `Some(id)`, targets only that deck.
    /// Otherwise broadcasts to all connected capable decks.
    fn show_overlay<'a>(
        &'a self,
        _deck_id: Option<&'a str>,
        _broadcast: bool,
        _overlay: OverlayShow,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "ui:modal() is not supported by this host bridge",
            ))
        })
    }

    /// Dismisses an active picker modal overlay (`OverlayDismiss`, `msg_type = 41`) on the deck.
    ///
    /// When `broadcast` is `false` and `deck_id` is `Some(id)`, targets only that deck.
    /// Otherwise broadcasts to all connected capable decks.
    fn dismiss_overlay<'a>(
        &'a self,
        _deck_id: Option<&'a str>,
        _broadcast: bool,
        _overlay_id: Option<String>,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "ui:dismiss_modal() is not supported by this host bridge",
            ))
        })
    }

    /// Performs a validated outbound HTTP request.
    fn http_request(
        &self,
        opts: HttpRequestOpts,
    ) -> BoxFuture<'_, Result<HttpResponse, LuaHostErr>>;

    /// Executes an explicitly allowlisted local executable with direct `argv` (zero shell).
    ///
    /// Denied by default unless the host bridge explicitly configures an executable allowlist.
    fn exec_process(&self, _req: ExecRequest) -> BoxFuture<'_, Result<ExecResponse, LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::permission_denied(
                "ctx:exec() is disabled by default (configure lua_allowed_exec on openplaten-hub)",
            ))
        })
    }

    /// Fetches (via SSRF-safe HTTP when `opts.url` is set) or ingests raw bytes and transcodes
    /// them into the Hub's content-addressed LVGL asset store for `ctx:ui():upload_image(opts)`.
    fn upload_image(
        &self,
        _opts: UploadImageOpts,
    ) -> BoxFuture<'_, Result<UploadedImageInfo, LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "ui:upload_image() is not supported by this host bridge",
            ))
        })
    }

    /// Returns a snapshot of currently active media playback metadata for `ctx:get_media()`.
    fn get_media(&self) -> BoxFuture<'_, Result<Option<LuaMediaSnapshot>, LuaHostErr>> {
        Box::pin(async { Ok(None) })
    }
}

/// Bounded capacity settings for [`StateStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateStoreConfig {
    /// Maximum keys allowed per script scope.
    pub max_entries_per_scope: usize,
    /// Maximum distinct script scopes allowed in the store.
    pub max_scopes: usize,
    /// Maximum UTF-8 byte length of a key.
    pub max_key_bytes: usize,
    /// Maximum JSON-serialized byte length of a single value.
    pub max_value_bytes: usize,
}

impl Default for StateStoreConfig {
    fn default() -> Self {
        Self {
            max_entries_per_scope: DEFAULT_STATE_MAX_ENTRIES,
            max_scopes: DEFAULT_STATE_MAX_SCOPES,
            max_key_bytes: DEFAULT_STATE_MAX_KEY_BYTES,
            max_value_bytes: DEFAULT_STATE_MAX_VALUE_BYTES,
        }
    }
}

#[derive(Debug, Default)]
struct ScopeState {
    version: u64,
    entries: BTreeMap<String, serde_json::Value>,
}

/// Rust-owned versioned JSON KV store surviving Lua VM reloads cleanly (`docs/ARCHITECTURE.md` §6.2).
///
/// Uses a short-lived synchronous `RwLock` (never held across `.await`).
#[derive(Debug)]
pub struct StateStore {
    config: StateStoreConfig,
    scopes: RwLock<HashMap<String, ScopeState>>,
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new(StateStoreConfig::default())
    }
}

impl StateStore {
    /// Creates a new bounded [`StateStore`].
    #[must_use]
    pub fn new(config: StateStoreConfig) -> Self {
        Self {
            config,
            scopes: RwLock::new(HashMap::new()),
        }
    }

    /// Returns the configured limits of this store.
    #[must_use]
    pub const fn config(&self) -> StateStoreConfig {
        self.config
    }

    /// Reads a value and its scope version from `scope`.
    #[must_use]
    pub fn get(&self, scope: &str, key: &str) -> Option<(u64, serde_json::Value)> {
        let guard = self
            .scopes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = guard.get(scope)?;
        state
            .entries
            .get(key)
            .cloned()
            .map(|val| (state.version, val))
    }

    /// Inserts or updates `key` in `scope`, enforcing key/value byte limits and max entry count.
    /// Returns the new monotonic scope version.
    pub fn set(&self, scope: &str, key: &str, value: serde_json::Value) -> Result<u64, LuaHostErr> {
        if key.is_empty() || key.len() > self.config.max_key_bytes {
            return Err(LuaHostErr::script_error(format!(
                "state key length ({}) must be in 1..={}",
                key.len(),
                self.config.max_key_bytes
            )));
        }

        let serialized_len = serde_json::to_vec(&value)
            .map_err(|e| {
                LuaHostErr::script_error(format!("state value serialization failed: {e}"))
            })?
            .len();
        if serialized_len > self.config.max_value_bytes {
            return Err(LuaHostErr::budget_exceeded(format!(
                "state value ({serialized_len} bytes) exceeds limit ({} bytes)",
                self.config.max_value_bytes
            )));
        }

        let mut guard = self
            .scopes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if !guard.contains_key(scope) && guard.len() >= self.config.max_scopes {
            return Err(LuaHostErr::budget_exceeded(format!(
                "state store reached maximum scope limit ({})",
                self.config.max_scopes
            )));
        }

        let state = guard.entry(scope.to_owned()).or_default();
        if !state.entries.contains_key(key)
            && state.entries.len() >= self.config.max_entries_per_scope
        {
            return Err(LuaHostErr::budget_exceeded(format!(
                "state scope `{scope}` reached maximum entry limit ({})",
                self.config.max_entries_per_scope
            )));
        }

        state.entries.insert(key.to_owned(), value);
        state.version = state.version.saturating_add(1);
        Ok(state.version)
    }

    /// Deletes `key` from `scope`, returning the new version if the key existed.
    pub fn delete(&self, scope: &str, key: &str) -> Option<u64> {
        let mut guard = self
            .scopes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = guard.get_mut(scope)?;
        state.entries.remove(key)?;
        state.version = state.version.saturating_add(1);
        Some(state.version)
    }

    /// Lists all keys currently stored in `scope`.
    #[must_use]
    pub fn keys(&self, scope: &str) -> Vec<String> {
        let guard = self
            .scopes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(scope)
            .map_or_default(|s| s.entries.keys().cloned().collect())
    }

    /// Returns the current monotonic version of `scope` (`0` if untouched).
    #[must_use]
    pub fn version(&self, scope: &str) -> u64 {
        let guard = self
            .scopes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(scope).map_or(0, |s| s.version)
    }

    /// Returns a cloned snapshot `(version, entries)` of `scope`.
    #[must_use]
    pub fn snapshot(&self, scope: &str) -> (u64, BTreeMap<String, serde_json::Value>) {
        let guard = self
            .scopes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(scope)
            .map_or_default(|s| (s.version, s.entries.clone()))
    }
}
