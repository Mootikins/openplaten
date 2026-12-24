//! Hardened loopback Control API client matching `crates/cyd-hub/src/api.rs` and
//! `crates/cyd-hub/src/scene.rs` (`docs/ARCHITECTURE.md` §4.2 & §7.3).
//!
//! Security invariants:
//! - Only connects to strict loopback `http://127.0.0.1:<port>`, `http://localhost:<port>`,
//!   or `http://[::1]:<port>` URLs (rejecting non-loopback hosts, port 0, credentials,
//!   paths, queries, fragments, and non-HTTP schemes).
//! - HTTP redirects (`max_redirects(0)`) and environment proxies (`proxy(None)`) are
//!   explicitly disabled so a server or `HTTP_PROXY`/`ALL_PROXY` env var can never redirect or
//!   exfiltrate a Bearer-authenticated request off loopback.
//! - Bearer tokens are stored in [`Zeroizing<String>`] and redacted in `Debug` output.
//! - Every request sends `Authorization: Bearer <token>`; every `POST`/`PUT` mutation sends
//!   `Content-Type: application/json`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroizing;

/// Default Hub Control API loopback URL (`docs/ARCHITECTURE.md` §7.3).
pub const DEFAULT_HUB_URL: &str = "http://127.0.0.1:4170";

/// Default HTTP request timeout for loopback Hub Control API requests.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Default display width in pixels (`1024x600` primary panel).
pub const DEFAULT_SCREEN_W: u16 = 1024;

/// Default display height in pixels (`1024x600` primary panel).
pub const DEFAULT_SCREEN_H: u16 = 600;

/// Default long-press threshold in milliseconds.
pub const DEFAULT_LONG_PRESS_MS: u32 = 500;

/// Maximum 24-bit RGB value (`0x00RRGGBB`).
pub const MAX_RGB_COLOR: u32 = 0x00FF_FFFF;

/// Maximum API response body size read from loopback Hub (4 MiB).
const MAX_RESPONSE_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// Errors returned by [`HubClient`], URL validation, and token loading.
#[derive(Debug, Error)]
pub enum HubClientError {
    /// Supplied Hub URL is not a valid loopback `http://<loopback>:<port>` origin.
    #[error("invalid loopback hub URL: {0}")]
    InvalidHubUrl(&'static str),

    /// Missing or invalid bearer token.
    #[error("invalid bearer token: {0}")]
    InvalidToken(String),

    /// Failed reading a `--token-file` from disk.
    #[error("failed reading token file: {0}")]
    TokenFileIo(#[from] std::io::Error),

    /// Invalid device identifier path segment.
    #[error("invalid device id: {0}")]
    InvalidDeviceId(&'static str),

    /// Hub rejected the Bearer token (HTTP 401/403).
    #[error("authentication failed (HTTP {status}): {message}")]
    AuthError { status: u16, message: String },

    /// Hub returned a structured or unstructured non-2xx HTTP error.
    #[error("hub API error (HTTP {status} {code}): {message}")]
    ApiError {
        status: u16,
        code: String,
        message: String,
    },

    /// Transport/connection failure communicating with the Hub.
    #[error("hub transport error: {0}")]
    Transport(String),

    /// JSON serialization/deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl HubClientError {
    /// Returns `true` when the error indicates HTTP 401/403 authentication failure.
    #[must_use]
    pub const fn is_auth_error(&self) -> bool {
        matches!(self, Self::AuthError { .. })
    }
}

/// Validated strict loopback Hub base URL (`http://127.0.0.1:<port>`, `http://localhost:<port>`,
/// or `http://[::1]:<port>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackHubUrl {
    canonical: String,
    port: u16,
}

impl LoopbackHubUrl {
    /// Parse and strictly validate a loopback Hub URL.
    ///
    /// Rejects non-HTTP schemes, non-loopback hosts, missing or zero ports, embedded
    /// credentials (`user:pass@`), paths (`/`), query strings (`?`), fragments (`#`),
    /// backslashes, and control characters.
    pub fn parse(raw: &str) -> Result<Self, HubClientError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(HubClientError::InvalidHubUrl("URL cannot be empty"));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(HubClientError::InvalidHubUrl(
                "URL cannot contain control characters",
            ));
        }
        let Some(authority) = trimmed.strip_prefix("http://") else {
            return Err(HubClientError::InvalidHubUrl(
                "scheme must be lowercase http:// on loopback",
            ));
        };
        if authority.is_empty() {
            return Err(HubClientError::InvalidHubUrl("missing loopback authority"));
        }
        if authority.contains('@') {
            return Err(HubClientError::InvalidHubUrl(
                "credentials are not permitted in hub URL",
            ));
        }
        if authority.contains(['/', '?', '#', '\\', ' ', '\t']) {
            return Err(HubClientError::InvalidHubUrl(
                "paths, query strings, fragments, and whitespace are not permitted in hub URL",
            ));
        }

        let (canonical_host, port_str) = if let Some(rest) = authority.strip_prefix("[::1]") {
            let Some(port_part) = rest.strip_prefix(':') else {
                return Err(HubClientError::InvalidHubUrl(
                    "IPv6 loopback URL must specify an explicit non-zero port",
                ));
            };
            ("[::1]", port_part)
        } else {
            let Some((host, port_part)) = authority.split_once(':') else {
                return Err(HubClientError::InvalidHubUrl(
                    "loopback URL must specify an explicit non-zero port",
                ));
            };
            let canonical_host = if host == "127.0.0.1" {
                "127.0.0.1"
            } else if host.eq_ignore_ascii_case("localhost") {
                "localhost"
            } else {
                return Err(HubClientError::InvalidHubUrl(
                    "host must be strictly 127.0.0.1, localhost, or [::1]",
                ));
            };
            (canonical_host, port_part)
        };

        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HubClientError::InvalidHubUrl(
                "port must be an unsigned decimal integer",
            ));
        }
        let port = port_str
            .parse::<u16>()
            .map_err(|_| HubClientError::InvalidHubUrl("port out of 1..=65535 range"))?;
        if port == 0 {
            return Err(HubClientError::InvalidHubUrl("port 0 is not permitted"));
        }

        Ok(Self {
            canonical: format!("http://{canonical_host}:{port}"),
            port,
        })
    }

    /// Canonical normalized base URL (no trailing slash).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Validated non-zero TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Display for LoopbackHubUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

/// Zeroized Bearer token wrapper whose `Debug` output never reveals secret material.
#[derive(Clone)]
pub struct BearerToken {
    value: Zeroizing<String>,
}

impl BearerToken {
    /// Construct a validated [`BearerToken`] from a raw secret string, stripping any leading
    /// UTF-8 BOM (`\u{FEFF}`) and surrounding whitespace, and zeroizing the raw input buffer.
    pub fn from_raw(raw: String) -> Result<Self, HubClientError> {
        let raw = Zeroizing::new(raw);
        let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw.as_str()).trim();
        if stripped.is_empty() {
            return Err(HubClientError::InvalidToken(
                "bearer token cannot be empty".to_owned(),
            ));
        }
        if stripped
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(HubClientError::InvalidToken(
                "bearer token cannot contain internal whitespace or control characters".to_owned(),
            ));
        }
        Ok(Self {
            value: Zeroizing::new(stripped.to_owned()),
        })
    }

    /// Load a [`BearerToken`] from a UTF-8 file, stripping any UTF-8 BOM (`\u{FEFF}`) and
    /// trailing newlines, zeroizing intermediate buffers cleanly.
    pub fn from_file(path: &Path) -> Result<Self, HubClientError> {
        let contents = std::fs::read_to_string(path)?;
        Self::from_raw(contents)
    }

    /// Resolve a token from CLI arguments (`--token-file` takes precedence over `--token`/env if
    /// provided; any unused raw token string is immediately zeroized).
    pub fn resolve(
        token_arg: Option<String>,
        token_file: Option<&Path>,
    ) -> Result<Self, HubClientError> {
        let unused_or_active = token_arg.map(Zeroizing::new);
        if let Some(path) = token_file {
            drop(unused_or_active);
            return Self::from_file(path);
        }
        match unused_or_active {
            Some(raw) => Self::from_raw((*raw).clone()),
            None => Err(HubClientError::InvalidToken(
                "provide --token, CYD_HUB_API_TOKEN, or --token-file".to_owned(),
            )),
        }
    }

    fn authorization_header(&self) -> Zeroizing<String> {
        let mut header = Zeroizing::new(String::with_capacity(7 + self.value.len()));
        header.push_str("Bearer ");
        header.push_str(self.value.as_str());
        header
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken([REDACTED])")
    }
}

// --- Exact Hub API Wire Types (matching crates/cyd-hub/src/{api,session,router,scene}.rs) ---

/// Active transport reported in [`DeviceSnapshot`] and [`Telemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActiveTransport {
    None,
    Usb,
    Wifi,
}

impl ActiveTransport {
    /// Concise display label for UI badges.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Usb => "USB",
            Self::Wifi => "WI-FI",
        }
    }
}

/// Battery measurement source reported in [`PowerTelemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MeasurementSource {
    None,
    AdcDivider,
    FuelGaugeI2c,
}

/// Display power state reported in [`Telemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DisplayState {
    On,
    DimCue,
    Blanked,
    PanelStopped,
}

/// Honest, capability-driven power telemetry matching `cyd_protocol::PowerTelemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerTelemetry {
    pub battery_present: Option<bool>,
    pub external_power: Option<bool>,
    pub charging: Option<bool>,
    pub usb_bus_active: bool,
    pub voltage_mv: Option<u16>,
    pub current_ma: Option<i32>,
    pub state_of_charge: Option<u8>,
    pub measurement_source: MeasurementSource,
    pub sample_age_ms: u32,
}

/// Device health and memory telemetry matching `cyd_protocol::Telemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Telemetry {
    pub power: PowerTelemetry,
    pub wifi_rssi_dbm: Option<i32>,
    pub free_internal_sram_bytes: u32,
    pub largest_dma_block_bytes: u32,
    pub free_psram_bytes: u32,
    pub active_transport: ActiveTransport,
    pub display_state: DisplayState,
    pub rgb_underrun_count: u32,
    pub uptime_ms: u64,
}

/// Rolling touch->Agent execution latency percentiles in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub sample_count: usize,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

/// Device status view exposed by `GET /api/v1/devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub device_id: String,
    pub name: String,
    pub connected: bool,
    pub session_id: Option<u64>,
    pub transport: Option<ActiveTransport>,
    pub port_name: Option<String>,
    pub fw_version: Option<String>,
    pub screen_w: Option<u16>,
    pub screen_h: Option<u16>,
    pub applied_scene_rev: Option<u64>,
    pub serial_released: bool,
    pub latest_telemetry: Option<Telemetry>,
    pub latency: LatencyStats,
    pub framing_errors: u64,
    pub protocol_errors: u64,
    pub events_processed: u64,
    pub events_deduplicated: u64,
}

/// Response from `GET /api/v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub hub_id: String,
    pub active_devices: usize,
    pub target_count: usize,
    pub active_target: Option<String>,
    pub scene_revision: u64,
}

/// Response from `GET /api/v1/devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicesResponse {
    pub devices: Vec<DeviceSnapshot>,
}

/// Summary of a registered target OS agent exposed by `GET /api/v1/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    pub target_id: String,
    pub online: bool,
    pub active: bool,
    pub target_session: u64,
    #[serde(default)]
    pub capabilities: BTreeMap<String, String>,
}

/// Response from `GET /api/v1/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetsResponse {
    pub active_target: Option<String>,
    pub targets: Vec<TargetInfo>,
}

#[derive(Debug, Serialize)]
struct SetActiveTargetRequest<'a> {
    target_id: &'a str,
}

/// Response from `POST /api/v1/targets/active`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetActiveTargetResponse {
    pub active_target: String,
}

/// Visual widget kind matching `crates/cyd-hub/src/scene.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetKind {
    Button,
    Slider,
    Gauge,
    Clock,
    MediaCard,
}

impl WidgetKind {
    /// Human-readable label for inspector display.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Button => "Button",
            Self::Slider => "Slider",
            Self::Gauge => "Gauge",
            Self::Clock => "Clock",
            Self::MediaCard => "Media Card",
        }
    }
}

/// Scope of a scene tab (`global` or `target_bound`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabScope {
    Global,
    TargetBound,
}

impl TabScope {
    /// Short badge text for tab pills.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::TargetBound => "Target",
        }
    }
}

/// Declarative widget definition stored in [`SceneDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetDef {
    pub id: String,
    pub kind: WidgetKind,
    pub label: String,
    #[serde(default)]
    pub sublabel: Option<String>,
    pub row: u8,
    pub col: u8,
    pub row_span: u8,
    pub col_span: u8,
    #[serde(default)]
    pub bg_rgb: Option<u32>,
    #[serde(default)]
    pub fg_rgb: Option<u32>,
    #[serde(default)]
    pub min_value: Option<i32>,
    #[serde(default)]
    pub max_value: Option<i32>,
    #[serde(default)]
    pub value: Option<i32>,
    #[serde(default)]
    pub long_press_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_hash16: Option<String>,
}

/// Declarative grid tab within a [`SceneDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabDef {
    pub id: String,
    pub title: String,
    pub scope: TabScope,
    pub cols: u8,
    pub rows: u8,
    pub widgets: Vec<WidgetDef>,
}

const fn default_screen_w() -> u16 {
    DEFAULT_SCREEN_W
}

const fn default_screen_h() -> u16 {
    DEFAULT_SCREEN_H
}

const fn default_long_press_ms() -> u32 {
    DEFAULT_LONG_PRESS_MS
}

/// Complete declarative scene document plus lossless Hub-side action bindings.
///
/// Retaining `actions` as [`serde_json::Value`] guarantees 100% lossless round-tripping
/// on `PUT /api/v1/scene` even as new `ButtonAction` or `AgentCommand` variants are added
/// on the Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneDocument {
    #[serde(default)]
    pub revision: u64,
    pub name: String,
    #[serde(default = "default_screen_w")]
    pub screen_w: u16,
    #[serde(default = "default_screen_h")]
    pub screen_h: u16,
    #[serde(default = "default_long_press_ms")]
    pub long_press_ms: u32,
    pub active_tab: String,
    pub tabs: Vec<TabDef>,
    #[serde(default)]
    pub actions: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct ToastRequest<'a> {
    message: &'a str,
    duration_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<&'a str>,
}

/// Response from `POST /api/v1/toast`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToastResponse {
    pub sent: bool,
    pub delivered_devices: usize,
}

/// Response from `POST /api/v1/devices/{id}/scene/resync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneResyncResponse {
    pub device_id: String,
    pub scene_revision: u64,
    pub queued: bool,
}

#[derive(Debug, Serialize)]
struct ReleaseSerialRequest {
    ttl_secs: u64,
}

/// Response from `POST /api/v1/devices/{id}/release-serial`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSerialResponse {
    pub device_id: String,
    pub released: bool,
    pub ttl_secs: u64,
    pub closed_sessions: usize,
    pub all_handles_closed: bool,
}

/// Response from `POST /api/v1/devices/{id}/reclaim-serial`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimSerialResponse {
    pub device_id: String,
    pub reclaimed: bool,
    pub had_lease: bool,
}

/// Public TLS pinning metadata exposed by `GET /api/v1/hub/pairing`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPairingInfo {
    pub wss_port: Option<u16>,
    pub cert_sha256_hex: Option<String>,
    pub cert_pem: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    error: String,
    message: String,
}

/// Produce a concise, human-readable summary of a Hub-side `ButtonAction` JSON value
/// for display in the Widget Inspector.
#[must_use]
pub fn summarize_action(action: Option<&serde_json::Value>) -> String {
    let Some(val) = action else {
        return "Unbound (display only)".to_owned();
    };
    let Some(obj) = val.as_object() else {
        return "Custom action".to_owned();
    };
    let kind = obj
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");

    match kind {
        "agent" => summarize_agent_action(obj),
        "hold_key" => {
            let keys = obj
                .get("keys")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            format!("Hold Key ({keys} key(s))")
        }
        "volume_slider" => {
            let target = summarize_volume_target(obj.get("target"));
            format!("Volume Slider ({target})")
        }
        "switch_target" => {
            let target = obj
                .get("target_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            format!("Switch Target -> {target}")
        }
        "cycle_target" => "Cycle Active Target".to_owned(),
        "switch_tab" => {
            let tab = obj
                .get("tab_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            format!("Switch Tab -> {tab}")
        }
        other => format!("Action: {other}"),
    }
}

fn summarize_agent_action(obj: &serde_json::Map<String, serde_json::Value>) -> String {
    let cmd_type = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("command");
    let data = obj.get("data");

    match cmd_type {
        "media" => {
            let cmd = data.and_then(serde_json::Value::as_str).unwrap_or("media");
            format!("Agent Media: {cmd}")
        }
        "named_hotkey" => {
            let id = data
                .and_then(|d| d.get("id"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            format!("Named Hotkey: {id}")
        }
        "volume_step" => {
            let delta = data
                .and_then(|d| d.get("delta"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let target = summarize_volume_target(data.and_then(|d| d.get("target")));
            format!("Volume Step {delta:+} ({target})")
        }
        "volume_set" => {
            let level = data
                .and_then(|d| d.get("level_0_to_1000"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let target = summarize_volume_target(data.and_then(|d| d.get("target")));
            format!("Volume Set {level} ({target})")
        }
        "launch_app" => {
            let app = data
                .and_then(|d| d.get("id_or_name"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            format!("Launch App: {app}")
        }
        "get_stats" => "Query Host Stats".to_owned(),
        "release_all" => "Release All Held Keys".to_owned(),
        "get_now_playing" => "Query Now Playing".to_owned(),
        "get_master_volume" => "Query Master Volume".to_owned(),
        "get_idle_ms" => "Query Idle Time".to_owned(),
        "get_foreground_app" => "Query Foreground App".to_owned(),
        "run_shell" => "Run Shell Command".to_owned(),
        "run_process" => "Run Process".to_owned(),
        "hotkey" => "Arbitrary Hotkey".to_owned(),
        "type_text" => "Type Text".to_owned(),
        other => format!("Agent: {other}"),
    }
}

fn summarize_volume_target(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Object(map)) => map
            .get("app")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| "custom".to_owned(), |app| format!("app:{app}")),
        _ => "master".to_owned(),
    }
}

/// Validated device ID path segment check preventing path traversal or malformed URIs.
fn validate_device_id(device_id: &str) -> Result<&str, HubClientError> {
    if device_id.is_empty() {
        return Err(HubClientError::InvalidDeviceId("device_id cannot be empty"));
    }
    if device_id == "." || device_id == ".." {
        return Err(HubClientError::InvalidDeviceId(
            "device_id cannot be a relative path segment",
        ));
    }
    if device_id
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%' | ' '))
    {
        return Err(HubClientError::InvalidDeviceId(
            "device_id contains disallowed URI characters",
        ));
    }
    Ok(device_id)
}

/// Hardened synchronous loopback HTTP client for `cyd-hub`'s Control API.
///
/// Designed to be cloned cheaply (`ureq::Agent` uses an internal `Arc` connection pool) and
/// invoked exclusively on background executor threads so GPUI UI rendering never blocks.
#[derive(Clone)]
pub struct HubClient {
    base_url: LoopbackHubUrl,
    token: BearerToken,
    agent: ureq::Agent,
}

impl fmt::Debug for HubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubClient")
            .field("base_url", &self.base_url)
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

impl HubClient {
    /// Construct a new hardened loopback [`HubClient`].
    #[must_use]
    pub fn new(base_url: LoopbackHubUrl, token: BearerToken) -> Self {
        Self::with_timeout(base_url, token, DEFAULT_REQUEST_TIMEOUT)
    }

    /// Construct a new hardened loopback [`HubClient`] with a custom per-request timeout.
    #[must_use]
    pub fn with_timeout(base_url: LoopbackHubUrl, token: BearerToken, timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .build();
        Self {
            base_url,
            token,
            agent: config.into(),
        }
    }

    /// Validated loopback base URL.
    #[must_use]
    pub const fn base_url(&self) -> &LoopbackHubUrl {
        &self.base_url
    }

    /// `GET /api/v1/health`
    pub fn health(&self) -> Result<HealthResponse, HubClientError> {
        self.get_json("/api/v1/health")
    }

    /// `GET /api/v1/devices`
    pub fn devices(&self) -> Result<DevicesResponse, HubClientError> {
        self.get_json("/api/v1/devices")
    }

    /// `GET /api/v1/targets`
    pub fn targets(&self) -> Result<TargetsResponse, HubClientError> {
        self.get_json("/api/v1/targets")
    }

    /// `POST /api/v1/targets/active`
    pub fn set_active_target(
        &self,
        target_id: &str,
    ) -> Result<SetActiveTargetResponse, HubClientError> {
        self.post_json(
            "/api/v1/targets/active",
            &SetActiveTargetRequest { target_id },
        )
    }

    /// `GET /api/v1/scene`
    pub fn get_scene(&self) -> Result<SceneDocument, HubClientError> {
        self.get_json("/api/v1/scene")
    }

    /// `PUT /api/v1/scene`
    pub fn put_scene(&self, scene: &SceneDocument) -> Result<SceneDocument, HubClientError> {
        self.put_json("/api/v1/scene", scene)
    }

    /// `POST /api/v1/toast`
    pub fn send_toast(
        &self,
        message: &str,
        duration_ms: u32,
        device_id: Option<&str>,
    ) -> Result<ToastResponse, HubClientError> {
        self.post_json(
            "/api/v1/toast",
            &ToastRequest {
                message,
                duration_ms,
                device_id,
            },
        )
    }

    /// `POST /api/v1/devices/{id}/scene/resync`
    pub fn resync_scene(&self, device_id: &str) -> Result<SceneResyncResponse, HubClientError> {
        let id = validate_device_id(device_id)?;
        let path = format!("/api/v1/devices/{id}/scene/resync");
        self.post_json(&path, &serde_json::json!({}))
    }

    /// `POST /api/v1/devices/{id}/release-serial`
    pub fn release_serial(
        &self,
        device_id: &str,
        ttl_secs: u64,
    ) -> Result<ReleaseSerialResponse, HubClientError> {
        let id = validate_device_id(device_id)?;
        let path = format!("/api/v1/devices/{id}/release-serial");
        self.post_json(&path, &ReleaseSerialRequest { ttl_secs })
    }

    /// `POST /api/v1/devices/{id}/reclaim-serial`
    pub fn reclaim_serial(&self, device_id: &str) -> Result<ReclaimSerialResponse, HubClientError> {
        let id = validate_device_id(device_id)?;
        let path = format!("/api/v1/devices/{id}/reclaim-serial");
        self.post_json(&path, &serde_json::json!({}))
    }

    /// `GET /api/v1/hub/pairing`
    pub fn hub_pairing(&self) -> Result<HubPairingInfo, HubClientError> {
        self.get_json("/api/v1/hub/pairing")
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url.as_str(), path)
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, HubClientError> {
        let auth = self.token.authorization_header();
        let response = self
            .agent
            .get(&self.endpoint(path))
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .call()
            .map_err(|err| HubClientError::Transport(err.to_string()))?;
        parse_json_response(response)
    }

    fn post_json<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, HubClientError> {
        let auth = self.token.authorization_header();
        let payload = serde_json::to_vec(body)?;
        let response = self
            .agent
            .post(&self.endpoint(path))
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .send(payload.as_slice())
            .map_err(|err| HubClientError::Transport(err.to_string()))?;
        parse_json_response(response)
    }

    fn put_json<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, HubClientError> {
        let auth = self.token.authorization_header();
        let payload = serde_json::to_vec(body)?;
        let response = self
            .agent
            .put(&self.endpoint(path))
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .send(payload.as_slice())
            .map_err(|err| HubClientError::Transport(err.to_string()))?;
        parse_json_response(response)
    }
}

fn parse_json_response<T: for<'de> Deserialize<'de>>(
    mut response: ureq::http::Response<ureq::Body>,
) -> Result<T, HubClientError> {
    let status = response.status().as_u16();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BODY_BYTES)
        .read_to_vec()
        .map_err(|err| HubClientError::Transport(err.to_string()))?;

    if (200..300).contains(&status) {
        return Ok(serde_json::from_slice(&bytes)?);
    }

    let (code, message) = if let Ok(api_err) = serde_json::from_slice::<ApiErrorBody>(&bytes) {
        (api_err.error, api_err.message)
    } else {
        (
            "http_error".to_owned(),
            sanitize_fallback_error_body(&bytes, status),
        )
    };

    if status == 401 || status == 403 {
        return Err(HubClientError::AuthError { status, message });
    }

    Err(HubClientError::ApiError {
        status,
        code,
        message,
    })
}

/// Sanitize an unstructured non-JSON HTTP error body by stripping control characters and
/// bounding it to at most 256 Unicode scalar values.
fn sanitize_fallback_error_body(bytes: &[u8], status: u16) -> String {
    const MAX_FALLBACK_CHARS: usize = 256;
    let raw = String::from_utf8_lossy(bytes);
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_FALLBACK_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn loopback_url_accepts_strict_loopback_origins() {
        let ip4 = LoopbackHubUrl::parse("http://127.0.0.1:4170").expect("valid ipv4 loopback");
        assert_eq!(ip4.as_str(), "http://127.0.0.1:4170");
        assert_eq!(ip4.port(), 4170);

        let local = LoopbackHubUrl::parse("http://LOCALHOST:4170").expect("valid localhost");
        assert_eq!(local.as_str(), "http://localhost:4170");
        assert_eq!(local.port(), 4170);

        let ip6 = LoopbackHubUrl::parse("http://[::1]:4170").expect("valid ipv6 loopback");
        assert_eq!(ip6.as_str(), "http://[::1]:4170");
        assert_eq!(ip6.port(), 4170);
    }

    #[test]
    fn loopback_url_rejects_non_loopback_port_zero_creds_and_paths() {
        let invalid = [
            "",
            "127.0.0.1:4170",
            "https://127.0.0.1:4170",
            "http://127.0.0.1",
            "http://localhost",
            "http://[::1]",
            "http://127.0.0.1:0",
            "http://localhost:0",
            "http://[::1]:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:4170/",
            "http://127.0.0.1:4170/api/v1/health",
            "http://127.0.0.1:4170?foo=bar",
            "http://127.0.0.1:4170#frag",
            "http://user:pass@127.0.0.1:4170",
            "http://0.0.0.0:4170",
            "http://192.168.1.10:4170",
            "http://example.com:4170",
            "http://127.0.0.1.evil.com:4170",
            "http://localhost.evil.com:4170",
            "http://[::ffff:127.0.0.1]:4170",
            "http://127.0.0.1:4170\r\nX-Injected: 1",
        ];

        for candidate in invalid {
            assert!(
                LoopbackHubUrl::parse(candidate).is_err(),
                "expected `{candidate}` to be rejected"
            );
        }
    }

    #[test]
    fn token_file_strips_utf8_bom_and_whitespace_and_redacts_debug() {
        let tmp = std::env::temp_dir().join(format!(
            "cyd_gpui_token_bom_test_{}.txt",
            std::process::id()
        ));
        std::fs::write(&tmp, "\u{FEFF}  secret-token-xyz-123  \r\n").expect("write temp token");

        let token = BearerToken::from_file(&tmp).expect("load token from file");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(token.value.as_str(), "secret-token-xyz-123");
        let debug = format!("{token:?}");
        assert!(!debug.contains("secret-token-xyz-123"));
        assert!(debug.contains("REDACTED"));
    }

    #[test]
    fn token_rejects_empty_and_embedded_whitespace_or_control_chars() {
        assert!(BearerToken::from_raw(String::new()).is_err());
        assert!(BearerToken::from_raw("\u{FEFF}   \r\n".to_owned()).is_err());
        assert!(BearerToken::from_raw("tok en".to_owned()).is_err());
        assert!(BearerToken::from_raw("tok\r\nX-Evil: 1".to_owned()).is_err());
    }

    #[test]
    fn deserializes_devices_and_targets_payloads_verbatim() {
        let devices_json = r#"{
            "devices": [{
                "device_id": "desk-lcd5b",
                "name": "Desk Deck",
                "connected": true,
                "session_id": 7,
                "transport": "Usb",
                "port_name": "COM9",
                "fw_version": "0.1.0-phase3",
                "screen_w": 1024,
                "screen_h": 600,
                "applied_scene_rev": 3,
                "serial_released": false,
                "latest_telemetry": {
                    "power": {
                        "battery_present": null,
                        "external_power": true,
                        "charging": null,
                        "usb_bus_active": true,
                        "voltage_mv": null,
                        "current_ma": null,
                        "state_of_charge": null,
                        "measurement_source": "None",
                        "sample_age_ms": 250
                    },
                    "wifi_rssi_dbm": -54,
                    "free_internal_sram_bytes": 196608,
                    "largest_dma_block_bytes": 65536,
                    "free_psram_bytes": 3145728,
                    "active_transport": "Usb",
                    "display_state": "On",
                    "rgb_underrun_count": 0,
                    "uptime_ms": 42000
                },
                "latency": {
                    "sample_count": 12,
                    "p50_us": 1800,
                    "p95_us": 4200,
                    "p99_us": 6100,
                    "max_us": 6500
                },
                "framing_errors": 0,
                "protocol_errors": 1,
                "events_processed": 44,
                "events_deduplicated": 2
            }]
        }"#;
        let devices: DevicesResponse =
            serde_json::from_str(devices_json).expect("deserialize devices");
        assert_eq!(devices.devices.len(), 1);
        let dev = &devices.devices[0];
        assert_eq!(dev.device_id, "desk-lcd5b");
        assert_eq!(dev.transport, Some(ActiveTransport::Usb));
        assert_eq!(dev.port_name.as_deref(), Some("COM9"));
        assert_eq!(
            dev.latest_telemetry
                .as_ref()
                .expect("telemetry present")
                .wifi_rssi_dbm,
            Some(-54)
        );
        assert_eq!(dev.latency.p95_us, 4200);

        let targets_json = r#"{
            "active_target": "local",
            "targets": [{
                "target_id": "local",
                "online": true,
                "active": true,
                "target_session": 1,
                "capabilities": {
                    "media_control": "available",
                    "volume_control": "available",
                    "shell_execution": "permission_denied"
                }
            }]
        }"#;
        let targets: TargetsResponse =
            serde_json::from_str(targets_json).expect("deserialize targets");
        assert_eq!(targets.active_target.as_deref(), Some("local"));
        assert_eq!(targets.targets.len(), 1);
        assert_eq!(
            targets.targets[0]
                .capabilities
                .get("media_control")
                .map(String::as_str),
            Some("available")
        );
    }

    #[test]
    fn deserializes_scene_and_pairing_payloads_verbatim() {
        let scene_json = r#"{
            "revision": 4,
            "name": "Phase 1B Standalone",
            "screen_w": 1024,
            "screen_h": 600,
            "long_press_ms": 500,
            "active_tab": "main",
            "tabs": [{
                "id": "main",
                "title": "Main",
                "scope": "global",
                "cols": 5,
                "rows": 4,
                "widgets": [{
                    "id": "btn_play",
                    "kind": "button",
                    "label": "Play/Pause",
                    "sublabel": null,
                    "row": 0,
                    "col": 0,
                    "row_span": 1,
                    "col_span": 1,
                    "bg_rgb": 2450411,
                    "fg_rgb": 16317180,
                    "min_value": null,
                    "max_value": null,
                    "value": null,
                    "long_press_ms": 500
                }, {
                    "id": "slider_master",
                    "kind": "slider",
                    "label": "Master",
                    "sublabel": "50%",
                    "row": 0,
                    "col": 4,
                    "row_span": 3,
                    "col_span": 1,
                    "bg_rgb": 988970,
                    "fg_rgb": 3718648,
                    "min_value": 0,
                    "max_value": 1000,
                    "value": 500,
                    "long_press_ms": null
                }]
            }],
            "actions": {
                "btn_play": { "action": "agent", "type": "media", "data": "play_pause" },
                "slider_master": { "action": "volume_slider", "target": "master" }
            }
        }"#;
        let scene: SceneDocument = serde_json::from_str(scene_json).expect("deserialize scene");
        assert_eq!(scene.revision, 4);
        assert_eq!(scene.tabs[0].widgets.len(), 2);
        assert_eq!(
            summarize_action(scene.actions.get("btn_play")),
            "Agent Media: play_pause"
        );
        assert_eq!(
            summarize_action(scene.actions.get("slider_master")),
            "Volume Slider (master)"
        );

        let pairing_json = r#"{
            "wss_port": 4171,
            "cert_sha256_hex": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "cert_pem": "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n"
        }"#;
        let pairing: HubPairingInfo =
            serde_json::from_str(pairing_json).expect("deserialize pairing");
        assert_eq!(pairing.wss_port, Some(4171));
        assert_eq!(pairing.cert_sha256_hex.as_deref().map(str::len), Some(64));
    }

    fn read_full_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        let mut content_len = 0usize;

        loop {
            let n = stream.read(&mut chunk).expect("read request chunk");
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if header_end.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && raw.len() >= end + content_len
            {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn client_sends_bearer_auth_and_json_content_type_on_mutations() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let req = read_full_http_request(&mut stream);

            let lower = req.to_ascii_lowercase();
            assert!(
                req.starts_with("POST /api/v1/toast HTTP/1.1"),
                "unexpected request line: {req}"
            );
            assert!(
                req.contains("Authorization: Bearer test-token-99")
                    || lower.contains("authorization: bearer test-token-99"),
                "missing bearer auth header: {req}"
            );
            assert!(
                lower.contains("content-type: application/json"),
                "missing JSON content-type header: {req}"
            );

            let body = r#"{"sent":true,"delivered_devices":1}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).expect("write response");
            let _ = stream.flush();
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("test-token-99".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let result = client
            .send_toast("Ping from GPUI", 2000, None)
            .expect("send toast");
        assert!(result.sent);
        assert_eq!(result.delivered_devices, 1);

        server.join().expect("server thread");
    }

    #[test]
    fn device_id_validation_blocks_path_traversal() {
        assert!(validate_device_id("deck-1").is_ok());
        assert!(validate_device_id("").is_err());
        assert!(validate_device_id("..").is_err());
        assert!(validate_device_id("a/b").is_err());
        assert!(validate_device_id("deck?x=1").is_err());
        assert!(validate_device_id("deck#frag").is_err());
    }

    #[test]
    fn client_maps_401_to_auth_error_and_handles_serial_and_target_endpoints() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            let responses = [
                (
                    "GET /api/v1/health ",
                    "401 Unauthorized",
                    r#"{"error":"unauthorized","message":"missing or invalid bearer token"}"#,
                ),
                (
                    "POST /api/v1/targets/active ",
                    "200 OK",
                    r#"{"active_target":"workstation"}"#,
                ),
                (
                    "POST /api/v1/devices/desk-1/scene/resync ",
                    "200 OK",
                    r#"{"device_id":"desk-1","scene_revision":5,"queued":true}"#,
                ),
                (
                    "POST /api/v1/devices/desk-1/release-serial ",
                    "200 OK",
                    r#"{"device_id":"desk-1","released":true,"ttl_secs":300,"closed_sessions":1,"all_handles_closed":true}"#,
                ),
                (
                    "POST /api/v1/devices/desk-1/reclaim-serial ",
                    "200 OK",
                    r#"{"device_id":"desk-1","reclaimed":true,"had_lease":true}"#,
                ),
            ];

            for (expected_prefix, status, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept request");
                let req = read_full_http_request(&mut stream);
                assert!(
                    req.starts_with(expected_prefix),
                    "expected `{expected_prefix}`, got `{req}`"
                );
                if expected_prefix.starts_with("POST ") {
                    assert!(
                        req.to_ascii_lowercase()
                            .contains("content-type: application/json"),
                        "missing JSON Content-Type on POST: {req}"
                    );
                }
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).expect("write response");
                let _ = stream.flush();
            }
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("tok-123".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let err = client.health().expect_err("expected 401 auth error");
        assert!(err.is_auth_error());

        let target = client
            .set_active_target("workstation")
            .expect("set active target");
        assert_eq!(target.active_target, "workstation");

        let resync = client.resync_scene("desk-1").expect("resync scene");
        assert!(resync.queued);
        assert_eq!(resync.scene_revision, 5);

        let released = client
            .release_serial("desk-1", 300)
            .expect("release serial");
        assert!(released.released);
        assert_eq!(released.ttl_secs, 300);

        let reclaimed = client.reclaim_serial("desk-1").expect("reclaim serial");
        assert!(reclaimed.reclaimed);
        assert!(reclaimed.had_lease);

        server.join().expect("server thread");
    }

    #[test]
    fn summarize_action_formats_all_known_hub_action_kinds() {
        assert_eq!(summarize_action(None), "Unbound (display only)");
        assert_eq!(
            summarize_action(Some(&serde_json::json!({ "action": "cycle_target" }))),
            "Cycle Active Target"
        );
        assert_eq!(
            summarize_action(Some(
                &serde_json::json!({ "action": "switch_target", "target_id": "macbook" })
            )),
            "Switch Target -> macbook"
        );
        assert_eq!(
            summarize_action(Some(
                &serde_json::json!({ "action": "switch_tab", "tab_id": "obs" })
            )),
            "Switch Tab -> obs"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "agent",
                "type": "named_hotkey",
                "data": { "id": "edit.copy", "press_or_tap": "tap" }
            }))),
            "Named Hotkey: edit.copy"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "hold_key",
                "keys": [{ "physical": "f13" }]
            }))),
            "Hold Key (1 key(s))"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "agent",
                "type": "volume_set",
                "data": { "target": "master", "level_0_to_1000": 650 }
            }))),
            "Volume Set 650 (master)"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "agent",
                "type": "volume_set",
                "data": { "target": { "app": "spotify" }, "level_0_to_1000": 800 }
            }))),
            "Volume Set 800 (app:spotify)"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "agent",
                "type": "get_stats"
            }))),
            "Query Host Stats"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "agent",
                "type": "release_all"
            }))),
            "Release All Held Keys"
        );
        assert_eq!(
            summarize_action(Some(&serde_json::json!({
                "action": "agent",
                "type": "get_now_playing"
            }))),
            "Query Now Playing"
        );
    }

    #[test]
    fn put_scene_sends_json_body_and_round_trips_updated_revision() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept put_scene");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("PUT /api/v1/scene HTTP/1.1"),
                "unexpected request line: {req}"
            );
            let lower = req.to_ascii_lowercase();
            assert!(
                lower.contains("authorization: bearer scene-tok"),
                "missing auth header: {req}"
            );
            assert!(
                lower.contains("content-type: application/json"),
                "missing JSON content-type: {req}"
            );

            let (_, body_raw) = req.split_once("\r\n\r\n").expect("split headers/body");
            let mut incoming: SceneDocument =
                serde_json::from_str(body_raw).expect("parse incoming scene");
            incoming.revision += 1;
            let resp_body = serde_json::to_string(&incoming).expect("serialize scene");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).expect("write response");
            let _ = stream.flush();
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("scene-tok".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let scene = SceneDocument {
            revision: 7,
            name: "Studio".to_owned(),
            screen_w: 1024,
            screen_h: 600,
            long_press_ms: 500,
            active_tab: "main".to_owned(),
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                cols: 5,
                rows: 4,
                widgets: Vec::new(),
            }],
            actions: BTreeMap::new(),
        };

        let updated = client.put_scene(&scene).expect("put_scene succeeds");
        assert_eq!(updated.revision, 8);
        assert_eq!(updated.name, "Studio");

        server.join().expect("server thread");
    }

    #[test]
    fn client_rejects_302_redirect_without_following() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let _req = read_full_http_request(&mut stream);
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://evil.example/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).expect("write redirect");
            let _ = stream.flush();
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("secret-tok".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let err = client.health().expect_err("302 must not be followed");
        assert!(
            matches!(err, HubClientError::ApiError { status: 302, .. }),
            "expected ApiError(302), got {err:?}"
        );

        server.join().expect("server thread");
    }

    #[test]
    fn fallback_error_body_strips_control_chars_and_caps_to_256_chars() {
        let noisy = format!("\u{001b}[31mError:\r\n\t{}\x07", "x".repeat(400));
        let sanitized = sanitize_fallback_error_body(noisy.as_bytes(), 502);
        assert!(sanitized.chars().count() <= 256);
        assert!(!sanitized.chars().any(char::is_control));
        assert!(sanitized.starts_with("[31mError:"));

        assert_eq!(sanitize_fallback_error_body(b"\r\n\t\x00", 500), "HTTP 500");
    }
}
