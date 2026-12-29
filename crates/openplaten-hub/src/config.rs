//! Hub configuration, secret token handling, JSON file loading, and paired device registry.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use openplaten_agent::CapabilityPolicy;
use openplaten_protocol::{AuthError, MAX_DEVICE_ID_LEN, Psk};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Deserialize;
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Default loopback bind address for the hardened Control API (`docs/ARCHITECTURE.md` §7.3).
pub const DEFAULT_BIND_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4170);

/// Minimum allowed length in bytes for a Hub Control API bearer token.
pub const MIN_API_TOKEN_LEN: usize = 16;

/// Default periodic keepalive ping interval for authenticated deck sessions.
pub const DEFAULT_DECK_PING_INTERVAL: Duration = Duration::from_secs(8);

/// Default post-auth idle read deadline for authenticated deck sessions (closes zombie Wi-Fi/USB).
pub const DEFAULT_DECK_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Default Hub identifier used when none is configured.
pub const DEFAULT_HUB_ID: &str = "openplaten-hub-local";

/// Errors returned when validating or loading Hub configuration values.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// API bearer token cannot be empty.
    #[error("API token cannot be empty")]
    EmptyApiToken,

    /// API bearer token is shorter than [`MIN_API_TOKEN_LEN`].
    #[error("API token length {len} is shorter than minimum {min} bytes")]
    ApiTokenTooShort { len: usize, min: usize },

    /// API token contains invalid whitespace or control characters.
    #[error("API token cannot contain whitespace or control characters")]
    InvalidApiTokenChars,

    /// Hub Control API bind address must be a loopback IP (`127.0.0.1` or `::1`).
    #[error("Control API bind address `{0}` must be a loopback address")]
    NonLoopbackBindAddr(SocketAddr),

    /// Hub identifier is empty or exceeds protocol limits.
    #[error("invalid hub_id: {0}")]
    InvalidHubId(&'static str),

    /// Configured flasher CORS origin is invalid (must be an exact `https://host[:port]` origin).
    #[error("invalid allowed flasher origin `{origin}`: {reason}")]
    InvalidFlasherOrigin {
        origin: String,
        reason: &'static str,
    },

    /// Paired device identifier is empty or exceeds protocol limits.
    #[error("invalid paired device id `{device_id}`: {reason}")]
    InvalidDeviceId {
        device_id: String,
        reason: &'static str,
    },

    /// Duplicate paired device identifier in configuration.
    #[error("duplicate paired device id `{0}`")]
    DuplicateDeviceId(String),

    /// Paired remote agent identifier is empty or exceeds protocol limits.
    #[error("invalid paired agent id `{agent_id}`: {reason}")]
    InvalidAgentId {
        agent_id: String,
        reason: &'static str,
    },

    /// Duplicate paired agent identifier in configuration.
    #[error("duplicate paired agent id `{0}`")]
    DuplicateAgentId(String),

    /// Failed to read configuration file from disk.
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),

    /// Failed to parse JSON configuration file.
    #[error("failed to parse config JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// Invalid hex-encoded PSK in configuration file.
    #[error("invalid hex PSK for device `{device_id}`: {reason}")]
    InvalidPskHex { device_id: String, reason: String },

    /// Underlying protocol authentication error.
    #[error("authentication config error: {0}")]
    Auth(#[from] AuthError),
}

/// Secret Control API bearer token with redacted `Debug`, `ZeroizeOnDrop`,
/// and constant-time equality/verification.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ApiToken {
    value: String,
}

impl ApiToken {
    /// Construct a validated [`ApiToken`], rejecting short or malformed tokens.
    pub fn new(token: impl Into<String>) -> Result<Self, ConfigError> {
        let mut value = token.into();
        if let Err(err) = validate_api_token(&value) {
            value.zeroize();
            return Err(err);
        }
        Ok(Self { value })
    }

    /// Generate a fresh 256-bit cryptographically random hex-encoded bearer token.
    #[must_use]
    pub fn generate() -> Self {
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let value = hex::encode(raw);
        raw.zeroize();
        Self { value }
    }

    /// Borrow the raw secret token string (e.g. for authorized local operator bootstrap).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// Borrow the raw secret token bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.value.as_bytes()
    }

    /// Length of the bearer token in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.value.len()
    }

    /// Always `false` for validated tokens (`len >= MIN_API_TOKEN_LEN`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    /// Compare a candidate bearer token against this secret in constant time.
    #[must_use]
    pub fn verify(&self, candidate: &str) -> bool {
        bool::from(self.value.as_bytes().ct_eq(candidate.as_bytes()))
    }
}

impl fmt::Debug for ApiToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiToken([REDACTED])")
    }
}

impl PartialEq for ApiToken {
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.value.as_bytes().ct_eq(other.value.as_bytes()))
    }
}

impl Eq for ApiToken {}

fn validate_api_token(token: &str) -> Result<(), ConfigError> {
    if token.is_empty() {
        return Err(ConfigError::EmptyApiToken);
    }
    if token.len() < MIN_API_TOKEN_LEN {
        return Err(ConfigError::ApiTokenTooShort {
            len: token.len(),
            min: MIN_API_TOKEN_LEN,
        });
    }
    if token
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ConfigError::InvalidApiTokenChars);
    }
    Ok(())
}

/// Validate that an allowed flasher CORS origin is strictly `https://host[:port]`
/// with no trailing slash, path, query, fragment, userinfo, or whitespace.
pub fn validate_flasher_origin(origin: &str) -> Result<(), ConfigError> {
    let Some(rest) = origin.strip_prefix("https://") else {
        return Err(ConfigError::InvalidFlasherOrigin {
            origin: origin.to_owned(),
            reason: "flasher origin must start with `https://`",
        });
    };
    if rest.is_empty()
        || rest.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(b, b'/' | b'?' | b'#' | b'@')
        })
    {
        return Err(ConfigError::InvalidFlasherOrigin {
            origin: origin.to_owned(),
            reason: "flasher origin must contain only scheme and host[:port]",
        });
    }
    if let Some((host, port)) = rest.rsplit_once(':')
        && !rest.ends_with(']')
    {
        if host.is_empty() {
            return Err(ConfigError::InvalidFlasherOrigin {
                origin: origin.to_owned(),
                reason: "empty host in flasher origin",
            });
        }
        let parsed = port
            .parse::<u16>()
            .map_err(|_| ConfigError::InvalidFlasherOrigin {
                origin: origin.to_owned(),
                reason: "invalid port in flasher origin",
            })?;
        if parsed == 0 {
            return Err(ConfigError::InvalidFlasherOrigin {
                origin: origin.to_owned(),
                reason: "port 0 is not permitted in flasher origin",
            });
        }
    }
    Ok(())
}

/// Cryptographically paired deck device record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedDevice {
    /// Persistent unique device identifier sent in `Hello.device_id`.
    pub device_id: String,
    /// Per-device pre-shared key used for 2-round mutual HMAC-SHA256 authentication.
    pub psk: Psk,
    /// Human-readable display name shown in diagnostics and the Control API.
    pub name: String,
}

impl PairedDevice {
    /// Construct and validate a [`PairedDevice`].
    pub fn new(
        device_id: impl Into<String>,
        psk: Psk,
        name: impl Into<String>,
    ) -> Result<Self, ConfigError> {
        let device_id = device_id.into();
        if device_id.is_empty() {
            return Err(ConfigError::InvalidDeviceId {
                device_id,
                reason: "device_id cannot be empty",
            });
        }
        if device_id.len() > MAX_DEVICE_ID_LEN {
            return Err(ConfigError::InvalidDeviceId {
                device_id,
                reason: "device_id exceeds MAX_DEVICE_ID_LEN",
            });
        }
        let name = name.into();
        let name = if name.trim().is_empty() {
            device_id.clone()
        } else {
            name
        };
        Ok(Self {
            device_id,
            psk,
            name,
        })
    }
}

/// Cryptographically paired remote OS Agent record (Phase 2B outbound mutual auth).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedAgent {
    /// Stable target/agent identifier (e.g. `"macbook"`, `"workstation"`).
    pub agent_id: String,
    /// Per-agent pre-shared key used for 2-round mutual HMAC-SHA256 authentication over `wss://`.
    pub psk: Psk,
}

impl PairedAgent {
    /// Construct and validate a [`PairedAgent`].
    pub fn new(agent_id: impl Into<String>, psk: Psk) -> Result<Self, ConfigError> {
        let agent_id = agent_id.into();
        if agent_id.is_empty() {
            return Err(ConfigError::InvalidAgentId {
                agent_id,
                reason: "agent_id cannot be empty",
            });
        }
        if agent_id.len() > MAX_DEVICE_ID_LEN {
            return Err(ConfigError::InvalidAgentId {
                agent_id,
                reason: "agent_id exceeds MAX_DEVICE_ID_LEN",
            });
        }
        Ok(Self { agent_id, psk })
    }
}

/// Runtime configuration for the `openplaten-hub` daemon.
#[derive(Debug, Clone)]
pub struct HubConfig {
    /// Logical Hub identity string.
    pub hub_id: String,
    /// Loopback socket address for the Control API (default `127.0.0.1:4170`).
    pub bind_addr: SocketAddr,
    /// Bearer token required on every Control API request.
    pub api_token: ApiToken,
    /// Paired deck devices authorized to authenticate with this Hub.
    pub paired_devices: Vec<PairedDevice>,
    /// Paired remote OS Agents authorized to dial into this Hub over pinned `wss://`.
    pub paired_agents: Vec<PairedAgent>,
    /// Whether the USB VID/PID candidate scanner runs automatically.
    pub serial_scan_enabled: bool,
    /// Optional POSIX TZ string synced to devices in `HelloAck` for RTC local time.
    pub posix_tz: Option<String>,
    /// Optional HTTPS origins permitted to call CORS-enabled `release-serial` / `reclaim-serial`
    /// endpoints (e.g. `https://flash.openplaten.example`). Never granted access to other routes.
    pub allowed_flasher_origins: Vec<String>,
    /// Periodic keepalive `Ping` interval for authenticated deck sessions (default `8s`).
    pub deck_ping_interval: Duration,
    /// Post-auth idle read deadline before tearing down silent/zombie deck sessions (default `20s`).
    pub deck_idle_read_timeout: Duration,
    /// Explicitly allowlisted executable names that userspace Lua scripts may invoke via
    /// zero-shell `ctx:exec(program, args)` (deny-by-default empty list).
    pub lua_allowed_exec: Vec<String>,
    /// Explicitly allowlisted hostnames/IPs that userspace Lua HTTP requests (`ctx:http()`,
    /// `ctx:ui():upload_image({ url = ... })`) may reach even if they resolve to private,
    /// loopback, or link-local addresses (deny-by-default empty list).
    pub lua_allowed_http_hosts: Vec<String>,
}

impl HubConfig {
    /// Create a default loopback configuration with the provided [`ApiToken`].
    #[must_use]
    pub fn new(api_token: ApiToken) -> Self {
        Self {
            hub_id: DEFAULT_HUB_ID.to_owned(),
            bind_addr: DEFAULT_BIND_ADDR,
            api_token,
            paired_devices: Vec::new(),
            paired_agents: Vec::new(),
            serial_scan_enabled: true,
            posix_tz: Some("UTC0".to_owned()),
            allowed_flasher_origins: Vec::new(),
            deck_ping_interval: DEFAULT_DECK_PING_INTERVAL,
            deck_idle_read_timeout: DEFAULT_DECK_IDLE_READ_TIMEOUT,
            lua_allowed_exec: Vec::new(),
            lua_allowed_http_hosts: Vec::new(),
        }
    }

    /// Look up a paired device by `device_id`.
    #[must_use]
    pub fn find_device(&self, device_id: &str) -> Option<&PairedDevice> {
        self.paired_devices
            .iter()
            .find(|dev| dev.device_id == device_id)
    }

    /// Look up a paired remote agent by `agent_id`.
    #[must_use]
    pub fn find_agent(&self, agent_id: &str) -> Option<&PairedAgent> {
        self.paired_agents
            .iter()
            .find(|agent| agent.agent_id == agent_id)
    }

    /// Validate bind address, hub ID, flasher origins, and paired device uniqueness/bounds.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.bind_addr.ip().is_loopback() {
            return Err(ConfigError::NonLoopbackBindAddr(self.bind_addr));
        }
        if self.hub_id.is_empty() || self.hub_id.len() > MAX_DEVICE_ID_LEN {
            return Err(ConfigError::InvalidHubId(
                "hub_id must be 1..=64 UTF-8 bytes",
            ));
        }
        for origin in &self.allowed_flasher_origins {
            validate_flasher_origin(origin)?;
        }

        let mut seen = std::collections::HashSet::with_capacity(self.paired_devices.len());
        for dev in &self.paired_devices {
            if dev.device_id.is_empty() || dev.device_id.len() > MAX_DEVICE_ID_LEN {
                return Err(ConfigError::InvalidDeviceId {
                    device_id: dev.device_id.clone(),
                    reason: "device_id length out of bounds",
                });
            }
            if !seen.insert(dev.device_id.as_str()) {
                return Err(ConfigError::DuplicateDeviceId(dev.device_id.clone()));
            }
        }

        let mut seen_agents = std::collections::HashSet::with_capacity(self.paired_agents.len());
        for agent in &self.paired_agents {
            if agent.agent_id.is_empty() || agent.agent_id.len() > MAX_DEVICE_ID_LEN {
                return Err(ConfigError::InvalidAgentId {
                    agent_id: agent.agent_id.clone(),
                    reason: "agent_id length out of bounds",
                });
            }
            if !seen_agents.insert(agent.agent_id.as_str()) {
                return Err(ConfigError::DuplicateAgentId(agent.agent_id.clone()));
            }
        }
        Ok(())
    }
}

/// On-disk JSON entry for a paired device loaded via `--config <path.json>`.
#[derive(Debug, Clone, Deserialize)]
pub struct PairedDeviceFileEntry {
    pub device_id: String,
    pub psk_hex: String,
    #[serde(default)]
    pub name: String,
}

/// On-disk JSON entry for a paired remote agent loaded via `--config <path.json>`.
#[derive(Debug, Clone, Deserialize)]
pub struct PairedAgentFileEntry {
    pub agent_id: String,
    pub psk_hex: String,
}

/// On-disk JSON configuration file schema loaded by `openplaten-hub --config <path.json>`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HubFileConfig {
    pub hub_id: Option<String>,
    pub bind_addr: Option<SocketAddr>,
    pub wss_bind_addr: Option<SocketAddr>,
    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub api_token: Option<String>,
    pub serial_scan_enabled: Option<bool>,
    pub posix_tz: Option<String>,
    pub allowed_flasher_origins: Vec<String>,
    pub paired_devices: Vec<PairedDeviceFileEntry>,
    pub paired_agents: Vec<PairedAgentFileEntry>,
    pub agent_policy: Option<CapabilityPolicy>,
    pub lua_allowed_exec: Vec<String>,
    #[serde(default)]
    pub lua_allowed_http_hosts: Vec<String>,
}

impl HubFileConfig {
    /// Read and parse a JSON configuration file from disk.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        let parsed: Self = serde_json::from_str(&raw)?;
        Ok(parsed)
    }

    /// Zeroize all raw secret strings (`api_token`, `psk_hex`) held in this config struct.
    pub fn zeroize_secrets(&mut self) {
        if let Some(ref mut tok) = self.api_token {
            tok.zeroize();
        }
        self.api_token = None;
        for dev in &mut self.paired_devices {
            dev.psk_hex.zeroize();
        }
        for agent in &mut self.paired_agents {
            agent.psk_hex.zeroize();
        }
    }

    /// Decode and validate paired device records (decoding hex PSKs into zeroizing [`Psk`]s).
    pub fn parse_paired_devices(&self) -> Result<Vec<PairedDevice>, ConfigError> {
        let mut out = Vec::with_capacity(self.paired_devices.len());
        for entry in &self.paired_devices {
            let mut raw =
                hex::decode(entry.psk_hex.trim()).map_err(|err| ConfigError::InvalidPskHex {
                    device_id: entry.device_id.clone(),
                    reason: err.to_string(),
                })?;
            if raw.len() < openplaten_protocol::MIN_PSK_LEN {
                let len = raw.len();
                raw.zeroize();
                return Err(ConfigError::Auth(AuthError::PskTooShort {
                    len,
                    min: openplaten_protocol::MIN_PSK_LEN,
                }));
            }
            let psk = match Psk::new(std::mem::take(&mut raw)) {
                Ok(psk) => psk,
                Err(err) => {
                    raw.zeroize();
                    return Err(ConfigError::Auth(err));
                }
            };
            out.push(PairedDevice::new(&entry.device_id, psk, &entry.name)?);
        }
        Ok(out)
    }

    /// Decode and validate paired remote agent records.
    pub fn parse_paired_agents(&self) -> Result<Vec<PairedAgent>, ConfigError> {
        let mut out = Vec::with_capacity(self.paired_agents.len());
        for entry in &self.paired_agents {
            let mut raw =
                hex::decode(entry.psk_hex.trim()).map_err(|err| ConfigError::InvalidPskHex {
                    device_id: entry.agent_id.clone(),
                    reason: err.to_string(),
                })?;
            if raw.len() < openplaten_protocol::MIN_PSK_LEN {
                let len = raw.len();
                raw.zeroize();
                return Err(ConfigError::Auth(AuthError::PskTooShort {
                    len,
                    min: openplaten_protocol::MIN_PSK_LEN,
                }));
            }
            let psk = match Psk::new(std::mem::take(&mut raw)) {
                Ok(psk) => psk,
                Err(err) => {
                    raw.zeroize();
                    return Err(ConfigError::Auth(err));
                }
            };
            out.push(PairedAgent::new(&entry.agent_id, psk)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_token_redacts_debug_and_verifies_in_constant_time() {
        let token = ApiToken::new("super-secret-hub-token-0123456789").expect("valid token");
        assert_eq!(format!("{token:?}"), "ApiToken([REDACTED])");
        assert!(token.verify("super-secret-hub-token-0123456789"));
        assert!(!token.verify("super-secret-hub-token-0123456780"));
        assert!(!token.verify("short"));
        assert!(!token.is_empty());
        assert_eq!(token.len(), 33);
    }

    #[test]
    fn api_token_rejects_empty_short_and_whitespace() {
        assert!(matches!(ApiToken::new(""), Err(ConfigError::EmptyApiToken)));
        assert!(matches!(
            ApiToken::new("too-short"),
            Err(ConfigError::ApiTokenTooShort {
                len: 9,
                min: MIN_API_TOKEN_LEN
            })
        ));
        assert!(matches!(
            ApiToken::new("contains whitespace 12345"),
            Err(ConfigError::InvalidApiTokenChars)
        ));

        let generated = ApiToken::generate();
        assert_eq!(generated.len(), 64);
        assert_ne!(generated, ApiToken::generate());
    }

    #[test]
    fn hub_config_enforces_loopback_bind_and_unique_devices() {
        let psk = Psk::new(b"test-device-psk-32-bytes-0123456".to_vec()).expect("valid psk");
        let mut cfg = HubConfig::new(ApiToken::generate());
        cfg.bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 4170);
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::NonLoopbackBindAddr(_))
        ));

        cfg.bind_addr = DEFAULT_BIND_ADDR;
        cfg.allowed_flasher_origins
            .push("https://flash.openplaten.dev".to_owned());
        cfg.paired_devices
            .push(PairedDevice::new("deck-1", psk.clone(), "Desk Deck").expect("valid device"));
        cfg.validate().expect("valid loopback config");

        cfg.paired_devices
            .push(PairedDevice::new("deck-1", psk, "Duplicate").expect("valid device"));
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::DuplicateDeviceId(id)) if id == "deck-1"
        ));
    }

    #[test]
    fn flasher_origin_validation_rejects_http_paths_and_port_zero() {
        validate_flasher_origin("https://flash.example.com").expect("valid https");
        validate_flasher_origin("https://flash.example.com:8443").expect("valid port");
        assert!(validate_flasher_origin("http://flash.example.com").is_err());
        assert!(validate_flasher_origin("https://flash.example.com/path").is_err());
        assert!(validate_flasher_origin("https://flash.example.com:0").is_err());
    }
}
