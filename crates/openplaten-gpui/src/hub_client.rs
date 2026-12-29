//! Hardened loopback Control API client matching `crates/openplaten-hub/src/api.rs` and
//! `crates/openplaten-hub/src/scene.rs` (`docs/ARCHITECTURE.md` §4.2 & §7.3).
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
use std::fmt::{self, Write as _};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Default Hub Control API loopback URL (`docs/ARCHITECTURE.md` §7.3).
pub const DEFAULT_HUB_URL: &str = "http://127.0.0.1:4170";

/// Default HTTP request timeout for loopback Hub Control API requests.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Extended HTTP request timeout for `POST /api/v1/devices/{id}/provision-net` so the client
/// waits cleanly past the Hub's 5-second firmware `ProvisionNetAck` deadline.
const PROVISION_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

/// Maximum UTF-8 byte length for a Wi-Fi SSID (`openplaten_protocol::MAX_WIFI_SSID_LEN`).
pub const MAX_WIFI_SSID_LEN: usize = 32;

/// Maximum UTF-8 byte length for a Wi-Fi passphrase (`openplaten_protocol::MAX_WIFI_PASS_LEN`).
pub const MAX_WIFI_PASS_LEN: usize = 64;

/// Maximum UTF-8 byte length for a Hub `wss://` URL (`openplaten_protocol::MAX_HUB_WSS_URL_LEN`).
pub const MAX_HUB_WSS_URL_LEN: usize = 192;

/// Default display width in pixels (`1024x600` primary panel).
pub const DEFAULT_SCREEN_W: u16 = 1024;

/// Default display height in pixels (`1024x600` primary panel).
pub const DEFAULT_SCREEN_H: u16 = 600;

/// Built-in default scene profile identifier persisted at `<data_dir>/scene.json`.
pub const DEFAULT_PROFILE_ID: &str = "default";

/// Maximum byte length of a named scene profile slug (`[a-z0-9][a-z0-9_-]{0,47}`).
pub const MAX_PROFILE_ID_LEN: usize = 48;

/// Maximum byte length of a display name for a scene profile.
pub const MAX_PROFILE_NAME_LEN: usize = 64;

/// Minimum/maximum active display brightness percentage (`10..=100`).
pub const MIN_BRIGHTNESS_PCT: u8 = 10;
pub const MAX_BRIGHTNESS_PCT: u8 = 100;

/// Minimum/maximum idle dim brightness percentage accepted by the Hub (`1..=100`).
pub const MIN_IDLE_DIM_PCT: u8 = 1;
pub const MAX_IDLE_DIM_PCT: u8 = 100;

/// Minimum/maximum dim inactivity timeout in seconds (`5..=3600`).
pub const MIN_DIM_TIMEOUT_S: u32 = 5;
pub const MAX_DIM_TIMEOUT_S: u32 = 3600;

/// Minimum/maximum blank/sleep inactivity timeout in seconds (`10..=7200`).
pub const MIN_BLANK_TIMEOUT_S: u32 = 10;
pub const MAX_BLANK_TIMEOUT_S: u32 = 7200;

/// Default long-press threshold in milliseconds.
pub const DEFAULT_LONG_PRESS_MS: u32 = 500;

/// Maximum 24-bit RGB value (`0x00RRGGBB`).
pub const MAX_RGB_COLOR: u32 = 0x00FF_FFFF;

/// Maximum child nodes inside a single `WidgetKind::Composite` widget (`protocol/schema.cddl`).
pub const MAX_NODES_PER_COMPOSITE: usize = 24;

/// Maximum cumulative composite child nodes across all composite widgets on a single tab.
pub const MAX_COMPOSITE_NODES_PER_TAB: usize = 96;

/// Maximum nesting depth permitted in a composite node tree (root = depth 0; max = 6).
pub const MAX_COMPOSITE_DEPTH: usize = 6;

/// Maximum widget / template identifier byte length (`openplaten_protocol::MAX_WIDGET_ID_LEN`).
pub const MAX_WIDGET_ID_LEN: usize = 64;

/// Maximum flex-grow weight (`wire_node` key 6).
pub const MAX_NODE_GROW: u8 = 16;

/// Maximum explicit node width in pixels (`wire_node` key 7).
pub const MAX_NODE_W_PX: u16 = 1024;

/// Maximum explicit node height in pixels (`wire_node` key 8).
pub const MAX_NODE_H_PX: u16 = 600;

/// Maximum flex gap in pixels (`wire_node` key 9).
pub const MAX_NODE_GAP_PX: u16 = 64;

/// Maximum container padding in pixels (`wire_node` key 10).
pub const MAX_NODE_PAD_PX: u16 = 64;

/// Maximum SVG payload size accepted from `GET /api/v1/icons/{name}.svg` (128 KiB).
const MAX_ICON_SVG_BYTES: u64 = 128 * 1024;

/// Maximum Lucide icon identifier length in ASCII bytes.
pub const MAX_ICON_NAME_LEN: usize = 64;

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

    /// Invalid meta-widget template identifier path segment.
    #[error("invalid meta-widget template id: {0}")]
    InvalidTemplateId(&'static str),

    /// Invalid Lucide icon name path segment.
    #[error("invalid icon name: {0}")]
    InvalidIconName(&'static str),

    /// Invalid relative Lua script path segment.
    #[error("invalid script path: {0}")]
    InvalidScriptPath(&'static str),

    /// Invalid scene profile identifier.
    #[error("invalid profile id: {0}")]
    InvalidProfileId(String),

    /// Invalid per-device display power configuration.
    #[error("invalid display power configuration: {0}")]
    InvalidDisplayPower(String),

    /// Invalid Wi-Fi & WSS provisioning request payload.
    #[error("invalid provision request: {0}")]
    InvalidProvisionRequest(String),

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
                "provide --token, PLATEN_HUB_API_TOKEN, or --token-file".to_owned(),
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

// --- Exact Hub API Wire Types (matching crates/openplaten-hub/src/{api,session,router,scene}.rs) ---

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

/// Honest, capability-driven power telemetry matching `openplaten_protocol::PowerTelemetry`.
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

/// Device health and memory telemetry matching `openplaten_protocol::Telemetry`.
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

fn default_scene_profile() -> String {
    DEFAULT_PROFILE_ID.to_owned()
}

/// Per-device idle backlight / display sleep policy matching `openplaten-hub`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplaySleepMode {
    /// Dim after `dim_timeout_s`, then blank/sleep backlight after `blank_timeout_s`.
    #[default]
    Sleep,
    /// Dim after `dim_timeout_s`, never blank backlight completely.
    DimOnly,
    /// Keep backlight at `brightness_pct` continuously.
    AlwaysOn,
}

impl DisplaySleepMode {
    /// All modes in UI segmented-control display order.
    pub const ALL: [Self; 3] = [Self::Sleep, Self::DimOnly, Self::AlwaysOn];

    /// Concise user-facing label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sleep => "Sleep",
            Self::DimOnly => "Dim Only",
            Self::AlwaysOn => "Always On",
        }
    }

    /// Plain-language description of what happens when the deck sits idle.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Sleep => "Dims, then turns screen off",
            Self::DimOnly => "Dims — never turns off",
            Self::AlwaysOn => "Stays full brightness",
        }
    }
}

/// Persisted per-device display power & backlight policy matching `openplaten-hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceDisplayPowerConfig {
    pub mode: DisplaySleepMode,
    pub brightness_pct: u8,
    pub idle_dim_pct: u8,
    pub dim_timeout_s: u32,
    pub blank_timeout_s: u32,
}

impl Default for DeviceDisplayPowerConfig {
    fn default() -> Self {
        Self {
            mode: DisplaySleepMode::Sleep,
            brightness_pct: 100,
            idle_dim_pct: 25,
            dim_timeout_s: 30,
            blank_timeout_s: 60,
        }
    }
}

impl DeviceDisplayPowerConfig {
    /// Validate numeric bounds matching `crates/openplaten-hub/src/store.rs`.
    pub fn validate(&self) -> Result<(), HubClientError> {
        if !(MIN_BRIGHTNESS_PCT..=MAX_BRIGHTNESS_PCT).contains(&self.brightness_pct) {
            return Err(HubClientError::InvalidDisplayPower(format!(
                "brightness_pct must be in {MIN_BRIGHTNESS_PCT}..={MAX_BRIGHTNESS_PCT}"
            )));
        }
        if !(MIN_IDLE_DIM_PCT..=MAX_IDLE_DIM_PCT).contains(&self.idle_dim_pct) {
            return Err(HubClientError::InvalidDisplayPower(format!(
                "idle_dim_pct must be in {MIN_IDLE_DIM_PCT}..={MAX_IDLE_DIM_PCT}"
            )));
        }
        if !(MIN_DIM_TIMEOUT_S..=MAX_DIM_TIMEOUT_S).contains(&self.dim_timeout_s) {
            return Err(HubClientError::InvalidDisplayPower(format!(
                "dim_timeout_s must be in {MIN_DIM_TIMEOUT_S}..={MAX_DIM_TIMEOUT_S}"
            )));
        }
        if !(MIN_BLANK_TIMEOUT_S..=MAX_BLANK_TIMEOUT_S).contains(&self.blank_timeout_s) {
            return Err(HubClientError::InvalidDisplayPower(format!(
                "blank_timeout_s must be in {MIN_BLANK_TIMEOUT_S}..={MAX_BLANK_TIMEOUT_S}"
            )));
        }
        Ok(())
    }
}

/// Summary of a named scene layout profile returned by `GET /api/v1/profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    pub revision: u64,
    pub screen_w: u16,
    pub screen_h: u16,
    pub is_default: bool,
    #[serde(default)]
    pub assigned_devices: Vec<String>,
}

/// Response from `GET /api/v1/profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesListResponse {
    pub profiles: Vec<ProfileSummary>,
}

#[derive(Debug, Serialize)]
struct CreateProfileRequest<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clone_from: Option<&'a str>,
}

/// Response from `DELETE /api/v1/profiles/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteProfileResponse {
    pub deleted: bool,
    pub id: String,
    #[serde(default)]
    pub reassigned_devices: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SetDeviceProfileRequest<'a> {
    profile: Option<&'a str>,
}

/// Response from `PUT /api/v1/devices/{id}/profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetDeviceProfileResponse {
    pub device_id: String,
    pub scene_profile: String,
}

/// Response from `PUT /api/v1/devices/{id}/display-power`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetDeviceDisplayPowerResponse {
    pub device_id: String,
    pub display_power: DeviceDisplayPowerConfig,
    pub pushed: bool,
}

/// Validate a scene profile slug (`[a-z0-9][a-z0-9_-]{0,47}`) matching `openplaten-hub`.
pub fn validate_profile_id(id: &str) -> Result<&str, HubClientError> {
    if id.is_empty() || id.len() > MAX_PROFILE_ID_LEN {
        return Err(HubClientError::InvalidProfileId(format!(
            "profile id must be 1..={MAX_PROFILE_ID_LEN} ASCII characters matching [a-z0-9][a-z0-9_-]*"
        )));
    }
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return Err(HubClientError::InvalidProfileId(
            "profile id cannot be empty".to_owned(),
        ));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(HubClientError::InvalidProfileId(format!(
            "profile id `{id}` must start with a lowercase letter or digit"
        )));
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
        return Err(HubClientError::InvalidProfileId(format!(
            "profile id `{id}` may only contain lowercase letters, digits, `_`, or `-`"
        )));
    }
    Ok(id)
}

/// Convert arbitrary user text (e.g. `"7B Studio!"` or `"Desk — Left"`) into a valid
/// `[a-z0-9][a-z0-9_-]{0,47}` profile slug.
///
/// Collapses consecutive separators into a single `-`, trims leading/trailing separators, and
/// returns an empty string when no ASCII alphanumeric characters are present.
#[must_use]
pub fn sanitize_profile_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_PROFILE_ID_LEN));
    let mut pending_sep = false;

    for ch in raw.chars() {
        if out.len() >= MAX_PROFILE_ID_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            if pending_sep && !out.is_empty() && out.len() < MAX_PROFILE_ID_LEN {
                out.push('-');
                if out.len() >= MAX_PROFILE_ID_LEN {
                    break;
                }
            }
            out.push(ch.to_ascii_lowercase());
            pending_sep = false;
        } else if ch == '_' && !out.is_empty() {
            pending_sep = false;
            out.push('_');
        } else if !out.is_empty() {
            pending_sep = true;
        }
    }

    while out.ends_with(['-', '_']) {
        out.pop();
    }
    out
}

/// Derive a unique non-`"default"` profile slug from `base_raw`, appending `-2`, `-3`, etc.
/// whenever the slug is reserved (`"default"`) or already present in `existing`.
#[must_use]
pub fn unique_profile_slug<'a>(
    base_raw: &str,
    existing: impl IntoIterator<Item = &'a str>,
) -> String {
    use std::collections::HashSet;
    let taken: HashSet<&str> = existing.into_iter().collect();
    let mut base = sanitize_profile_slug(base_raw);
    if base.is_empty() {
        "layout".clone_into(&mut base);
    }
    if base != DEFAULT_PROFILE_ID && !taken.contains(base.as_str()) {
        return base;
    }
    for n in 2..=999 {
        let suffix = format!("-{n}");
        let max_prefix = MAX_PROFILE_ID_LEN.saturating_sub(suffix.len());
        let mut prefix = base.chars().take(max_prefix).collect::<String>();
        while prefix.ends_with(['-', '_']) {
            prefix.pop();
        }
        if prefix.is_empty() {
            "layout".clone_into(&mut prefix);
        }
        let candidate = format!("{prefix}{suffix}");
        if candidate != DEFAULT_PROFILE_ID && !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    "layout-copy".to_owned()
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
    #[serde(default = "default_scene_profile")]
    pub scene_profile: String,
    #[serde(default)]
    pub display_power: DeviceDisplayPowerConfig,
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

/// Visual widget kind matching `crates/openplaten-hub/src/scene.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetKind {
    Button,
    Slider,
    Gauge,
    Clock,
    MediaCard,
    Composite,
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
            Self::Composite => "Composite",
        }
    }
}

/// Composite child node kinds matching `crates/openplaten-hub/src/scene.rs` (`wire_node` key `0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompositeNodeKind {
    Row,
    Col,
    Button,
    Slider,
    Label,
    Image,
    Bar,
    Spacer,
}

impl CompositeNodeKind {
    /// All primitive node kinds in palette display order.
    pub const ALL: [Self; 8] = [
        Self::Row,
        Self::Col,
        Self::Button,
        Self::Slider,
        Self::Label,
        Self::Image,
        Self::Bar,
        Self::Spacer,
    ];

    /// Returns `true` for container nodes (`Row` or `Col`) that can own child nodes.
    #[must_use]
    pub const fn is_container(self) -> bool {
        matches!(self, Self::Row | Self::Col)
    }

    /// Human-readable label for palette and inspector UI.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Row => "Row",
            Self::Col => "Col",
            Self::Button => "Button",
            Self::Slider => "Slider",
            Self::Label => "Label",
            Self::Image => "Image",
            Self::Bar => "Bar",
            Self::Spacer => "Spacer",
        }
    }

    /// Compact uppercase tag for tree row badges.
    #[must_use]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::Row => "ROW",
            Self::Col => "COL",
            Self::Button => "BTN",
            Self::Slider => "SLD",
            Self::Label => "LBL",
            Self::Image => "IMG",
            Self::Bar => "BAR",
            Self::Spacer => "SPC",
        }
    }
}

/// Normalize a Lucide icon name by trimming whitespace and stripping any `"lucide:"` prefix.
#[must_use]
pub fn normalize_icon_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("lucide:")
        .or_else(|| trimmed.strip_prefix("LUCIDE:"))
        .unwrap_or(trimmed);
    stripped.trim().to_ascii_lowercase()
}

/// Validate a Lucide icon name path segment (`1..=64` ASCII `[a-z0-9-]`, preventing path traversal).
pub fn validate_icon_name(raw: &str) -> Result<String, HubClientError> {
    let normalized = normalize_icon_name(raw);
    if normalized.is_empty() || normalized.len() > MAX_ICON_NAME_LEN {
        return Err(HubClientError::InvalidIconName(
            "icon name length must be 1..=64 bytes",
        ));
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(HubClientError::InvalidIconName(
            "icon name must contain only lowercase ASCII letters, digits, or `-`",
        ));
    }
    Ok(normalized)
}

/// Declarative Lucide icon specification shared by [`WidgetDef`] and [`CompositeNode`].
///
/// Deserializes BOTH string shorthand (`"play"`, `"lucide:play"`) AND structured objects
/// (`{ "name": "play", "color_rgb": ..., "size_px": ..., "stroke_width_x10": ... }`),
/// while always serializing cleanly as an object with optional fields omitted when `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IconSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_width_x10: Option<u8>,
}

impl IconSpec {
    /// Construct a minimal [`IconSpec`] for the given Lucide icon name.
    #[must_use]
    pub fn named(name: impl AsRef<str>) -> Self {
        Self {
            name: normalize_icon_name(name.as_ref()),
            color_rgb: None,
            size_px: None,
            stroke_width_x10: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IconSpecWire {
    Shorthand(String),
    Object {
        name: String,
        #[serde(default)]
        color_rgb: Option<u32>,
        #[serde(default)]
        size_px: Option<u16>,
        #[serde(default)]
        stroke_width_x10: Option<u8>,
    },
}

impl<'de> Deserialize<'de> for IconSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match IconSpecWire::deserialize(deserializer)? {
            IconSpecWire::Shorthand(raw) => {
                let name = normalize_icon_name(&raw);
                if name.is_empty() {
                    return Err(serde::de::Error::custom("icon name cannot be empty"));
                }
                Ok(Self {
                    name,
                    color_rgb: None,
                    size_px: None,
                    stroke_width_x10: None,
                })
            }
            IconSpecWire::Object {
                name,
                color_rgb,
                size_px,
                stroke_width_x10,
            } => {
                let normalized = normalize_icon_name(&name);
                if normalized.is_empty() {
                    return Err(serde::de::Error::custom("icon name cannot be empty"));
                }
                Ok(Self {
                    name: normalized,
                    color_rgb: color_rgb.map(|c| c & MAX_RGB_COLOR),
                    size_px,
                    stroke_width_x10,
                })
            }
        }
    }
}

/// Single icon entry returned by `GET /api/v1/icons`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconCatalogItem {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub categories: Vec<String>,
}

/// Response returned by `GET /api/v1/icons`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconCatalogResponse {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub items: Vec<IconCatalogItem>,
}

/// Request body for `POST /api/v1/icons/render`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconRenderRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_width_x10: Option<u8>,
}

/// Flat pre-order composite node matching `crates/openplaten-hub/src/scene.rs` verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositeNode {
    pub kind: CompositeNodeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_idx: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grow: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_value: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_hash16: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_icon: Option<IconSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align_main: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align_cross: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_align: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_fit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_x_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_y_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub square: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_text: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_pos: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl CompositeNode {
    /// Construct a minimal [`CompositeNode`] with all optional fields cleared.
    #[must_use]
    pub const fn new(kind: CompositeNodeKind, parent_idx: Option<i16>) -> Self {
        Self {
            kind,
            parent_idx,
            id: None,
            text: None,
            bg_rgb: None,
            fg_rgb: None,
            grow: None,
            w_px: None,
            h_px: None,
            gap_px: None,
            pad_px: None,
            font_size: None,
            vertical: None,
            value: None,
            min_value: None,
            max_value: None,
            img_hash16: None,
            icon: None,
            active_icon: None,
            active_label: None,
            active_bg_rgb: None,
            active_fg_rgb: None,
            bind: None,
            align_main: None,
            align_cross: None,
            text_align: None,
            image_fit: None,
            radius_px: None,
            border_px: None,
            border_rgb: None,
            pad_x_px: None,
            pad_y_px: None,
            square: None,
            scroll_text: None,
            max_lines: None,
            icon_pos: None,
            extra: BTreeMap::new(),
        }
    }
}

/// Origin of a [`MetaWidgetTemplate`] matching `crates/openplaten-hub/src/meta_widgets.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetaWidgetSource {
    Builtin,
    User,
    Lua,
}

impl MetaWidgetSource {
    /// Short badge text for library rows.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Builtin => "Starter",
            Self::User => "Custom",
            Self::Lua => "Lua",
        }
    }
}

const fn default_user_source() -> MetaWidgetSource {
    MetaWidgetSource::User
}

/// Reusable composable meta-widget template matching `crates/openplaten-hub/src/meta_widgets.rs` verbatim.
///
/// Retains `default_actions` as lossless [`serde_json::Value`] entries so every Hub `ButtonAction`
/// variant round-trips cleanly on `PUT /api/v1/meta-widgets/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaWidgetTemplate {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub default_col_span: u8,
    pub default_row_span: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgb: Option<u32>,
    pub nodes: Vec<CompositeNode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_actions: BTreeMap<String, serde_json::Value>,
    #[serde(default = "default_user_source")]
    pub source: MetaWidgetSource,
    #[serde(default)]
    pub has_builtin_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua_code: Option<String>,
    #[serde(default)]
    pub revision: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl MetaWidgetTemplate {
    /// Returns `true` when this template is an unmodified factory starter suggestion.
    #[must_use]
    pub const fn is_unmodified_starter(&self) -> bool {
        matches!(self.source, MetaWidgetSource::Builtin)
    }

    /// Returns `true` when this starter template has been customized in place by the user
    /// and can be reset back to its factory default via `DELETE /api/v1/meta-widgets/{id}`.
    #[must_use]
    pub const fn is_customized_starter(&self) -> bool {
        matches!(self.source, MetaWidgetSource::User) && self.has_builtin_default
    }

    /// Human-friendly badge label (`"Starter"`, `"Customized"`, `"Custom"`, or `"Lua"`).
    #[must_use]
    pub const fn status_badge_label(&self) -> &'static str {
        if self.is_customized_starter() {
            "Customized"
        } else if self.is_unmodified_starter() {
            "Starter"
        } else {
            self.source.badge_label()
        }
    }
}

/// Request body for `POST /api/v1/meta-widgets/{id}/sync-instances`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncInstancesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub widget_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_span: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_custom_actions: Option<bool>,
}

/// Response from `POST /api/v1/meta-widgets/{id}/sync-instances`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncInstancesResponse {
    #[serde(default)]
    pub template_id: String,
    #[serde(default)]
    pub template_revision: u64,
    #[serde(default)]
    pub updated_widget_ids: Vec<String>,
    pub scene: SceneDocument,
}

/// Live media player snapshot embedded inside [`LiveStateSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveMediaSnapshot {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub is_playing: bool,
    #[serde(default)]
    pub progress_permille: i32,
    #[serde(default)]
    pub position_ms: Option<u64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub art_hash16_hex: Option<String>,
}

/// Live custom Lua binding value embedded inside [`LiveStateSnapshot::lua_bindings`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveLuaBindingValue {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub sublabel: Option<String>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub value: Option<i32>,
}

/// Live host snapshot returned by `GET /api/v1/live-state`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveStateSnapshot {
    #[serde(default)]
    pub clock_time: String,
    #[serde(default)]
    pub clock_date: String,
    #[serde(default)]
    pub cpu_pct: Option<f32>,
    #[serde(default)]
    pub ram_pct: Option<u8>,
    #[serde(default)]
    pub ram_used_gb: Option<f32>,
    #[serde(default)]
    pub volume_pct: Option<u8>,
    #[serde(default)]
    pub muted: Option<bool>,
    #[serde(default)]
    pub active_target: Option<String>,
    #[serde(default)]
    pub media: LiveMediaSnapshot,
    #[serde(default)]
    pub lua_bindings: BTreeMap<String, LiveLuaBindingValue>,
    #[serde(default)]
    pub lua_handlers: BTreeMap<String, Vec<String>>,
}

/// Request payload for `POST /api/v1/actions/test`.
#[derive(Debug, Serialize)]
struct TestActionRequest<'a> {
    action: &'a serde_json::Value,
}

/// Outcome returned by `POST /api/v1/actions/test`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestActionOutcome {
    pub ok: bool,
    pub simulated: bool,
    pub message: String,
}

/// Classification of a Lua file discovered inside `--scripts-dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptKind {
    Entry,
    Component,
    Lib,
    Standalone,
}

impl ScriptKind {
    /// Short uppercase badge label for the Script Editor file tree.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Entry => "ENTRY",
            Self::Component => "COMP",
            Self::Lib => "LIB",
            Self::Standalone => "SCRIPT",
        }
    }
}

/// Metadata for a single Lua script file returned by `GET /api/v1/scripts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptEntry {
    pub path: String,
    pub kind: ScriptKind,
    pub size_bytes: u64,
    pub loaded: bool,
    #[serde(default)]
    pub handlers: Vec<String>,
    #[serde(default)]
    pub timers: usize,
    #[serde(default)]
    pub error: Option<String>,
}

/// Response returned by `GET /api/v1/scripts` and `POST /api/v1/scripts/reload`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptsListResponse {
    pub scripts_dir_configured: bool,
    pub has_init_lua: bool,
    #[serde(default)]
    pub scripts: Vec<ScriptEntry>,
}

/// Response returned by `GET /api/v1/scripts/{*path}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptContentResponse {
    pub path: String,
    pub content: String,
}

/// Request payload for `PUT /api/v1/scripts/{*path}`.
#[derive(Debug, Serialize)]
struct PutScriptRequest<'a> {
    content: &'a str,
}

/// Successful save + hot-reload response from `PUT /api/v1/scripts/{*path}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutScriptSavedResponse {
    pub path: String,
    pub saved: bool,
    pub reloaded: bool,
    #[serde(default)]
    pub handlers: Vec<String>,
    #[serde(default)]
    pub timers: usize,
}

#[derive(Debug, Deserialize)]
struct LuaReloadFailedBody {
    #[serde(default)]
    error: String,
    message: String,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    saved: bool,
    #[serde(default)]
    previous_generation_kept: bool,
}

/// Structured outcome for `PUT /api/v1/scripts/{*path}` handling both `200 OK` and `422`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutScriptOutcome {
    Saved(PutScriptSavedResponse),
    ReloadFailed {
        message: String,
        line: Option<u32>,
        saved: bool,
        previous_generation_kept: bool,
    },
}

/// Outcome returned by `DELETE /api/v1/scripts/{*path}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteScriptOutcome {
    pub path: String,
    pub deleted: bool,
    #[serde(default)]
    pub reloaded_scripts: Vec<String>,
    #[serde(default)]
    pub reload_errors: BTreeMap<String, String>,
}

/// Validate a relative Lua script path and percent-encode each segment while preserving `/`.
pub fn encode_script_api_path(rel_path: &str) -> Result<String, HubClientError> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err(HubClientError::InvalidScriptPath(
            "script path cannot be empty",
        ));
    }
    if trimmed.starts_with('/') || trimmed.ends_with('/') {
        return Err(HubClientError::InvalidScriptPath(
            "script path cannot start or end with `/`",
        ));
    }
    if trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Err(HubClientError::InvalidScriptPath(
            "script path cannot contain backslashes or control characters",
        ));
    }
    let mut encoded_segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(HubClientError::InvalidScriptPath(
                "script path cannot contain empty, `.`, or `..` segments",
            ));
        }
        encoded_segments.push(percent_encode_query(seg));
    }
    Ok(format!("/api/v1/scripts/{}", encoded_segments.join("/")))
}

/// Response from `GET /api/v1/meta-widgets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaWidgetsListResponse {
    pub templates: Vec<MetaWidgetTemplate>,
}

/// Response from `PUT /api/v1/meta-widgets/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaWidgetUpsertResponse {
    pub template: MetaWidgetTemplate,
}

/// Response from `DELETE /api/v1/meta-widgets/{id}`.
///
/// Deleting a customized starter template resets it to its factory default and sets
/// `reset_to_default = true` with the restored factory `template`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaWidgetDeleteResponse {
    pub deleted: bool,
    #[serde(default)]
    pub reset_to_default: bool,
    pub id: String,
    #[serde(default)]
    pub template: Option<MetaWidgetTemplate>,
}

#[derive(Debug, Serialize)]
struct EvalMetaWidgetLuaRequest<'a> {
    lua_code: &'a str,
}

/// Response from `POST /api/v1/meta-widgets/eval-lua` (`200 OK` or `400 Bad Request`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalMetaWidgetLuaResponse {
    pub ok: bool,
    #[serde(default)]
    pub template: Option<MetaWidgetTemplate>,
    #[serde(default)]
    pub error: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_icon: Option<IconSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<CompositeNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub template_node_ids: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Declarative grid tab within a [`SceneDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabDef {
    pub id: String,
    pub title: String,
    pub scope: TabScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub cols: u8,
    pub rows: u8,
    pub widgets: Vec<WidgetDef>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    pub tabs: Vec<TabDef>,
    #[serde(default)]
    pub actions: BTreeMap<String, serde_json::Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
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

#[derive(Serialize)]
struct PairDeviceRequest<'a> {
    device_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    psk_hex: Option<&'a str>,
}

impl fmt::Debug for PairDeviceRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairDeviceRequest")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("psk_hex", &self.psk_hex.map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Response from `POST /api/v1/devices/pair`.
///
/// Zeroizes `psk_hex` on drop and redacts it in `Debug` output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct PairDeviceResponse {
    pub device_id: String,
    pub name: String,
    pub psk_hex: String,
    pub already_paired: bool,
}

impl fmt::Debug for PairDeviceResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairDeviceResponse")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("psk_hex", &"[REDACTED]")
            .field("already_paired", &self.already_paired)
            .finish()
    }
}

/// Public TLS pinning metadata exposed by `GET /api/v1/hub/pairing`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPairingInfo {
    pub wss_port: Option<u16>,
    pub cert_sha256_hex: Option<String>,
    pub cert_pem: Option<String>,
    #[serde(default)]
    pub suggested_wss_urls: Vec<String>,
}

/// Request body for `POST /api/v1/devices/{id}/provision-net`.
///
/// Zeroizes Wi-Fi credential material on drop and strictly redacts `wifi_pass` in `Debug` output.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct ProvisionNetRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_ssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_pass: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_wss_url: Option<String>,
}

impl fmt::Debug for ProvisionNetRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvisionNetRequest")
            .field("wifi_ssid", &self.wifi_ssid)
            .field("wifi_pass", &self.wifi_pass.as_ref().map(|_| "[REDACTED]"))
            .field("hub_wss_url", &self.hub_wss_url)
            .finish()
    }
}

/// Response from `POST /api/v1/devices/{id}/provision-net`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionNetResponse {
    pub ok: bool,
    pub wifi_configured: bool,
    pub wss_configured: bool,
    pub hub_wss_url: Option<String>,
    pub wifi_ip: Option<String>,
    pub err: Option<String>,
}

/// Validate a Hub `wss://` deck URL matching `crates/openplaten-hub/src/api.rs`.
pub fn validate_hub_wss_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > MAX_HUB_WSS_URL_LEN {
        return Err("hub_wss_url must be 1..=192 bytes");
    }
    let Some(rest) = url.strip_prefix("wss://") else {
        return Err("hub_wss_url must start with wss://");
    };
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '#' | '@'))
    {
        return Err("hub_wss_url cannot contain #, @, whitespace, or control characters");
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return Err("hub_wss_url must contain a valid host");
    }
    Ok(())
}

/// Validate a [`ProvisionNetRequest`] client-side matching `crates/openplaten-hub/src/api.rs`.
pub fn validate_provision_net_request(req: &ProvisionNetRequest) -> Result<(), HubClientError> {
    if req.wifi_pass.is_some() && req.wifi_ssid.is_none() {
        return Err(HubClientError::InvalidProvisionRequest(
            "wifi_pass requires wifi_ssid".to_owned(),
        ));
    }
    if let Some(ref ssid) = req.wifi_ssid {
        if ssid.is_empty() || ssid.len() > MAX_WIFI_SSID_LEN {
            return Err(HubClientError::InvalidProvisionRequest(format!(
                "wifi_ssid must be 1..={MAX_WIFI_SSID_LEN} bytes"
            )));
        }
        if ssid.as_bytes().contains(&0) {
            return Err(HubClientError::InvalidProvisionRequest(
                "wifi_ssid cannot contain NUL bytes".to_owned(),
            ));
        }
    }
    if let Some(ref pass) = req.wifi_pass {
        if pass.len() > MAX_WIFI_PASS_LEN {
            return Err(HubClientError::InvalidProvisionRequest(format!(
                "wifi_pass must be 0..={MAX_WIFI_PASS_LEN} bytes"
            )));
        }
        if pass.as_bytes().contains(&0) {
            return Err(HubClientError::InvalidProvisionRequest(
                "wifi_pass cannot contain NUL bytes".to_owned(),
            ));
        }
    }
    if let Some(ref explicit_url) = req.hub_wss_url {
        validate_hub_wss_url(explicit_url)
            .map_err(|msg| HubClientError::InvalidProvisionRequest(msg.to_owned()))?;
    }
    Ok(())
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

/// Validated meta-widget template ID matching `crates/openplaten-hub/src/meta_widgets.rs`
/// (`1..=64` ASCII alphanumeric, `_`, or `-` characters).
pub fn validate_meta_widget_id(id: &str) -> Result<&str, HubClientError> {
    if id.is_empty() || id.len() > MAX_WIDGET_ID_LEN {
        return Err(HubClientError::InvalidTemplateId(
            "template id length must be 1..=64 bytes",
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(HubClientError::InvalidTemplateId(
            "template id must contain only ASCII letters, digits, `_`, or `-`",
        ));
    }
    Ok(id)
}

/// Generates clean, readable Lua 5.4 `deck:define_widget(...)` source code matching
/// `crates/openplaten-hub/src/meta_widgets.rs::generate_lua_code` verbatim.
#[must_use]
pub fn generate_lua_preview(tpl: &MetaWidgetTemplate) -> String {
    let mut out = String::new();
    let safe_comment_name: String = tpl.name.chars().filter(|c| !c.is_control()).collect();
    let _ = writeln!(out, "-- openplaten meta-widget: {safe_comment_name}");
    let _ = writeln!(out, "deck:define_widget({}, {{", lua_quote(&tpl.id));
    let _ = writeln!(out, "  name = {},", lua_quote(&tpl.name));
    if !tpl.description.is_empty() {
        let _ = writeln!(out, "  description = {},", lua_quote(&tpl.description));
    }
    let _ = writeln!(out, "  col_span = {},", tpl.default_col_span);
    let _ = writeln!(out, "  row_span = {},", tpl.default_row_span);
    if let Some(bg) = tpl.bg_rgb {
        let _ = writeln!(out, "  bg_rgb = 0x{bg:06X},");
    }
    if let Some(fg) = tpl.fg_rgb {
        let _ = writeln!(out, "  fg_rgb = 0x{fg:06X},");
    }
    let _ = writeln!(out, "}}, function(props)");

    if tpl.nodes.is_empty() {
        let _ = writeln!(out, "  return ui.col({{}})");
    } else {
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); tpl.nodes.len()];
        for (idx, node) in tpl.nodes.iter().enumerate().skip(1) {
            if let Some(p) = node.parent_idx
                && p >= 0
                && let Ok(pu) = usize::try_from(p)
                && pu < idx
            {
                children[pu].push(idx);
            }
        }
        out.push_str("  return ");
        write_lua_node(&mut out, &tpl.nodes, &children, 0, 1);
        out.push('\n');
    }

    out.push_str("end)\n");
    out
}

fn write_lua_node(
    out: &mut String,
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
    idx: usize,
    indent: usize,
) {
    let node = &nodes[idx];
    let ctor = match node.kind {
        CompositeNodeKind::Row => "ui.row",
        CompositeNodeKind::Col => "ui.col",
        CompositeNodeKind::Button => "ui.button",
        CompositeNodeKind::Slider => "ui.slider",
        CompositeNodeKind::Label => "ui.label",
        CompositeNodeKind::Image => "ui.image",
        CompositeNodeKind::Bar => "ui.bar",
        CompositeNodeKind::Spacer => "ui.spacer",
    };

    let opts = format_node_opts_lua(node);
    let kids = &children[idx];

    if matches!(node.kind, CompositeNodeKind::Row | CompositeNodeKind::Col) && !kids.is_empty() {
        let _ = writeln!(out, "{ctor}({opts}, {{");
        for &child_idx in kids {
            push_indent(out, indent + 1);
            write_lua_node(out, nodes, children, child_idx, indent + 1);
            out.push_str(",\n");
        }
        push_indent(out, indent);
        out.push_str("})");
    } else {
        let _ = write!(out, "{ctor}({opts})");
    }
}

#[allow(clippy::too_many_lines)]
fn format_node_opts_lua(node: &CompositeNode) -> String {
    let mut fields: Vec<String> = Vec::new();
    if let Some(ref id) = node.id {
        fields.push(format!("id = {}", lua_quote(id)));
    }
    if let Some(ref text) = node.text {
        fields.push(format!("text = {}", lua_quote(text)));
    }
    if let Some(grow) = node.grow {
        fields.push(format!("grow = {grow}"));
    }
    if let Some(w) = node.w_px {
        fields.push(format!("w_px = {w}"));
    }
    if let Some(h) = node.h_px {
        fields.push(format!("h_px = {h}"));
    }
    if let Some(gap) = node.gap_px {
        fields.push(format!("gap_px = {gap}"));
    }
    if let Some(pad) = node.pad_px {
        fields.push(format!("pad_px = {pad}"));
    }
    if let Some(fs) = node.font_size {
        fields.push(format!("font_size = {fs}"));
    }
    if let Some(vert) = node.vertical {
        fields.push(format!("vertical = {vert}"));
    }
    if let Some(bg) = node.bg_rgb {
        fields.push(format!("bg_rgb = 0x{bg:06X}"));
    }
    if let Some(fg) = node.fg_rgb {
        fields.push(format!("fg_rgb = 0x{fg:06X}"));
    }
    if let Some(val) = node.value {
        fields.push(format!("value = {val}"));
    }
    if let Some(min_v) = node.min_value {
        fields.push(format!("min_value = {min_v}"));
    }
    if let Some(max_v) = node.max_value {
        fields.push(format!("max_value = {max_v}"));
    }
    if let Some(ref hash) = node.img_hash16 {
        fields.push(format!("img_hash16 = {}", lua_quote(hash)));
    }
    if let Some(ref ic) = node.icon {
        fields.push(format!("icon = {}", format_icon_spec_lua(ic)));
    }
    if let Some(ref aic) = node.active_icon {
        fields.push(format!("active_icon = {}", format_icon_spec_lua(aic)));
    }
    if let Some(ref albl) = node.active_label {
        fields.push(format!("active_label = {}", lua_quote(albl)));
    }
    if let Some(abg) = node.active_bg_rgb {
        fields.push(format!("active_bg_rgb = 0x{abg:06X}"));
    }
    if let Some(afg) = node.active_fg_rgb {
        fields.push(format!("active_fg_rgb = 0x{afg:06X}"));
    }
    if let Some(ref bind) = node.bind {
        fields.push(format!("bind = {}", lua_quote(bind)));
    }
    if let Some(ref am) = node.align_main {
        fields.push(format!("align_main = {}", lua_quote(am)));
    }
    if let Some(ref ac) = node.align_cross {
        fields.push(format!("align_cross = {}", lua_quote(ac)));
    }
    if let Some(ref ta) = node.text_align {
        fields.push(format!("text_align = {}", lua_quote(ta)));
    }
    if let Some(ref fit) = node.image_fit {
        fields.push(format!("image_fit = {}", lua_quote(fit)));
    }
    if let Some(r) = node.radius_px {
        fields.push(format!("radius_px = {r}"));
    }
    if let Some(b) = node.border_px {
        fields.push(format!("border_px = {b}"));
    }
    if let Some(bc) = node.border_rgb {
        fields.push(format!("border_rgb = 0x{bc:06X}"));
    }
    if let Some(px_v) = node.pad_x_px {
        fields.push(format!("pad_x_px = {px_v}"));
    }
    if let Some(py_v) = node.pad_y_px {
        fields.push(format!("pad_y_px = {py_v}"));
    }
    if let Some(sq) = node.square {
        fields.push(format!("square = {sq}"));
    }
    if let Some(sc) = node.scroll_text {
        fields.push(format!("scroll_text = {sc}"));
    }
    if let Some(ml) = node.max_lines {
        fields.push(format!("max_lines = {ml}"));
    }
    if let Some(ref ip) = node.icon_pos {
        fields.push(format!("icon_pos = {}", lua_quote(ip)));
    }

    if fields.is_empty() {
        "{}".to_owned()
    } else {
        format!("{{ {} }}", fields.join(", "))
    }
}

fn format_icon_spec_lua(spec: &IconSpec) -> String {
    if spec.color_rgb.is_none() && spec.size_px.is_none() && spec.stroke_width_x10.is_none() {
        return lua_quote(&spec.name);
    }
    let mut parts = vec![format!("name = {}", lua_quote(&spec.name))];
    if let Some(c) = spec.color_rgb {
        parts.push(format!("color_rgb = 0x{c:06X}"));
    }
    if let Some(sz) = spec.size_px {
        parts.push(format!("size_px = {sz}"));
    }
    if let Some(sw) = spec.stroke_width_x10 {
        parts.push(format!("stroke_width_x10 = {sw}"));
    }
    format!("{{ {} }}", parts.join(", "))
}

fn push_indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn lua_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\{:03}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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

/// Hardened synchronous loopback HTTP client for `openplaten-hub`'s Control API.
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

    /// Lightweight reachability probe against `GET /api/v1/health`.
    ///
    /// Returns `true` if any HTTP response is received (even `401`/`403`, indicating a Hub is
    /// already bound to this loopback port) and `false` on connection refusal or timeout.
    pub(crate) fn probe_reachable(&self) -> bool {
        let url = format!("{}/api/v1/health", self.base_url.as_str());
        let auth = self.token.authorization_header();
        self.agent
            .get(&url)
            .header("Authorization", auth.as_str())
            .call()
            .is_ok()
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
    #[allow(dead_code)]
    pub fn put_scene(&self, scene: &SceneDocument) -> Result<SceneDocument, HubClientError> {
        self.put_json("/api/v1/scene", scene)
    }

    /// `GET /api/v1/profiles`
    pub fn list_profiles(&self) -> Result<ProfilesListResponse, HubClientError> {
        self.get_json("/api/v1/profiles")
    }

    /// `POST /api/v1/profiles`
    pub fn create_profile(
        &self,
        id: &str,
        name: Option<&str>,
        clone_from: Option<&str>,
    ) -> Result<ProfileSummary, HubClientError> {
        let valid_id = validate_profile_id(id)?;
        if valid_id == DEFAULT_PROFILE_ID {
            return Err(HubClientError::InvalidProfileId(
                "cannot create a profile named `default`".to_owned(),
            ));
        }
        let valid_clone = match clone_from {
            Some(c) => Some(validate_profile_id(c)?),
            None => None,
        };
        self.post_json(
            "/api/v1/profiles",
            &CreateProfileRequest {
                id: valid_id,
                name,
                clone_from: valid_clone,
            },
        )
    }

    /// `DELETE /api/v1/profiles/{id}`
    pub fn delete_profile(&self, id: &str) -> Result<DeleteProfileResponse, HubClientError> {
        let valid_id = validate_profile_id(id)?;
        if valid_id == DEFAULT_PROFILE_ID {
            return Err(HubClientError::InvalidProfileId(
                "cannot delete the built-in `default` profile".to_owned(),
            ));
        }
        let path = format!("/api/v1/profiles/{valid_id}");
        self.delete_json(&path)
    }

    /// `GET /api/v1/profiles/{id}/scene`
    pub fn get_profile_scene(&self, id: &str) -> Result<SceneDocument, HubClientError> {
        let valid_id = validate_profile_id(id)?;
        let path = format!("/api/v1/profiles/{valid_id}/scene");
        self.get_json(&path)
    }

    /// `PUT /api/v1/profiles/{id}/scene`
    pub fn put_profile_scene(
        &self,
        id: &str,
        scene: &SceneDocument,
    ) -> Result<SceneDocument, HubClientError> {
        let valid_id = validate_profile_id(id)?;
        let path = format!("/api/v1/profiles/{valid_id}/scene");
        self.put_json(&path, scene)
    }

    /// `PUT /api/v1/devices/{id}/profile`
    pub fn set_device_profile(
        &self,
        device_id: &str,
        profile: Option<&str>,
    ) -> Result<SetDeviceProfileResponse, HubClientError> {
        let valid_dev = validate_device_id(device_id)?;
        let valid_profile = match profile {
            None | Some(DEFAULT_PROFILE_ID) => None,
            Some(p) => Some(validate_profile_id(p)?),
        };
        let path = format!("/api/v1/devices/{valid_dev}/profile");
        self.put_json(
            &path,
            &SetDeviceProfileRequest {
                profile: valid_profile,
            },
        )
    }

    /// `PUT /api/v1/devices/{id}/display-power`
    pub fn set_device_display_power(
        &self,
        device_id: &str,
        cfg: &DeviceDisplayPowerConfig,
    ) -> Result<SetDeviceDisplayPowerResponse, HubClientError> {
        let valid_dev = validate_device_id(device_id)?;
        cfg.validate()?;
        let path = format!("/api/v1/devices/{valid_dev}/display-power");
        self.put_json(&path, cfg)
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

    /// `POST /api/v1/devices/pair`
    pub fn pair_device(
        &self,
        device_id: &str,
        name: Option<&str>,
        psk_hex: Option<&str>,
    ) -> Result<PairDeviceResponse, HubClientError> {
        let valid_id = validate_device_id(device_id)?;
        self.post_json(
            "/api/v1/devices/pair",
            &PairDeviceRequest {
                device_id: valid_id,
                name,
                psk_hex,
            },
        )
    }

    /// `POST /api/v1/devices/{id}/provision-net`
    ///
    /// Pushes Wi-Fi credentials and Hub `wss://` endpoint metadata to a USB-connected deck.
    /// The serialized JSON body is wrapped in [`Zeroizing`] so `wifi_pass` bytes are scrubbed
    /// immediately after transmission; redirects and proxies remain disabled on the agent.
    pub fn provision_net(
        &self,
        device_id: &str,
        req: &ProvisionNetRequest,
    ) -> Result<ProvisionNetResponse, HubClientError> {
        let id = validate_device_id(device_id)?;
        validate_provision_net_request(req)?;
        let path = format!("/api/v1/devices/{id}/provision-net");
        let auth = self.token.authorization_header();
        let payload = Zeroizing::new(serde_json::to_vec(req)?);
        let response = self
            .agent
            .post(&self.endpoint(&path))
            .config()
            .timeout_global(Some(PROVISION_REQUEST_TIMEOUT))
            .build()
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .send(payload.as_slice())
            .map_err(|err| HubClientError::Transport(err.to_string()))?;
        parse_json_response(response)
    }

    /// `GET /api/v1/hub/pairing`
    pub fn hub_pairing(&self) -> Result<HubPairingInfo, HubClientError> {
        self.get_json("/api/v1/hub/pairing")
    }

    /// `GET /api/v1/meta-widgets`
    pub fn list_meta_widgets(&self) -> Result<MetaWidgetsListResponse, HubClientError> {
        self.get_json("/api/v1/meta-widgets")
    }

    /// `PUT /api/v1/meta-widgets/{id}`
    pub fn put_meta_widget(
        &self,
        id: &str,
        template: &MetaWidgetTemplate,
    ) -> Result<MetaWidgetUpsertResponse, HubClientError> {
        let valid_id = validate_meta_widget_id(id)?;
        let path = format!("/api/v1/meta-widgets/{valid_id}");
        self.put_json(&path, template)
    }

    /// `DELETE /api/v1/meta-widgets/{id}`
    pub fn delete_meta_widget(&self, id: &str) -> Result<MetaWidgetDeleteResponse, HubClientError> {
        let valid_id = validate_meta_widget_id(id)?;
        let path = format!("/api/v1/meta-widgets/{valid_id}");
        self.delete_json(&path)
    }

    /// `POST /api/v1/meta-widgets/{id}/sync-instances`
    pub fn sync_meta_widget_instances(
        &self,
        id: &str,
        req: &SyncInstancesRequest,
    ) -> Result<SyncInstancesResponse, HubClientError> {
        let valid_id = validate_meta_widget_id(id)?;
        let path = format!("/api/v1/meta-widgets/{valid_id}/sync-instances");
        self.post_json(&path, req)
    }

    /// `POST /api/v1/meta-widgets/eval-lua`
    ///
    /// Evaluates raw Lua 5.4 `deck:define_widget(...)` source via `openplaten-hub` without persisting it.
    /// Cleanly handles BOTH `200 OK` (`{ ok: true, template }`) and `400 Bad Request`
    /// (`{ ok: false, error }`) as structured [`EvalMetaWidgetLuaResponse`] results.
    pub fn eval_meta_widget_lua(
        &self,
        lua_code: &str,
    ) -> Result<EvalMetaWidgetLuaResponse, HubClientError> {
        let auth = self.token.authorization_header();
        let payload = serde_json::to_vec(&EvalMetaWidgetLuaRequest { lua_code })?;
        let mut response = self
            .agent
            .post(&self.endpoint("/api/v1/meta-widgets/eval-lua"))
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .send(payload.as_slice())
            .map_err(|err| HubClientError::Transport(err.to_string()))?;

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
        if status == 400
            && let Ok(parsed) = serde_json::from_slice::<EvalMetaWidgetLuaResponse>(&bytes)
        {
            return Ok(parsed);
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

    /// `GET /api/v1/live-state`
    pub fn live_state(&self) -> Result<LiveStateSnapshot, HubClientError> {
        self.get_json("/api/v1/live-state")
    }

    /// `GET /api/v1/icons?q=&category=&limit=&offset=`
    pub fn list_icons(
        &self,
        q: Option<&str>,
        category: Option<&str>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<IconCatalogResponse, HubClientError> {
        let mut params: Vec<String> = Vec::new();
        if let Some(q_val) = q
            && !q_val.is_empty()
        {
            params.push(format!("q={}", percent_encode_query(q_val)));
        }
        if let Some(cat_val) = category
            && !cat_val.is_empty()
        {
            params.push(format!("category={}", percent_encode_query(cat_val)));
        }
        if let Some(lim) = limit {
            params.push(format!("limit={lim}"));
        }
        if let Some(off) = offset {
            params.push(format!("offset={off}"));
        }
        let path = if params.is_empty() {
            "/api/v1/icons".to_owned()
        } else {
            format!("/api/v1/icons?{}", params.join("&"))
        };
        self.get_json(&path)
    }

    /// `GET /api/v1/icons/{name}.svg` — fetches raw SVG bytes authenticated with the Bearer token.
    pub fn fetch_icon_svg(&self, name: &str) -> Result<Vec<u8>, HubClientError> {
        let valid_name = validate_icon_name(name)?;
        let path = format!("/api/v1/icons/{valid_name}.svg");
        let auth = self.token.authorization_header();
        let mut response = self
            .agent
            .get(&self.endpoint(&path))
            .header("Authorization", auth.as_str())
            .header("Accept", "image/svg+xml, */*")
            .call()
            .map_err(|err| HubClientError::Transport(err.to_string()))?;

        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_ICON_SVG_BYTES)
            .read_to_vec()
            .map_err(|err| HubClientError::Transport(err.to_string()))?;

        if (200..300).contains(&status) {
            return Ok(bytes);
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

    /// `POST /api/v1/actions/test`
    ///
    /// Live-tests a single `ButtonAction` JSON payload against the active target (or simulates
    /// deck-local actions like `switch_tab`).
    pub fn test_action(
        &self,
        action: &serde_json::Value,
    ) -> Result<TestActionOutcome, HubClientError> {
        self.post_json("/api/v1/actions/test", &TestActionRequest { action })
    }

    /// `GET /api/v1/scripts`
    pub fn list_scripts(&self) -> Result<ScriptsListResponse, HubClientError> {
        self.get_json("/api/v1/scripts")
    }

    /// `GET /api/v1/scripts/{*path}`
    pub fn get_script(&self, path: &str) -> Result<ScriptContentResponse, HubClientError> {
        let encoded = encode_script_api_path(path)?;
        self.get_json(&encoded)
    }

    /// `PUT /api/v1/scripts/{*path}`
    ///
    /// Saves UTF-8 Lua content and transactionally hot-reloads affected scripts. Returns
    /// [`PutScriptOutcome::ReloadFailed`] cleanly on HTTP `422` (`lua_reload_failed`).
    pub fn put_script(
        &self,
        path: &str,
        content: &str,
    ) -> Result<PutScriptOutcome, HubClientError> {
        let encoded = encode_script_api_path(path)?;
        let auth = self.token.authorization_header();
        let payload = serde_json::to_vec(&PutScriptRequest { content })?;
        let mut response = self
            .agent
            .put(&self.endpoint(&encoded))
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .send(payload.as_slice())
            .map_err(|err| HubClientError::Transport(err.to_string()))?;

        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BODY_BYTES)
            .read_to_vec()
            .map_err(|err| HubClientError::Transport(err.to_string()))?;

        if (200..300).contains(&status) {
            let saved: PutScriptSavedResponse = serde_json::from_slice(&bytes)?;
            return Ok(PutScriptOutcome::Saved(saved));
        }
        if status == 422
            && let Ok(parsed) = serde_json::from_slice::<LuaReloadFailedBody>(&bytes)
            && (parsed.error.is_empty() || parsed.error == "lua_reload_failed")
        {
            return Ok(PutScriptOutcome::ReloadFailed {
                message: parsed.message,
                line: parsed.line,
                saved: parsed.saved,
                previous_generation_kept: parsed.previous_generation_kept,
            });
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

    /// `DELETE /api/v1/scripts/{*path}` (sends `Content-Type: application/json`).
    pub fn delete_script(&self, path: &str) -> Result<DeleteScriptOutcome, HubClientError> {
        let encoded = encode_script_api_path(path)?;
        self.delete_json(&encoded)
    }

    /// `POST /api/v1/scripts/reload`
    pub fn reload_scripts(&self) -> Result<ScriptsListResponse, HubClientError> {
        self.post_json("/api/v1/scripts/reload", &serde_json::json!({}))
    }

    /// `POST /api/v1/icons/render`
    #[allow(dead_code)]
    pub fn render_icon(
        &self,
        req: &IconRenderRequest,
    ) -> Result<serde_json::Value, HubClientError> {
        let _ = validate_icon_name(&req.name)?;
        self.post_json("/api/v1/icons/render", req)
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
        let payload = Zeroizing::new(serde_json::to_vec(body)?);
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

    fn delete_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, HubClientError> {
        let auth = self.token.authorization_header();
        let response = self
            .agent
            .delete(&self.endpoint(path))
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .call()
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

/// Percent-encode a query parameter value strictly (RFC 3986 unreserved bytes pass through).
fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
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
            "openplaten_token_bom_test_{}.txt",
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
            "cert_pem": "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n",
            "suggested_wss_urls": ["wss://192.168.1.42:4171/ws/deck", "wss://10.0.0.5:4171/ws/deck"]
        }"#;
        let pairing: HubPairingInfo =
            serde_json::from_str(pairing_json).expect("deserialize pairing");
        assert_eq!(pairing.wss_port, Some(4171));
        assert_eq!(pairing.cert_sha256_hex.as_deref().map(str::len), Some(64));
        assert_eq!(
            pairing.suggested_wss_urls,
            vec![
                "wss://192.168.1.42:4171/ws/deck".to_owned(),
                "wss://10.0.0.5:4171/ws/deck".to_owned()
            ]
        );

        // Older Hub responses omitting suggested_wss_urls still deserialize cleanly via #[serde(default)]
        let legacy_pairing: HubPairingInfo = serde_json::from_str(
            r#"{"wss_port": 4171, "cert_sha256_hex": null, "cert_pem": null}"#,
        )
        .expect("deserialize legacy pairing");
        assert_eq!(legacy_pairing.suggested_wss_urls, Vec::<String>::new());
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
            theme: None,
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                target_id: None,
                cols: 5,
                rows: 4,
                widgets: Vec::new(),
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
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

    #[test]
    fn composite_node_and_meta_widget_template_serde_roundtrips_verbatim() {
        let raw_json = r#"{
            "id": "media_player",
            "name": "Media Player",
            "description": "Now Playing card",
            "default_col_span": 2,
            "default_row_span": 2,
            "bg_rgb": 988970,
            "fg_rgb": 16317180,
            "nodes": [
                { "kind": "col", "gap_px": 8, "pad_px": 10 },
                { "kind": "row", "parent_idx": 0, "gap_px": 10, "grow": 1 },
                { "kind": "image", "parent_idx": 1, "id": "media_art", "w_px": 96, "h_px": 96, "bg_rgb": 1976635 },
                { "kind": "label", "parent_idx": 1, "id": "media_title", "text": "Nothing Playing", "font_size": 20, "fg_rgb": 16317180 },
                { "kind": "bar", "parent_idx": 0, "id": "media_prog", "h_px": 8, "value": 300, "min_value": 0, "max_value": 1000 },
                { "kind": "slider", "parent_idx": 0, "id": "slider_master", "vertical": true, "grow": 1, "value": 500, "min_value": 0, "max_value": 1000 },
                { "kind": "button", "parent_idx": 0, "id": "btn_play", "text": "Play", "grow": 2 },
                { "kind": "spacer", "parent_idx": 0, "grow": 1 }
            ],
            "default_actions": {
                "btn_play": { "action": "agent", "type": "media", "data": "play_pause" }
            },
            "source": "builtin",
            "lua_code": "-- sample"
        }"#;

        let tpl: MetaWidgetTemplate =
            serde_json::from_str(raw_json).expect("deserialize MetaWidgetTemplate");
        assert_eq!(tpl.id, "media_player");
        assert_eq!(tpl.source, MetaWidgetSource::Builtin);
        assert_eq!(tpl.nodes.len(), 8);
        assert_eq!(tpl.nodes[0].kind, CompositeNodeKind::Col);
        assert_eq!(tpl.nodes[0].parent_idx, None);
        assert_eq!(tpl.nodes[5].vertical, Some(true));
        assert_eq!(
            summarize_action(tpl.default_actions.get("btn_play")),
            "Agent Media: play_pause"
        );

        let reserialized = serde_json::to_string(&tpl).expect("serialize template");
        let reparsed: MetaWidgetTemplate =
            serde_json::from_str(&reserialized).expect("reparse template");
        assert_eq!(tpl, reparsed);

        // Composite WidgetDef with optional nodes and template_id
        let widget_json = r#"{
            "id": "mw_media",
            "kind": "composite",
            "label": "Media Player",
            "row": 0,
            "col": 0,
            "row_span": 2,
            "col_span": 2,
            "nodes": [
                { "kind": "col", "pad_px": 8 },
                { "kind": "label", "parent_idx": 0, "text": "Hi" }
            ],
            "template_id": "media_player"
        }"#;
        let widget: WidgetDef =
            serde_json::from_str(widget_json).expect("deserialize composite widget");
        assert_eq!(widget.kind, WidgetKind::Composite);
        assert_eq!(widget.nodes.len(), 2);
        assert_eq!(widget.template_id.as_deref(), Some("media_player"));
    }

    #[test]
    fn validate_meta_widget_id_enforces_strict_ascii_bounds() {
        assert!(validate_meta_widget_id("media_player").is_ok());
        assert!(validate_meta_widget_id("custom-card_01").is_ok());
        assert!(validate_meta_widget_id(&"a".repeat(MAX_WIDGET_ID_LEN)).is_ok());

        assert!(validate_meta_widget_id("").is_err());
        assert!(validate_meta_widget_id(&"a".repeat(MAX_WIDGET_ID_LEN + 1)).is_err());
        assert!(validate_meta_widget_id("../escape").is_err());
        assert!(validate_meta_widget_id("a/b").is_err());
        assert!(validate_meta_widget_id("bad id").is_err());
        assert!(validate_meta_widget_id("bad?x=1").is_err());
        assert!(validate_meta_widget_id("bad\0id").is_err());
    }

    #[test]
    fn meta_widgets_list_put_delete_send_auth_and_json_content_type() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let sample_tpl = MetaWidgetTemplate {
            id: "custom_deck_1".to_owned(),
            name: "Custom Deck".to_owned(),
            description: "My strip".to_owned(),
            default_col_span: 2,
            default_row_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00F8_FAFC),
            nodes: vec![
                CompositeNode {
                    gap_px: Some(6),
                    pad_px: Some(8),
                    ..CompositeNode::new(CompositeNodeKind::Row, None)
                },
                CompositeNode {
                    id: Some("btn_go".to_owned()),
                    text: Some("Go".to_owned()),
                    grow: Some(1),
                    ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
                },
            ],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::User,
            has_builtin_default: false,
            lua_code: None,
            revision: 0,
            extra: BTreeMap::new(),
        };
        let list_body = serde_json::to_string(&MetaWidgetsListResponse {
            templates: vec![sample_tpl.clone()],
        })
        .expect("serialize list");
        let put_body = serde_json::to_string(&MetaWidgetUpsertResponse {
            template: sample_tpl.clone(),
        })
        .expect("serialize put");
        let del_body = serde_json::to_string(&MetaWidgetDeleteResponse {
            deleted: true,
            reset_to_default: false,
            id: "custom_deck_1".to_owned(),
            template: None,
        })
        .expect("serialize delete");

        let server = thread::spawn(move || {
            let cases = [
                ("GET /api/v1/meta-widgets ", false, list_body),
                ("PUT /api/v1/meta-widgets/custom_deck_1 ", true, put_body),
                ("DELETE /api/v1/meta-widgets/custom_deck_1 ", true, del_body),
            ];
            for (prefix, require_json_ct, body) in cases {
                let (mut stream, _) = listener.accept().expect("accept request");
                let req = read_full_http_request(&mut stream);
                let lower = req.to_ascii_lowercase();
                assert!(req.starts_with(prefix), "expected `{prefix}`, got `{req}`");
                assert!(
                    lower.contains("authorization: bearer mw-tok"),
                    "missing auth header: {req}"
                );
                if require_json_ct {
                    assert!(
                        lower.contains("content-type: application/json"),
                        "missing Content-Type: application/json on mutation: {req}"
                    );
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).expect("write response");
                let _ = stream.flush();
            }
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("mw-tok".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let list = client.list_meta_widgets().expect("list meta widgets");
        assert_eq!(list.templates.len(), 1);
        assert_eq!(list.templates[0].id, "custom_deck_1");

        let upserted = client
            .put_meta_widget("custom_deck_1", &sample_tpl)
            .expect("put meta widget");
        assert_eq!(upserted.template.name, "Custom Deck");

        let deleted = client
            .delete_meta_widget("custom_deck_1")
            .expect("delete meta widget");
        assert!(deleted.deleted);
        assert_eq!(deleted.id, "custom_deck_1");

        // Invalid template id rejected client-side before sending HTTP
        assert!(client.put_meta_widget("../bad", &sample_tpl).is_err());
        assert!(client.delete_meta_widget("bad/id").is_err());

        server.join().expect("server thread");
    }

    #[test]
    fn generate_lua_preview_matches_hub_define_widget_format() {
        let tpl = MetaWidgetTemplate {
            id: "quick_card".to_owned(),
            name: "Quick \"Card\"".to_owned(),
            description: "Compact control".to_owned(),
            default_col_span: 2,
            default_row_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00F8_FAFC),
            nodes: vec![
                CompositeNode {
                    gap_px: Some(8),
                    pad_px: Some(10),
                    ..CompositeNode::new(CompositeNodeKind::Col, None)
                },
                CompositeNode {
                    id: Some("lbl_title".to_owned()),
                    text: Some("Hello\nWorld".to_owned()),
                    font_size: Some(20),
                    fg_rgb: Some(0x0038_BDF8),
                    ..CompositeNode::new(CompositeNodeKind::Label, Some(0))
                },
                CompositeNode {
                    gap_px: Some(6),
                    ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
                },
                CompositeNode {
                    id: Some("btn_a".to_owned()),
                    text: Some("Go".to_owned()),
                    grow: Some(1),
                    bg_rgb: Some(0x0025_63EB),
                    ..CompositeNode::new(CompositeNodeKind::Button, Some(2))
                },
            ],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::User,
            has_builtin_default: false,
            lua_code: None,
            revision: 0,
            extra: BTreeMap::new(),
        };

        let lua = generate_lua_preview(&tpl);
        let expected = concat!(
            "-- openplaten meta-widget: Quick \"Card\"\n",
            "deck:define_widget(\"quick_card\", {\n",
            "  name = \"Quick \\\"Card\\\"\",\n",
            "  description = \"Compact control\",\n",
            "  col_span = 2,\n",
            "  row_span = 1,\n",
            "  bg_rgb = 0x0F172A,\n",
            "  fg_rgb = 0xF8FAFC,\n",
            "}, function(props)\n",
            "  return ui.col({ gap_px = 8, pad_px = 10 }, {\n",
            "    ui.label({ id = \"lbl_title\", text = \"Hello\\nWorld\", font_size = 20, fg_rgb = 0x38BDF8 }),\n",
            "    ui.row({ gap_px = 6 }, {\n",
            "      ui.button({ id = \"btn_a\", text = \"Go\", grow = 1, bg_rgb = 0x2563EB }),\n",
            "    }),\n",
            "  })\n",
            "end)\n",
        );
        assert_eq!(lua, expected);

        // Empty nodes fallback produces valid Lua return
        let mut empty_tpl = tpl;
        empty_tpl.nodes.clear();
        let empty_lua = generate_lua_preview(&empty_tpl);
        assert!(empty_lua.contains("  return ui.col({})\n"));

        // Control chars / newlines in tpl.name cannot break out of Lua header comment
        empty_tpl.name = "Evil\nos.execute('pwn')\r\n\t\x00".to_owned();
        let safe_lua = generate_lua_preview(&empty_tpl);
        let first_line = safe_lua.lines().next().expect("header comment line");
        assert_eq!(
            first_line,
            "-- openplaten meta-widget: Evilos.execute('pwn')"
        );
        let second_line = safe_lua.lines().nth(1).expect("define_widget line");
        assert!(second_line.starts_with("deck:define_widget("));
    }

    #[test]
    fn provision_net_request_redacts_password_in_debug_and_validates_bounds() {
        let req = ProvisionNetRequest {
            wifi_ssid: Some("StudioNet".to_owned()),
            wifi_pass: Some("super-secret-passphrase-99".to_owned()),
            hub_wss_url: Some("wss://192.168.1.50:4171/ws/deck".to_owned()),
        };
        let dbg = format!("{req:?}");
        assert!(dbg.contains("StudioNet"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("super-secret-passphrase-99"));
        assert!(validate_provision_net_request(&req).is_ok());

        // Open Wi-Fi (0-byte password) is valid
        let open_net = ProvisionNetRequest {
            wifi_ssid: Some("GuestWiFi".to_owned()),
            wifi_pass: Some(String::new()),
            hub_wss_url: None,
        };
        assert!(validate_provision_net_request(&open_net).is_ok());

        // Boundary lengths (32-byte SSID, 64-byte pass, 192-byte URL)
        let exact_max = ProvisionNetRequest {
            wifi_ssid: Some("s".repeat(MAX_WIFI_SSID_LEN)),
            wifi_pass: Some("p".repeat(MAX_WIFI_PASS_LEN)),
            hub_wss_url: Some(format!("wss://h/{}", "a".repeat(MAX_HUB_WSS_URL_LEN - 8))),
        };
        assert_eq!(
            exact_max.hub_wss_url.as_ref().map(String::len),
            Some(MAX_HUB_WSS_URL_LEN)
        );
        assert!(validate_provision_net_request(&exact_max).is_ok());

        // Invalid cases
        let invalid_cases = [
            ProvisionNetRequest {
                wifi_ssid: None,
                wifi_pass: Some("orphan".to_owned()),
                hub_wss_url: None,
            },
            ProvisionNetRequest {
                wifi_ssid: Some(String::new()),
                wifi_pass: None,
                hub_wss_url: None,
            },
            ProvisionNetRequest {
                wifi_ssid: Some("s".repeat(MAX_WIFI_SSID_LEN + 1)),
                wifi_pass: None,
                hub_wss_url: None,
            },
            ProvisionNetRequest {
                wifi_ssid: Some("bad\0ssid".to_owned()),
                wifi_pass: None,
                hub_wss_url: None,
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: Some("p".repeat(MAX_WIFI_PASS_LEN + 1)),
                hub_wss_url: None,
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: Some("bad\0pass".to_owned()),
                hub_wss_url: None,
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: None,
                hub_wss_url: Some("ws://192.168.1.10:4171/ws/deck".to_owned()),
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: None,
                hub_wss_url: Some("wss://:4171/ws/deck".to_owned()),
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: None,
                hub_wss_url: Some("wss://user@192.168.1.10:4171/ws/deck".to_owned()),
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: None,
                hub_wss_url: Some("wss://192.168.1.10:4171/ws/deck#frag".to_owned()),
            },
            ProvisionNetRequest {
                wifi_ssid: Some("OkNet".to_owned()),
                wifi_pass: None,
                hub_wss_url: Some(format!("wss://h/{}", "a".repeat(MAX_HUB_WSS_URL_LEN - 7))),
            },
        ];
        for case in &invalid_cases {
            assert!(
                validate_provision_net_request(case).is_err(),
                "expected invalid request: {case:?}"
            );
        }
    }

    fn write_mock_json_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).expect("write response");
        let _ = stream.flush();
    }

    #[test]
    fn provision_net_sends_auth_json_body_and_handles_success_errors_and_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            // 1. Happy path 200 OK
            let (mut stream, _) = listener.accept().expect("accept provision_net ok");
            let req = read_full_http_request(&mut stream);
            let lower = req.to_ascii_lowercase();
            assert!(
                req.starts_with("POST /api/v1/devices/desk-1/provision-net HTTP/1.1"),
                "unexpected request line: {req}"
            );
            assert!(
                lower.contains("authorization: bearer prov-tok-77"),
                "missing bearer auth: {req}"
            );
            assert!(
                lower.contains("content-type: application/json"),
                "missing JSON content-type: {req}"
            );
            let (_, body_raw) = req.split_once("\r\n\r\n").expect("split headers/body");
            let parsed: ProvisionNetRequest =
                serde_json::from_str(body_raw).expect("parse provision body");
            assert_eq!(parsed.wifi_ssid.as_deref(), Some("LabWiFi"));
            assert_eq!(parsed.wifi_pass.as_deref(), Some("hunter2"));
            assert_eq!(
                parsed.hub_wss_url.as_deref(),
                Some("wss://192.168.0.121:4171/ws/deck")
            );
            write_mock_json_response(
                &mut stream,
                "200 OK",
                r#"{"ok":true,"wifi_configured":true,"wss_configured":true,"hub_wss_url":"wss://192.168.0.121:4171/ws/deck","wifi_ip":"192.168.0.188","err":null}"#,
            );

            // 2. 409 Conflict (usb_required)
            let (mut stream, _) = listener.accept().expect("accept provision_net 409");
            let _req = read_full_http_request(&mut stream);
            write_mock_json_response(
                &mut stream,
                "409 Conflict",
                r#"{"error":"usb_required","message":"Wi-Fi & WSS provisioning requires an active USB connection"}"#,
            );

            // 3. 302 Redirect must NOT be followed
            let (mut stream, _) = listener.accept().expect("accept provision_net 302");
            let _req = read_full_http_request(&mut stream);
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://evil.example/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).expect("write 302 resp");
            let _ = stream.flush();
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("prov-tok-77".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let req = ProvisionNetRequest {
            wifi_ssid: Some("LabWiFi".to_owned()),
            wifi_pass: Some("hunter2".to_owned()),
            hub_wss_url: Some("wss://192.168.0.121:4171/ws/deck".to_owned()),
        };

        let ok_resp = client
            .provision_net("desk-1", &req)
            .expect("provision_net ok");
        assert!(ok_resp.ok);
        assert!(ok_resp.wifi_configured);
        assert!(ok_resp.wss_configured);
        assert_eq!(
            ok_resp.hub_wss_url.as_deref(),
            Some("wss://192.168.0.121:4171/ws/deck")
        );
        assert_eq!(ok_resp.wifi_ip.as_deref(), Some("192.168.0.188"));
        assert!(ok_resp.err.is_none());

        let conflict = client
            .provision_net("desk-1", &req)
            .expect_err("expected 409 error");
        assert!(matches!(
            conflict,
            HubClientError::ApiError {
                status: 409,
                ref code,
                ..
            } if code == "usb_required"
        ));

        let redir = client
            .provision_net("desk-1", &req)
            .expect_err("302 must not be followed");
        assert!(matches!(
            redir,
            HubClientError::ApiError { status: 302, .. }
        ));

        // Path traversal rejected client-side before sending HTTP
        assert!(matches!(
            client.provision_net("../bad", &req),
            Err(HubClientError::InvalidDeviceId(_))
        ));

        server.join().expect("server thread");
    }

    #[test]
    fn icon_spec_deserializes_string_shorthand_and_object_and_serializes_object() {
        let plain: IconSpec = serde_json::from_str(r#""play""#).expect("shorthand play");
        assert_eq!(plain.name, "play");
        assert_eq!(plain.color_rgb, None);
        assert_eq!(plain.size_px, None);
        assert_eq!(plain.stroke_width_x10, None);

        let prefixed: IconSpec =
            serde_json::from_str(r#""lucide:volume-2""#).expect("shorthand lucide:volume-2");
        assert_eq!(prefixed.name, "volume-2");

        let obj_json = r#"{
            "name": "lucide:Pause",
            "color_rgb": 3718648,
            "size_px": 28,
            "stroke_width_x10": 25
        }"#;
        let obj: IconSpec = serde_json::from_str(obj_json).expect("object icon spec");
        assert_eq!(obj.name, "pause");
        assert_eq!(obj.color_rgb, Some(0x0038_BDF8));
        assert_eq!(obj.size_px, Some(28));
        assert_eq!(obj.stroke_width_x10, Some(25));

        // Serializes as object omitting None fields
        let ser_plain = serde_json::to_value(&plain).expect("serialize plain");
        assert_eq!(ser_plain, serde_json::json!({ "name": "play" }));

        let ser_obj = serde_json::to_value(&obj).expect("serialize obj");
        assert_eq!(
            ser_obj,
            serde_json::json!({
                "name": "pause",
                "color_rgb": 3_718_648,
                "size_px": 28,
                "stroke_width_x10": 25
            })
        );

        // Empty icon names rejected
        assert!(serde_json::from_str::<IconSpec>(r#""""#).is_err());
        assert!(serde_json::from_str::<IconSpec>(r#""lucide:""#).is_err());
        assert!(serde_json::from_str::<IconSpec>(r#"{"name": "   "}"#).is_err());

        // Path traversal rejected by validate_icon_name
        assert!(validate_icon_name("play").is_ok());
        assert!(validate_icon_name("lucide:volume-x").is_ok());
        assert!(validate_icon_name("../secret").is_err());
        assert!(validate_icon_name("a/b").is_err());
        assert!(validate_icon_name("bad name").is_err());
    }

    #[test]
    fn widget_def_and_composite_node_roundtrip_state_icons_and_styles() {
        let widget_json = r#"{
            "id": "btn_mute",
            "kind": "button",
            "label": "Mute",
            "row": 0,
            "col": 1,
            "row_span": 1,
            "col_span": 1,
            "icon": "lucide:volume-2",
            "active_icon": { "name": "volume-x", "color_rgb": 15680580, "size_px": 32, "stroke_width_x10": 25 },
            "active_label": "Muted",
            "active_bg_rgb": 10033947,
            "active_fg_rgb": 16317180
        }"#;
        let w: WidgetDef = serde_json::from_str(widget_json).expect("widget with state styles");
        assert_eq!(w.icon.as_ref().map(|i| i.name.as_str()), Some("volume-2"));
        assert_eq!(
            w.active_icon.as_ref().map(|i| i.name.as_str()),
            Some("volume-x")
        );
        assert_eq!(w.active_label.as_deref(), Some("Muted"));
        assert_eq!(w.active_bg_rgb, Some(0x0099_1B1B));
        assert_eq!(w.active_fg_rgb, Some(0x00F8_FAFC));

        let reser = serde_json::to_string(&w).expect("serialize widget");
        let reparsed: WidgetDef = serde_json::from_str(&reser).expect("reparse widget");
        assert_eq!(w, reparsed);

        let node_json = r#"{
            "kind": "button",
            "parent_idx": 0,
            "id": "btn_rec",
            "text": "Rec",
            "icon": "circle",
            "active_icon": { "name": "square", "size_px": 24 },
            "active_label": "Stop",
            "active_bg_rgb": 15680580,
            "active_fg_rgb": 16317180
        }"#;
        let n: CompositeNode = serde_json::from_str(node_json).expect("node with state styles");
        assert_eq!(n.icon.as_ref().map(|i| i.name.as_str()), Some("circle"));
        assert_eq!(
            n.active_icon.as_ref().map(|i| i.name.as_str()),
            Some("square")
        );
        assert_eq!(n.active_label.as_deref(), Some("Stop"));
        assert_eq!(n.active_bg_rgb, Some(0x00EF_4444));
        assert_eq!(n.active_fg_rgb, Some(0x00F8_FAFC));
    }

    #[test]
    fn icons_list_and_svg_fetch_send_bearer_auth_and_validate_names() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            // 1. GET /api/v1/icons?q=vol&category=audio&limit=50&offset=0
            let (mut stream, _) = listener.accept().expect("accept list_icons");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with(
                    "GET /api/v1/icons?q=vol&category=audio&limit=50&offset=0 HTTP/1.1"
                ),
                "unexpected request: {req}"
            );
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer icon-tok"),
                "missing auth header"
            );
            let body = r#"{"version":"0.460.0","total":1,"categories":["audio"],"items":[{"name":"volume-2","tags":["sound","speaker"],"categories":["audio"]}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).expect("write list resp");
            let _ = stream.flush();

            // 2. GET /api/v1/icons/volume-2.svg
            let (mut stream, _) = listener.accept().expect("accept fetch_icon_svg");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("GET /api/v1/icons/volume-2.svg HTTP/1.1"),
                "unexpected svg request: {req}"
            );
            let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/></svg>"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                svg.len(),
                svg
            );
            stream.write_all(resp.as_bytes()).expect("write svg resp");
            let _ = stream.flush();
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("icon-tok".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let catalog = client
            .list_icons(Some("vol"), Some("audio"), Some(50), Some(0))
            .expect("list_icons");
        assert_eq!(catalog.total, 1);
        assert_eq!(catalog.items[0].name, "volume-2");

        let svg_bytes = client.fetch_icon_svg("lucide:volume-2").expect("fetch svg");
        assert!(svg_bytes.starts_with(b"<svg"));

        assert!(client.fetch_icon_svg("../bad").is_err());

        server.join().expect("server thread");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn serde_flatten_preserves_unknown_future_fields_across_all_schema_types() {
        let raw_scene = r#"{
            "revision": 9,
            "name": "Future Scene",
            "active_tab": "main",
            "theme": "nord",
            "future_scene_flag": true,
            "tabs": [{
                "id": "main",
                "title": "Main",
                "scope": "global",
                "cols": 6,
                "rows": 4,
                "future_tab_meta": "keep-me",
                "widgets": [{
                    "id": "w_comp",
                    "kind": "composite",
                    "label": "Card",
                    "row": 0,
                    "col": 0,
                    "row_span": 2,
                    "col_span": 2,
                    "bind": "media.card",
                    "radius_px": 14,
                    "border_px": 2,
                    "border_rgb": 3718648,
                    "template_id": "media_player",
                    "template_revision": 4,
                    "template_node_ids": { "btn_play": "btn_play_2" },
                    "future_widget_ext": { "nested": 42 },
                    "nodes": [{
                        "kind": "col",
                        "align_main": "space_between",
                        "align_cross": "stretch",
                        "pad_x_px": 12,
                        "pad_y_px": 8,
                        "radius_px": 12,
                        "border_px": 1,
                        "border_rgb": 2240583,
                        "future_node_ext": "stay"
                    }, {
                        "kind": "label",
                        "parent_idx": 0,
                        "id": "lbl_song",
                        "bind": "media.title",
                        "text_align": "center",
                        "scroll_text": true,
                        "max_lines": 2,
                        "icon_pos": "top",
                        "square": false,
                        "image_fit": "contain"
                    }]
                }]
            }],
            "actions": {}
        }"#;

        let parsed: SceneDocument = serde_json::from_str(raw_scene).expect("parse future scene");
        assert_eq!(parsed.theme.as_deref(), Some("nord"));
        assert_eq!(
            parsed.extra.get("future_scene_flag"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            parsed.tabs[0].extra.get("future_tab_meta"),
            Some(&serde_json::json!("keep-me"))
        );
        let w = &parsed.tabs[0].widgets[0];
        assert_eq!(w.bind.as_deref(), Some("media.card"));
        assert_eq!(w.radius_px, Some(14));
        assert_eq!(w.border_px, Some(2));
        assert_eq!(w.border_rgb, Some(0x0038_BDF8));
        assert_eq!(w.template_revision, Some(4));
        assert_eq!(
            w.template_node_ids.get("btn_play").map(String::as_str),
            Some("btn_play_2")
        );
        assert_eq!(
            w.extra.get("future_widget_ext"),
            Some(&serde_json::json!({ "nested": 42 }))
        );
        assert_eq!(w.nodes[0].align_main.as_deref(), Some("space_between"));
        assert_eq!(w.nodes[0].align_cross.as_deref(), Some("stretch"));
        assert_eq!(w.nodes[0].pad_x_px, Some(12));
        assert_eq!(w.nodes[0].pad_y_px, Some(8));
        assert_eq!(
            w.nodes[0].extra.get("future_node_ext"),
            Some(&serde_json::json!("stay"))
        );
        assert_eq!(w.nodes[1].bind.as_deref(), Some("media.title"));
        assert_eq!(w.nodes[1].text_align.as_deref(), Some("center"));
        assert_eq!(w.nodes[1].scroll_text, Some(true));
        assert_eq!(w.nodes[1].max_lines, Some(2));
        assert_eq!(w.nodes[1].icon_pos.as_deref(), Some("top"));
        assert_eq!(w.nodes[1].image_fit.as_deref(), Some("contain"));

        // Re-serialize and verify every unknown field survived intact
        let reserialized = serde_json::to_value(&parsed).expect("serialize scene");
        assert_eq!(reserialized["future_scene_flag"], serde_json::json!(true));
        assert_eq!(
            reserialized["tabs"][0]["future_tab_meta"],
            serde_json::json!("keep-me")
        );
        assert_eq!(
            reserialized["tabs"][0]["widgets"][0]["future_widget_ext"]["nested"],
            serde_json::json!(42)
        );
        assert_eq!(
            reserialized["tabs"][0]["widgets"][0]["nodes"][0]["future_node_ext"],
            serde_json::json!("stay")
        );

        // MetaWidgetTemplate revision + extra roundtrip
        let raw_tpl = r#"{
            "id": "custom_t",
            "name": "Custom",
            "default_col_span": 2,
            "default_row_span": 2,
            "revision": 7,
            "future_tpl_key": "preserve",
            "nodes": [{ "kind": "col" }]
        }"#;
        let tpl: MetaWidgetTemplate = serde_json::from_str(raw_tpl).expect("parse future tpl");
        assert_eq!(tpl.revision, 7);
        assert_eq!(
            tpl.extra.get("future_tpl_key"),
            Some(&serde_json::json!("preserve"))
        );
        let tpl_val = serde_json::to_value(&tpl).expect("serialize tpl");
        assert_eq!(tpl_val["future_tpl_key"], serde_json::json!("preserve"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn live_state_and_sync_instances_endpoints_work_with_auth_and_validation() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = thread::spawn(move || {
            // 1. GET /api/v1/live-state
            let (mut stream, _) = listener.accept().expect("accept live-state");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("GET /api/v1/live-state HTTP/1.1"),
                "unexpected req: {req}"
            );
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer live-tok"),
                "missing auth"
            );
            write_mock_json_response(
                &mut stream,
                "200 OK",
                r#"{
                    "clock_time": "14:25",
                    "clock_date": "Fri, Dec 25",
                    "cpu_pct": 27.5,
                    "ram_pct": 61,
                    "ram_used_gb": 19.6,
                    "volume_pct": 72,
                    "muted": false,
                    "active_target": "local",
                    "media": {
                        "title": "Midnight City",
                        "artist": "M83",
                        "album": "Hurry Up",
                        "is_playing": true,
                        "progress_permille": 420,
                        "position_ms": 98000,
                        "duration_ms": 243000,
                        "art_hash16_hex": "0123456789abcdef0123456789abcdef"
                    }
                }"#,
            );

            // 2. GET /api/v1/live-state with explicit JSON nulls
            let (mut stream, _) = listener.accept().expect("accept live-state nulls");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("GET /api/v1/live-state HTTP/1.1"),
                "unexpected req: {req}"
            );
            write_mock_json_response(
                &mut stream,
                "200 OK",
                r#"{
                    "clock_time": "14:26",
                    "clock_date": "Fri, Dec 25",
                    "cpu_pct": null,
                    "ram_pct": null,
                    "ram_used_gb": null,
                    "volume_pct": null,
                    "muted": null,
                    "active_target": null,
                    "media": {
                        "title": "",
                        "artist": "",
                        "album": "",
                        "is_playing": false,
                        "progress_permille": 0,
                        "position_ms": null,
                        "duration_ms": null,
                        "art_hash16_hex": null
                    }
                }"#,
            );

            // 3. POST /api/v1/meta-widgets/media_player/sync-instances
            let (mut stream, _) = listener.accept().expect("accept sync-instances");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("POST /api/v1/meta-widgets/media_player/sync-instances HTTP/1.1"),
                "unexpected req: {req}"
            );
            assert!(
                req.to_ascii_lowercase()
                    .contains("content-type: application/json"),
                "missing content-type"
            );
            write_mock_json_response(
                &mut stream,
                "200 OK",
                r#"{
                    "template_id": "media_player",
                    "template_revision": 4,
                    "updated_widget_ids": ["mw_media_player"],
                    "scene": {
                        "revision": 12,
                        "name": "Deck",
                        "active_tab": "main",
                        "tabs": [],
                        "actions": {}
                    }
                }"#,
            );
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("live-tok".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let live = client.live_state().expect("live_state");
        assert_eq!(live.clock_time, "14:25");
        assert_eq!(live.ram_pct, Some(61));
        assert_eq!(live.volume_pct, Some(72));
        assert_eq!(live.media.title.as_deref(), Some("Midnight City"));
        assert!(live.media.is_playing);
        assert_eq!(live.media.progress_permille, 420);
        assert_eq!(live.media.position_ms, Some(98_000));
        assert_eq!(live.media.duration_ms, Some(243_000));

        let live_nulls = client.live_state().expect("live_state nulls");
        assert_eq!(live_nulls.ram_pct, None);
        assert_eq!(live_nulls.media.position_ms, None);
        assert_eq!(live_nulls.media.duration_ms, None);

        let sync = client
            .sync_meta_widget_instances(
                "media_player",
                &SyncInstancesRequest {
                    widget_ids: None,
                    preserve_span: Some(true),
                    preserve_custom_actions: Some(true),
                },
            )
            .expect("sync instances");
        assert_eq!(sync.template_id, "media_player");
        assert_eq!(sync.template_revision, 4);
        assert_eq!(sync.updated_widget_ids, vec!["mw_media_player".to_owned()]);
        assert_eq!(sync.scene.revision, 12);

        // Path traversal rejected client-side
        assert!(
            client
                .sync_meta_widget_instances("../evil", &SyncInstancesRequest::default())
                .is_err()
        );

        server.join().expect("server thread");
    }

    #[test]
    fn eval_meta_widget_lua_parses_200_ok_and_400_syntax_error_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();

        let server = thread::spawn(move || {
            // 1. 200 OK valid Lua evaluation
            let (mut stream, _) = listener.accept().expect("accept eval ok");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("POST /api/v1/meta-widgets/eval-lua HTTP/1.1"),
                "unexpected req: {req}"
            );
            write_mock_json_response(
                &mut stream,
                "200 OK",
                r#"{
                    "ok": true,
                    "template": {
                        "id": "media_player",
                        "name": "Custom Media",
                        "description": "Edited via Lua",
                        "default_col_span": 2,
                        "default_row_span": 2,
                        "nodes": [{ "kind": "col" }],
                        "source": "user",
                        "has_builtin_default": true,
                        "revision": 3
                    },
                    "error": null
                }"#,
            );

            // 2. 400 Bad Request structured Lua syntax error
            let (mut stream, _) = listener.accept().expect("accept eval err");
            let _ = read_full_http_request(&mut stream);
            write_mock_json_response(
                &mut stream,
                "400 Bad Request",
                r#"{
                    "ok": false,
                    "template": null,
                    "error": "line 4: unexpected symbol near 'end'"
                }"#,
            );

            // 3. DELETE customized starter returning reset_to_default = true + factory template
            let (mut stream, _) = listener.accept().expect("accept delete reset");
            let req = read_full_http_request(&mut stream);
            assert!(
                req.starts_with("DELETE /api/v1/meta-widgets/media_player HTTP/1.1"),
                "unexpected req: {req}"
            );
            write_mock_json_response(
                &mut stream,
                "200 OK",
                r#"{
                    "deleted": true,
                    "reset_to_default": true,
                    "id": "media_player",
                    "template": {
                        "id": "media_player",
                        "name": "Media Player",
                        "description": "Factory starter",
                        "default_col_span": 2,
                        "default_row_span": 2,
                        "nodes": [{ "kind": "col" }],
                        "source": "builtin",
                        "has_builtin_default": true,
                        "revision": 1
                    }
                }"#,
            );
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("lua-tok".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let ok_resp = client
            .eval_meta_widget_lua(
                "deck:define_widget('media_player', {}, function() return ui.col({}) end)",
            )
            .expect("eval 200");
        assert!(ok_resp.ok);
        assert!(ok_resp.error.is_none());
        let tpl = ok_resp.template.expect("evaluated template");
        assert_eq!(tpl.id, "media_player");
        assert!(tpl.has_builtin_default);
        assert!(tpl.is_customized_starter());
        assert_eq!(tpl.status_badge_label(), "Customized");

        let err_resp = client
            .eval_meta_widget_lua("bad lua syntax end")
            .expect("eval 400 should parse cleanly without throwing HTTP ApiError");
        assert!(!err_resp.ok);
        assert!(err_resp.template.is_none());
        assert_eq!(
            err_resp.error.as_deref(),
            Some("line 4: unexpected symbol near 'end'")
        );

        let reset_resp = client
            .delete_meta_widget("media_player")
            .expect("delete reset");
        assert!(reset_resp.deleted);
        assert!(reset_resp.reset_to_default);
        let restored = reset_resp.template.expect("restored factory starter");
        assert!(restored.is_unmodified_starter());
        assert_eq!(restored.status_badge_label(), "Starter");

        server.join().expect("server thread");
    }

    #[test]
    fn tab_target_id_and_live_lua_bindings_roundtrip() {
        let tab_json = r#"{
            "id": "impulse_ops",
            "title": "Impulse",
            "scope": "target_bound",
            "target_id": "impulse",
            "cols": 5,
            "rows": 4,
            "widgets": []
        }"#;
        let tab: TabDef = serde_json::from_str(tab_json).expect("deser tab");
        assert_eq!(tab.scope, TabScope::TargetBound);
        assert_eq!(tab.target_id.as_deref(), Some("impulse"));
        let ser = serde_json::to_value(&tab).expect("ser tab");
        assert_eq!(ser["target_id"], serde_json::json!("impulse"));

        let live_json = r#"{
            "clock_time": "12:00",
            "clock_date": "Fri",
            "lua_bindings": {
                "lua:rex.waiting_label": {
                    "label": "1 waiting",
                    "sublabel": "2 working",
                    "active": true,
                    "value": 1
                },
                "lua:rex.waiting_active": {
                    "active": true
                }
            }
        }"#;
        let live: LiveStateSnapshot =
            serde_json::from_str(live_json).expect("deser live lua_bindings");
        assert_eq!(live.lua_bindings.len(), 2);
        let waiting = live
            .lua_bindings
            .get("lua:rex.waiting_label")
            .expect("waiting_label present");
        assert_eq!(waiting.label.as_deref(), Some("1 waiting"));
        assert_eq!(waiting.sublabel.as_deref(), Some("2 working"));
        assert_eq!(waiting.active, Some(true));
        assert_eq!(waiting.value, Some(1));
        let active_only = live
            .lua_bindings
            .get("lua:rex.waiting_active")
            .expect("waiting_active present");
        assert_eq!(active_only.label, None);
        assert_eq!(active_only.active, Some(true));

        let roundtripped: LiveStateSnapshot =
            serde_json::from_value(serde_json::to_value(&live).expect("ser live"))
                .expect("roundtrip live");
        assert_eq!(roundtripped.lua_bindings, live.lua_bindings);
    }

    #[test]
    fn pair_device_response_redacts_psk_in_debug() {
        let secret = "00112233445566778899aabbccddeeff0123456789abcdef0123456789abcdef";
        let resp = PairDeviceResponse {
            device_id: "openplaten-e8f60aa641e0".to_owned(),
            name: "OpenPlaten Deck".to_owned(),
            psk_hex: secret.to_owned(),
            already_paired: false,
        };
        let dbg = format!("{resp:?}");
        assert!(!dbg.contains(secret));
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains("openplaten-e8f60aa641e0"));
    }

    #[test]
    fn pair_device_posts_to_devices_pair_and_deserializes() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock hub");
        let port = listener.local_addr().expect("addr").port();
        let expected_psk = "00112233445566778899aabbccddeeff0123456789abcdef0123456789abcdef";

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req_text = read_full_http_request(&mut stream);
            assert!(
                req_text.starts_with("POST /api/v1/devices/pair HTTP/1.1"),
                "unexpected request line: {req_text}"
            );
            assert!(
                req_text.contains("\"device_id\":\"openplaten-e8f60aa641e0\""),
                "missing device_id in request: {req_text}"
            );
            assert!(
                req_text.contains("\"name\":\"OpenPlaten Deck\""),
                "missing name in request: {req_text}"
            );

            let body = format!(
                r#"{{"device_id":"openplaten-e8f60aa641e0","name":"OpenPlaten Deck","psk_hex":"{expected_psk}","already_paired":false}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).expect("write resp");
            let _ = stream.flush();
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("tok-pair".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let paired = client
            .pair_device("openplaten-e8f60aa641e0", Some("OpenPlaten Deck"), None)
            .expect("pair device");
        assert_eq!(paired.device_id, "openplaten-e8f60aa641e0");
        assert_eq!(paired.name, "OpenPlaten Deck");
        assert_eq!(paired.psk_hex, expected_psk);
        assert!(!paired.already_paired);

        server.join().expect("server thread");
    }

    #[test]
    fn encode_script_api_path_preserves_slashes_encodes_segments_and_rejects_traversal() {
        assert_eq!(
            encode_script_api_path("init.lua").expect("init.lua"),
            "/api/v1/scripts/init.lua"
        );
        assert_eq!(
            encode_script_api_path("components/my widget.lua").expect("space segment"),
            "/api/v1/scripts/components/my%20widget.lua"
        );
        assert_eq!(
            encode_script_api_path("lib/foo#bar.lua").expect("hash segment"),
            "/api/v1/scripts/lib/foo%23bar.lua"
        );
        for bad in [
            "",
            "/init.lua",
            "components/",
            "components//a.lua",
            "../secret.lua",
            "components/../init.lua",
            "./init.lua",
            "components\\a.lua",
            "bad\nname.lua",
        ] {
            assert!(
                encode_script_api_path(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn put_script_parses_422_lua_reload_failed_and_delete_sends_json_content_type() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock hub");
        let port = listener.local_addr().expect("addr").port();

        let server = thread::spawn(move || {
            // 1. PUT returning 422 lua_reload_failed
            let (mut s1, _) = listener.accept().expect("accept put");
            let req1 = read_full_http_request(&mut s1);
            assert!(req1.starts_with("PUT /api/v1/scripts/components/pomodoro.lua HTTP/1.1"));
            assert!(
                req1.to_ascii_lowercase()
                    .contains("content-type: application/json")
            );
            let body1 = r#"{"error":"lua_reload_failed","message":"unexpected symbol near ')'","line":14,"saved":true,"previous_generation_kept":true}"#;
            let resp1 = format!(
                "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body1.len(),
                body1
            );
            s1.write_all(resp1.as_bytes()).expect("write 422");

            // 2. DELETE verifying Content-Type: application/json
            let (mut s2, _) = listener.accept().expect("accept delete");
            let req2 = read_full_http_request(&mut s2);
            assert!(req2.starts_with("DELETE /api/v1/scripts/components/pomodoro.lua HTTP/1.1"));
            assert!(
                req2.to_ascii_lowercase()
                    .contains("content-type: application/json"),
                "DELETE missing json content-type: {req2}"
            );
            let body2 = r#"{"path":"components/pomodoro.lua","deleted":true,"reloaded_scripts":["init.lua"],"reload_errors":{}}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body2.len(),
                body2
            );
            s2.write_all(resp2.as_bytes()).expect("write delete ok");

            // 3. POST /api/v1/actions/test returning 422
            let (mut s3, _) = listener.accept().expect("accept test");
            let req3 = read_full_http_request(&mut s3);
            assert!(req3.starts_with("POST /api/v1/actions/test HTTP/1.1"));
            assert!(req3.contains(r#""action":{"action":"switch_tab""#));
            let body3 = r#"{"error":"action_test_failed","message":"no active target"}"#;
            let resp3 = format!(
                "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body3.len(),
                body3
            );
            s3.write_all(resp3.as_bytes()).expect("write test 422");
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("tok-scripts".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        let put_res = client
            .put_script("components/pomodoro.lua", "bad())")
            .expect("422 parsed cleanly");
        assert_eq!(
            put_res,
            PutScriptOutcome::ReloadFailed {
                message: "unexpected symbol near ')'".to_owned(),
                line: Some(14),
                saved: true,
                previous_generation_kept: true,
            }
        );

        let del_res = client
            .delete_script("components/pomodoro.lua")
            .expect("delete ok");
        assert!(del_res.deleted);
        assert_eq!(del_res.reloaded_scripts, vec!["init.lua".to_owned()]);
        assert!(del_res.reload_errors.is_empty());

        let test_err = client
            .test_action(&serde_json::json!({ "action": "switch_tab", "tab_id": "main" }))
            .expect_err("422 returns ApiError");
        match test_err {
            HubClientError::ApiError {
                status, message, ..
            } => {
                assert_eq!(status, 422);
                assert_eq!(message, "no active target");
            }
            other => panic!("expected ApiError 422, got {other:?}"),
        }

        server.join().expect("server thread");
    }

    #[test]
    fn profile_slug_sanitization_validation_and_uniqueness() {
        assert_eq!(sanitize_profile_slug("7B Studio"), "7b-studio");
        assert_eq!(sanitize_profile_slug("  ---Desk / Left!! "), "desk-left");
        assert_eq!(sanitize_profile_slug("studio_v2"), "studio_v2");
        assert_eq!(sanitize_profile_slug("!!!"), "");
        assert_eq!(sanitize_profile_slug("a".repeat(80).as_str()).len(), 48);

        assert!(validate_profile_id("default").is_ok());
        assert!(validate_profile_id("7b-studio").is_ok());
        assert!(validate_profile_id("desk_left_1").is_ok());
        assert!(validate_profile_id("").is_err());
        assert!(validate_profile_id("7B Studio").is_err());
        assert!(validate_profile_id("-leading").is_err());
        assert!(validate_profile_id("../etc").is_err());

        assert_eq!(unique_profile_slug("Default", ["default"]), "default-2");
        assert_eq!(
            unique_profile_slug("platen-7b", ["default", "platen-7b"]),
            "platen-7b-2"
        );
        assert_eq!(
            unique_profile_slug("platen-7b", ["default", "platen-7b", "platen-7b-2"]),
            "platen-7b-3"
        );
        assert_eq!(unique_profile_slug("!!!", ["default"]), "layout");
    }

    #[test]
    fn display_power_config_serde_and_bounds_validation() {
        let defaults = DeviceDisplayPowerConfig::default();
        assert_eq!(defaults.mode, DisplaySleepMode::Sleep);
        assert_eq!(defaults.brightness_pct, 100);
        assert_eq!(defaults.idle_dim_pct, 25);
        assert_eq!(defaults.dim_timeout_s, 30);
        assert_eq!(defaults.blank_timeout_s, 60);
        assert!(defaults.validate().is_ok());

        let dim_only: DeviceDisplayPowerConfig = serde_json::from_str(
            r#"{"mode":"dim_only","brightness_pct":80,"idle_dim_pct":15,"dim_timeout_s":60,"blank_timeout_s":300}"#,
        )
        .expect("deserialize dim_only");
        assert_eq!(dim_only.mode, DisplaySleepMode::DimOnly);
        assert_eq!(dim_only.brightness_pct, 80);
        assert!(dim_only.validate().is_ok());

        let always_on_json = serde_json::to_string(&DeviceDisplayPowerConfig {
            mode: DisplaySleepMode::AlwaysOn,
            ..defaults
        })
        .expect("serialize always_on");
        assert!(always_on_json.contains(r#""mode":"always_on""#));

        assert!(
            DeviceDisplayPowerConfig {
                brightness_pct: 9,
                ..defaults
            }
            .validate()
            .is_err()
        );
        assert!(
            DeviceDisplayPowerConfig {
                idle_dim_pct: 0,
                ..defaults
            }
            .validate()
            .is_err()
        );
        assert!(
            DeviceDisplayPowerConfig {
                dim_timeout_s: 4,
                ..defaults
            }
            .validate()
            .is_err()
        );
        assert!(
            DeviceDisplayPowerConfig {
                blank_timeout_s: 7201,
                ..defaults
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn profiles_and_device_power_client_endpoints_match_hub_contract() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock hub");
        let port = listener.local_addr().expect("addr").port();

        let server = thread::spawn(move || {
            let reply = |stream: &mut std::net::TcpStream, status: &str, body: &str| {
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).expect("write resp");
            };

            // 1. GET /api/v1/profiles
            let (mut s1, _) = listener.accept().expect("accept list");
            let req1 = read_full_http_request(&mut s1);
            assert!(req1.starts_with("GET /api/v1/profiles HTTP/1.1"));
            assert!(req1.contains("Bearer tok-prof"));
            reply(
                &mut s1,
                "200 OK",
                r#"{"profiles":[{"id":"default","name":"Default","revision":3,"screen_w":1024,"screen_h":600,"is_default":true,"assigned_devices":["platen-5b"]}]}"#,
            );

            // 2. POST /api/v1/profiles
            let (mut s2, _) = listener.accept().expect("accept create");
            let req2 = read_full_http_request(&mut s2);
            assert!(req2.starts_with("POST /api/v1/profiles HTTP/1.1"));
            assert!(req2.contains(r#""id":"7b-studio""#));
            assert!(req2.contains(r#""clone_from":"default""#));
            reply(
                &mut s2,
                "201 Created",
                r#"{"id":"7b-studio","name":"7B Studio","revision":1,"screen_w":1024,"screen_h":600,"is_default":false,"assigned_devices":[]}"#,
            );

            // 3. PUT /api/v1/devices/platen-7b/profile
            let (mut s3, _) = listener.accept().expect("accept assign");
            let req3 = read_full_http_request(&mut s3);
            assert!(req3.starts_with("PUT /api/v1/devices/platen-7b/profile HTTP/1.1"));
            assert!(req3.contains(r#""profile":"7b-studio""#));
            reply(
                &mut s3,
                "200 OK",
                r#"{"device_id":"platen-7b","scene_profile":"7b-studio"}"#,
            );

            // 4. PUT /api/v1/devices/platen-7b/display-power
            let (mut s4, _) = listener.accept().expect("accept power");
            let req4 = read_full_http_request(&mut s4);
            assert!(req4.starts_with("PUT /api/v1/devices/platen-7b/display-power HTTP/1.1"));
            assert!(req4.contains(r#""mode":"dim_only""#));
            assert!(req4.contains(r#""idle_dim_pct":20"#));
            reply(
                &mut s4,
                "200 OK",
                r#"{"device_id":"platen-7b","display_power":{"mode":"dim_only","brightness_pct":85,"idle_dim_pct":20,"dim_timeout_s":60,"blank_timeout_s":120},"pushed":true}"#,
            );

            // 5. DELETE /api/v1/profiles/7b-studio
            let (mut s5, _) = listener.accept().expect("accept delete");
            let req5 = read_full_http_request(&mut s5);
            assert!(req5.starts_with("DELETE /api/v1/profiles/7b-studio HTTP/1.1"));
            reply(
                &mut s5,
                "200 OK",
                r#"{"deleted":true,"id":"7b-studio","reassigned_devices":["platen-7b"]}"#,
            );
        });

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let token = BearerToken::from_raw("tok-prof".to_owned()).expect("token");
        let client = HubClient::new(url, token);

        // Client-side guards prevent creating/deleting default or invalid display power
        assert!(client.create_profile("default", None, None).is_err());
        assert!(client.delete_profile("default").is_err());
        assert!(
            client
                .set_device_display_power(
                    "platen-7b",
                    &DeviceDisplayPowerConfig {
                        brightness_pct: 5,
                        ..DeviceDisplayPowerConfig::default()
                    }
                )
                .is_err()
        );

        let list = client.list_profiles().expect("list profiles");
        assert_eq!(list.profiles.len(), 1);
        assert!(list.profiles[0].is_default);

        let created = client
            .create_profile("7b-studio", Some("7B Studio"), Some("default"))
            .expect("create profile");
        assert_eq!(created.id, "7b-studio");

        let assigned = client
            .set_device_profile("platen-7b", Some("7b-studio"))
            .expect("assign profile");
        assert_eq!(assigned.scene_profile, "7b-studio");

        let power = client
            .set_device_display_power(
                "platen-7b",
                &DeviceDisplayPowerConfig {
                    mode: DisplaySleepMode::DimOnly,
                    brightness_pct: 85,
                    idle_dim_pct: 20,
                    dim_timeout_s: 60,
                    blank_timeout_s: 120,
                },
            )
            .expect("set display power");
        assert!(power.pushed);
        assert_eq!(power.display_power.mode, DisplaySleepMode::DimOnly);

        let deleted = client.delete_profile("7b-studio").expect("delete profile");
        assert!(deleted.deleted);
        assert_eq!(deleted.reassigned_devices, vec!["platen-7b"]);

        server.join().expect("server thread");
    }
}
