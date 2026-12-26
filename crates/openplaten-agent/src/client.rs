//! Outbound certificate-pinned `wss://` client connecting standalone `openplaten-agent`
//! to `openplaten-hub`'s `/ws/agent` remote-agent endpoint (`docs/ARCHITECTURE.md` §2 & §7.2).
//!
//! Wire format and 2-round mutual HMAC-SHA256 authentication are 100% identical to
//! `openplaten-hub::remote_agent`:
//! - Always TLS with strict constant-time leaf DER SHA-256 certificate pinning
//!   (`subtle::ConstantTimeEq`) and full TLS 1.2/1.3 signature verification (NO insecure bypass).
//! - Executes commands concurrently in a bounded `JoinSet` so emergency `KeyRelease` and
//!   `ReleaseAll` are never blocked behind slow commands.
//! - Unconditionally aborts in-flight tasks and calls `executor.release_all()` on disconnect.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use openplaten_protocol::{MAX_DEVICE_ID_LEN, Psk, compute_auth_mac, verify_auth_mac};
use rand::RngCore;
use rand::rngs::OsRng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    SignatureScheme,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroize as _;

use crate::{
    ActionContext, AgentCommand, AgentError, AgentExecutor, AgentResponse, CapabilityMap, OsBackend,
};

/// Domain separator for Hub -> Agent mutual authentication proof (must match `openplaten-hub`).
pub const DOMAIN_AGENT_HUB_AUTH: &[u8] = b"openplaten-v1-agent-hub";

/// Domain separator for Agent -> Hub mutual authentication proof (must match `openplaten-hub`).
pub const DOMAIN_AGENT_CLIENT_AUTH: &[u8] = b"openplaten-v1-agent-client";

/// Default WebSocket path for remote agents on `openplaten-hub`.
pub const DEFAULT_WSS_AGENT_PATH: &str = "/ws/agent";

/// Maximum JSON WebSocket message size for remote agent sessions (768 KiB: accommodates
/// base64-encoded `NowPlayingInfo` album art thumbnails up to 512 KiB cleanly).
pub const MAX_AGENT_WS_MESSAGE: usize = 768 * 1024;

/// Maximum concurrent in-flight normal RPCs executed by the agent.
pub const MAX_INFLIGHT_RPCS: usize = 32;

/// Dedicated cap on concurrent per-lease/per-session release tasks (`KeyRelease` / `ReleaseSession`),
/// matching Hub's `RELEASE_RPC_HEADROOM = 64`. Emergency `ReleaseAll` is never rejected.
pub const MAX_INFLIGHT_RELEASE_RPCS: usize = 64;

/// Maximum wire action deadline budget accepted from the Hub (1 hour; prevents `SystemTime` overflow).
pub const MAX_WIRE_ACTION_BUDGET_MS: u64 = 3_600_000;

/// Timeout covering TCP connect, pinned TLS handshake, WS upgrade, and 2-round HMAC auth.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Periodic keepalive ping interval on active Hub tunnels.
pub const PING_INTERVAL: Duration = Duration::from_secs(10);

/// Dead-peer read timeout on active Hub tunnels (3x ping interval).
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Default initial reconnect backoff duration.
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Default maximum reconnect backoff duration.
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);

const OUTBOUND_QUEUE_CAP: usize = 64;
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const UNIFORM_AUTH_ERROR: &str = "authentication failed";

// Explicitly use `ring` crypto provider (consistent with `openplaten-hub/src/tls.rs`).
#[allow(deprecated)]
fn ring_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Errors produced while configuring or running the outbound remote agent client.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Invalid `--hub-url` value (must be `wss://host[:port][/path]`).
    #[error("invalid hub URL: {0}")]
    InvalidUrl(String),

    /// Invalid `--agent-id` value.
    #[error("invalid agent_id: {0}")]
    InvalidAgentId(String),

    /// Invalid `--token` / PSK material.
    #[error("invalid agent token/PSK: {0}")]
    InvalidToken(String),

    /// Invalid `--pin-sha256` fingerprint or all-zero pin.
    #[error("invalid pinned SHA-256 fingerprint: {0}")]
    InvalidPin(String),

    /// TLS configuration or handshake failure (including pinned certificate mismatch).
    #[error("TLS error: {0}")]
    Tls(String),

    /// Underlying TCP or DNS I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// WebSocket upgrade or transport error.
    #[error("WebSocket error: {0}")]
    WebSocket(String),

    /// Mutual HMAC-SHA256 authentication failure.
    #[error("authentication failed: {0}")]
    AuthFailed(String),

    /// Malformed or unexpected wire protocol frame.
    #[error("protocol error: {0}")]
    Protocol(String),
}

/// Parsed and validated Hub `wss://` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHubUrl {
    /// Hostname or IP literal (without IPv6 brackets) for TCP connect & TLS SNI.
    pub host: String,
    /// Target TCP port (defaults to `443` if omitted).
    pub port: u16,
    /// Normalized WebSocket request URI (`wss://host:port/ws/agent`).
    pub ws_uri: String,
}

/// Validate and normalize a `--hub-url` (`wss://host[:port][/path]`).
///
/// Rejects `ws://`, `http://`, embedded userinfo, queries/fragments, or port `0`.
/// If the URL path is empty or `"/"`, defaults to [`DEFAULT_WSS_AGENT_PATH`] (`"/ws/agent"`).
pub fn parse_hub_wss_url(raw: &str) -> Result<ParsedHubUrl, ClientError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::InvalidUrl("URL cannot be empty".to_owned()));
    }
    let parsed = Url::parse(trimmed).map_err(|err| ClientError::InvalidUrl(err.to_string()))?;
    if parsed.scheme() != "wss" {
        return Err(ClientError::InvalidUrl(format!(
            "hub URL must use `wss://` scheme (got `{}://`)",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ClientError::InvalidUrl(
            "hub URL must not contain embedded credentials".to_owned(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ClientError::InvalidUrl(
            "hub URL must not contain query parameters or fragments".to_owned(),
        ));
    }

    let host_str = parsed
        .host_str()
        .ok_or_else(|| ClientError::InvalidUrl("missing host in hub URL".to_owned()))?;
    let host_unbracketed = host_str
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_str)
        .to_owned();
    if host_unbracketed.is_empty() {
        return Err(ClientError::InvalidUrl("empty host in hub URL".to_owned()));
    }

    let port = parsed.port().unwrap_or(443);
    if port == 0 {
        return Err(ClientError::InvalidUrl(
            "port 0 is not permitted".to_owned(),
        ));
    }

    let path = match parsed.path() {
        "" | "/" => DEFAULT_WSS_AGENT_PATH,
        other => other,
    };

    let authority_host = if host_unbracketed.contains(':') {
        format!("[{host_unbracketed}]")
    } else {
        host_unbracketed.clone()
    };
    let ws_uri = format!("wss://{authority_host}:{port}{path}");

    Ok(ParsedHubUrl {
        host: host_unbracketed,
        port,
        ws_uri,
    })
}

/// Parse a 32-byte SHA-256 certificate fingerprint from plain hex or colon-separated hex.
///
/// Rejects malformed hex, wrong lengths, and all-zero fingerprints.
pub fn parse_pin_sha256(input: &str) -> Result<[u8; 32], ClientError> {
    let cleaned: String = input
        .chars()
        .filter(|&c| c != ':' && !c.is_ascii_whitespace())
        .collect();
    let decoded = hex::decode(&cleaned)
        .map_err(|err| ClientError::InvalidPin(format!("hex decode failed: {err}")))?;
    let arr: [u8; 32] = decoded.try_into().map_err(|v: Vec<u8>| {
        ClientError::InvalidPin(format!("expected 32 bytes, got {}", v.len()))
    })?;
    if arr == [0u8; 32] {
        return Err(ClientError::InvalidPin(
            "pinned SHA-256 fingerprint cannot be all-zero".to_owned(),
        ));
    }
    Ok(arr)
}

/// Parse `--token` into a validated zeroizing [`Psk`].
///
/// Supported forms:
/// - `hex:<hex-string>`: strictly hex-decoded bytes (matches `PairedAgentFileEntry::psk_hex`).
/// - `raw:<utf8-string>`: strictly raw UTF-8 bytes.
/// - Plain string: if even-length valid hex with `>= 32` hex characters (`>= 16` decoded bytes),
///   hex-decodes to match `openplaten-hub` config `psk_hex`; otherwise uses raw UTF-8 bytes.
pub fn parse_token_psk(token: &str) -> Result<Psk, ClientError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(ClientError::InvalidToken(
            "token cannot be empty".to_owned(),
        ));
    }

    let mut raw_bytes = if let Some(hex_part) = trimmed.strip_prefix("hex:") {
        hex::decode(hex_part.trim())
            .map_err(|err| ClientError::InvalidToken(format!("invalid hex token: {err}")))?
    } else if let Some(raw_part) = trimmed.strip_prefix("raw:") {
        raw_part.as_bytes().to_vec()
    } else if trimmed.len() >= 32
        && trimmed.len().is_multiple_of(2)
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        hex::decode(trimmed)
            .map_err(|err| ClientError::InvalidToken(format!("invalid hex token: {err}")))?
    } else {
        trimmed.as_bytes().to_vec()
    };

    if raw_bytes.len() < openplaten_protocol::MIN_PSK_LEN {
        let len = raw_bytes.len();
        raw_bytes.zeroize();
        return Err(ClientError::InvalidToken(format!(
            "PSK length {len} is shorter than minimum {} bytes",
            openplaten_protocol::MIN_PSK_LEN
        )));
    }

    match Psk::new(std::mem::take(&mut raw_bytes)) {
        Ok(psk) => Ok(psk),
        Err(err) => {
            raw_bytes.zeroize();
            Err(ClientError::InvalidToken(err.to_string()))
        }
    }
}

/// Configuration for an outbound standalone `openplaten-agent` connection.
#[derive(Clone)]
pub struct AgentClientConfig {
    /// Parsed `wss://` Hub endpoint.
    pub hub_url: ParsedHubUrl,
    /// Stable agent/target identifier paired on the Hub.
    pub agent_id: String,
    /// Zeroizing pre-shared key shared with the Hub.
    pub psk: Psk,
    /// Pinned 32-byte SHA-256 fingerprint of the Hub's ECDSA P-256 leaf certificate.
    pub pin_sha256: [u8; 32],
    /// Initial reconnect backoff delay.
    pub initial_backoff: Duration,
    /// Maximum reconnect backoff delay.
    pub max_backoff: Duration,
}

impl fmt::Debug for AgentClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentClientConfig")
            .field("hub_url", &self.hub_url.ws_uri)
            .field("agent_id", &self.agent_id)
            .field("psk", &"[REDACTED]")
            .field("pin_sha256", &hex::encode(self.pin_sha256))
            .field("initial_backoff", &self.initial_backoff)
            .field("max_backoff", &self.max_backoff)
            .finish()
    }
}

impl AgentClientConfig {
    /// Validate `hub_url`, `agent_id`, `token`, and `pin_sha256`.
    pub fn from_raw(
        hub_url: &str,
        agent_id: impl Into<String>,
        token: &str,
        pin_sha256_hex: &str,
    ) -> Result<Self, ClientError> {
        let parsed_url = parse_hub_wss_url(hub_url)?;
        let agent_id = agent_id.into();
        if agent_id.is_empty() || agent_id.len() > MAX_DEVICE_ID_LEN {
            return Err(ClientError::InvalidAgentId(format!(
                "agent_id must be 1..={MAX_DEVICE_ID_LEN} UTF-8 bytes"
            )));
        }
        let psk = parse_token_psk(token)?;
        let pin_sha256 = parse_pin_sha256(pin_sha256_hex)?;
        Ok(Self {
            hub_url: parsed_url,
            agent_id,
            psk,
            pin_sha256,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
        })
    }
}

/// Wire representation of [`ActionContext`] matching `openplaten_hub::remote_agent::WireActionContext`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireActionContext {
    pub deck_id: String,
    pub interaction_id: Uuid,
    pub scene_revision: u64,
    pub target_id: String,
    pub target_session: u64,
    pub remaining_budget_ms: Option<u64>,
}

impl WireActionContext {
    #[must_use]
    pub fn into_action_context(self) -> ActionContext {
        ActionContext {
            deck_id: self.deck_id,
            interaction_id: self.interaction_id,
            scene_revision: self.scene_revision,
            target_id: self.target_id,
            target_session: self.target_session,
            deadline: self.remaining_budget_ms.and_then(|ms| {
                SystemTime::now()
                    .checked_add(Duration::from_millis(ms.min(MAX_WIRE_ACTION_BUDGET_MS)))
            }),
        }
    }
}

/// JSON-over-WSS remote agent protocol envelope matching `openplaten_hub::remote_agent::AgentWireMsg` 1:1.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentWireMsg {
    Hello {
        agent_id: String,
        agent_nonce_hex: String,
        capabilities: CapabilityMap,
    },
    Challenge {
        hub_id: String,
        hub_nonce_hex: String,
        hub_mac_hex: String,
    },
    AuthResponse {
        agent_mac_hex: String,
    },
    AuthResult {
        authenticated: bool,
        target_session: u64,
        error: Option<String>,
    },
    Execute {
        req_id: Uuid,
        ctx: WireActionContext,
        cmd: AgentCommand,
    },
    ExecuteResult {
        req_id: Uuid,
        result: Result<AgentResponse, AgentError>,
    },
    ReleaseSession {
        req_id: Uuid,
        session_id: u64,
    },
    ReleaseAll {
        req_id: Uuid,
    },
    ReleaseResult {
        req_id: Uuid,
        result: Result<usize, AgentError>,
    },
    CapabilitiesUpdate {
        capabilities: CapabilityMap,
    },
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
}

#[derive(Debug)]
struct FingerprintMismatchError;

impl fmt::Display for FingerprintMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("hub certificate SHA-256 fingerprint mismatch")
    }
}

impl std::error::Error for FingerprintMismatchError {}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: [u8; 32],
    supported: WebPkiSupportedAlgorithms,
}

impl PinnedCertVerifier {
    fn new(expected_sha256: [u8; 32]) -> Self {
        Self {
            expected_sha256,
            supported: ring_crypto_provider().signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        if end_entity.as_ref().is_empty() {
            return Err(RustlsError::InvalidCertificate(
                CertificateError::BadEncoding,
            ));
        }
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if bool::from(actual.ct_eq(&self.expected_sha256)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(CertificateError::Other(
                OtherError(Arc::new(FingerprintMismatchError)),
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Build a strict SHA-256 certificate-pinned `rustls::ClientConfig`.
pub fn build_pinned_tls_client_config(
    expected_cert_sha256: [u8; 32],
) -> Result<Arc<ClientConfig>, ClientError> {
    if expected_cert_sha256 == [0u8; 32] {
        return Err(ClientError::InvalidPin(
            "pinned SHA-256 fingerprint cannot be all-zero".to_owned(),
        ));
    }
    let provider = Arc::new(ring_crypto_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| ClientError::Tls(err.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier::new(expected_cert_sha256)))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// `WebSocketConfig` matching `openplaten-hub`'s 64 KiB remote-agent cap.
#[must_use]
pub fn agent_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_AGENT_WS_MESSAGE))
        .max_frame_size(Some(MAX_AGENT_WS_MESSAGE))
}

struct AbortOnDropHandle(JoinHandle<()>);

impl Drop for AbortOnDropHandle {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Establish a single pinned `wss://` session to `openplaten-hub`, complete 2-round mutual
/// HMAC-SHA256 authentication, and serve Hub RPCs until disconnect or cancellation.
///
/// Returns `Ok(())` when an authenticated session closes cleanly or is cancelled, or an error
/// if connect/TLS/WS/auth failed. Always releases all held keys before returning.
#[allow(clippy::too_many_lines)]
pub async fn connect_and_run_once<B: OsBackend>(
    cfg: &AgentClientConfig,
    executor: AgentExecutor<B>,
    cancel: CancellationToken,
) -> Result<(), ClientError> {
    let client_cfg = build_pinned_tls_client_config(cfg.pin_sha256)?;
    let connector = TlsConnector::from(client_cfg);
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;

    let connect_target = (cfg.hub_url.host.as_str(), cfg.hub_url.port);
    let tcp = run_with_deadline(deadline, &cancel, TcpStream::connect(connect_target))
        .await?
        .map_err(ClientError::Io)?;
    let _ = tcp.set_nodelay(true);

    let server_name = ServerName::try_from(cfg.hub_url.host.clone())
        .or_else(|_| ServerName::try_from("localhost"))
        .map_err(|err| ClientError::Tls(err.to_string()))?;

    let tls_stream = run_with_deadline(deadline, &cancel, connector.connect(server_name, tcp))
        .await?
        .map_err(|err| ClientError::Tls(err.to_string()))?;

    let (ws_stream, _resp) = run_with_deadline(
        deadline,
        &cancel,
        tokio_tungstenite::client_async_with_config(
            cfg.hub_url.ws_uri.as_str(),
            tls_stream,
            Some(agent_websocket_config()),
        ),
    )
    .await?
    .map_err(|err| ClientError::WebSocket(err.to_string()))?;

    let (mut sink, mut stream) = ws_stream.split();

    // Round 1: Send Hello with fresh 32B nonce and effective capability map.
    let agent_nonce = generate_nonzero_nonce();
    let caps = executor.capabilities().await;
    send_json_with_deadline(
        &mut sink,
        &AgentWireMsg::Hello {
            agent_id: cfg.agent_id.clone(),
            agent_nonce_hex: hex::encode(agent_nonce),
            capabilities: caps,
        },
        deadline,
        &cancel,
    )
    .await?;

    // Round 2: Receive Hub Challenge and verify Hub HMAC proof BEFORE responding.
    let (hub_id, hub_nonce, hub_mac) =
        match recv_json_with_deadline(&mut stream, deadline, &cancel).await? {
            AgentWireMsg::Challenge {
                hub_id,
                hub_nonce_hex,
                hub_mac_hex,
            } => {
                if hub_id.is_empty() || hub_id.len() > MAX_DEVICE_ID_LEN {
                    return Err(ClientError::AuthFailed(
                        "invalid hub_id in Challenge".to_owned(),
                    ));
                }
                let nonce = decode_nonzero_32(&hub_nonce_hex)
                    .map_err(|e| ClientError::AuthFailed(e.to_owned()))?;
                let mac = decode_exact_32(&hub_mac_hex)
                    .map_err(|e| ClientError::AuthFailed(e.to_owned()))?;
                (hub_id, nonce, mac)
            }
            AgentWireMsg::AuthResult { error, .. } => {
                return Err(ClientError::AuthFailed(
                    error.unwrap_or_else(|| UNIFORM_AUTH_ERROR.to_owned()),
                ));
            }
            other => {
                return Err(ClientError::Protocol(format!(
                    "expected Challenge, got {other:?}"
                )));
            }
        };

    let combined = combine_agent_nonces_and_hub(&agent_nonce, &hub_nonce, &hub_id);
    verify_auth_mac(
        &cfg.psk,
        DOMAIN_AGENT_HUB_AUTH,
        &combined,
        cfg.agent_id.as_bytes(),
        &hub_mac,
    )
    .map_err(|_| ClientError::AuthFailed("hub challenge MAC mismatch".to_owned()))?;

    // Round 3: Send Agent AuthResponse proof.
    let agent_mac = compute_auth_mac(
        &cfg.psk,
        DOMAIN_AGENT_CLIENT_AUTH,
        &combined,
        cfg.agent_id.as_bytes(),
    )
    .map_err(|err| ClientError::AuthFailed(err.to_string()))?;
    send_json_with_deadline(
        &mut sink,
        &AgentWireMsg::AuthResponse {
            agent_mac_hex: hex::encode(agent_mac),
        },
        deadline,
        &cancel,
    )
    .await?;

    // Round 4: Verify AuthResult.
    let target_session = match recv_json_with_deadline(&mut stream, deadline, &cancel).await? {
        AgentWireMsg::AuthResult {
            authenticated: true,
            target_session,
            ..
        } => target_session,
        AgentWireMsg::AuthResult { error, .. } => {
            return Err(ClientError::AuthFailed(
                error.unwrap_or_else(|| UNIFORM_AUTH_ERROR.to_owned()),
            ));
        }
        other => {
            return Err(ClientError::Protocol(format!(
                "expected AuthResult, got {other:?}"
            )));
        }
    };

    tracing::info!(
        hub = %cfg.hub_url.ws_uri,
        hub_id = %hub_id,
        agent_id = %cfg.agent_id,
        target_session,
        "connected and mutually authenticated to openplaten-hub"
    );

    let (out_tx, mut out_rx) = mpsc::channel::<AgentWireMsg>(OUTBOUND_QUEUE_CAP);
    let mut writer_task = AbortOnDropHandle(tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if send_json_msg(&mut sink, &msg).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    }));

    let mut in_flight: JoinSet<()> = JoinSet::new();
    let mut in_flight_releases: JoinSet<()> = JoinSet::new();
    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;

    let read_timeout = tokio::time::sleep(READ_TIMEOUT);
    tokio::pin!(read_timeout);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            _ = &mut writer_task.0 => break,
            () = &mut read_timeout => {
                tracing::warn!(agent_id = %cfg.agent_id, "hub connection read timeout; releasing keys");
                break;
            }
            res = in_flight_releases.join_next(), if !in_flight_releases.is_empty() => {
                if let Some(Err(join_err)) = res {
                    tracing::error!(error = %join_err, "agent release task panicked");
                }
            }
            res = in_flight.join_next(), if !in_flight.is_empty() => {
                if let Some(Err(join_err)) = res {
                    tracing::error!(error = %join_err, "agent execution task panicked");
                }
            }
            _ = ping_interval.tick() => {
                match out_tx.try_send(AgentWireMsg::Ping { ts_ms: unix_now_ms() }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            inbound = recv_json_msg(&mut stream) => {
                read_timeout
                    .as_mut()
                    .reset(tokio::time::Instant::now() + READ_TIMEOUT);
                match inbound {
                    Ok(Some(AgentWireMsg::Execute { req_id, ctx, cmd })) => {
                        let local_ctx = ctx.into_action_context();
                        let is_release_all = matches!(cmd, AgentCommand::ReleaseAll);
                        let is_key_release = matches!(cmd, AgentCommand::KeyRelease { .. });
                        if is_release_all || is_key_release {
                            // Emergency ReleaseAll is NEVER rejected even if per-session releases hit cap.
                            if !is_release_all && in_flight_releases.len() >= MAX_INFLIGHT_RELEASE_RPCS {
                                let _ = out_tx.try_send(AgentWireMsg::ExecuteResult {
                                    req_id,
                                    result: Err(AgentError::Platform(
                                        "agent in-flight release limit reached".to_owned(),
                                    )),
                                });
                                continue;
                            }
                            let exec = executor.clone();
                            let tx = out_tx.clone();
                            in_flight_releases.spawn(async move {
                                let result = exec.execute(&local_ctx, cmd).await;
                                let _ = tokio::time::timeout(
                                    SEND_TIMEOUT,
                                    tx.send(AgentWireMsg::ExecuteResult { req_id, result }),
                                )
                                .await;
                            });
                            continue;
                        }
                        if in_flight.len() >= MAX_INFLIGHT_RPCS {
                            let _ = out_tx.try_send(AgentWireMsg::ExecuteResult {
                                req_id,
                                result: Err(AgentError::Platform(
                                    "agent in-flight execution limit reached".to_owned(),
                                )),
                            });
                            continue;
                        }
                        let exec = executor.clone();
                        let tx = out_tx.clone();
                        in_flight.spawn(async move {
                            let result = exec.execute(&local_ctx, cmd).await;
                            let wire_msg = guard_execute_result_wire_size(req_id, result);
                            let _ = tokio::time::timeout(SEND_TIMEOUT, tx.send(wire_msg)).await;
                        });
                    }
                    Ok(Some(AgentWireMsg::ReleaseSession { req_id, session_id })) => {
                        if in_flight_releases.len() >= MAX_INFLIGHT_RELEASE_RPCS {
                            let _ = out_tx.try_send(AgentWireMsg::ReleaseResult {
                                req_id,
                                result: Err(AgentError::Platform(
                                    "agent in-flight release limit reached".to_owned(),
                                )),
                            });
                            continue;
                        }
                        let exec = executor.clone();
                        let tx = out_tx.clone();
                        in_flight_releases.spawn(async move {
                            let result = exec.release_session(session_id).await;
                            let _ = tokio::time::timeout(
                                SEND_TIMEOUT,
                                tx.send(AgentWireMsg::ReleaseResult { req_id, result }),
                            )
                            .await;
                        });
                    }
                    Ok(Some(AgentWireMsg::ReleaseAll { req_id })) => {
                        // Emergency ReleaseAll is NEVER rejected even when per-session release cap is full.
                        let exec = executor.clone();
                        let tx = out_tx.clone();
                        in_flight_releases.spawn(async move {
                            let result = exec.release_all().await;
                            let _ = tokio::time::timeout(
                                SEND_TIMEOUT,
                                tx.send(AgentWireMsg::ReleaseResult { req_id, result }),
                            )
                            .await;
                        });
                    }
                    Ok(Some(AgentWireMsg::Ping { ts_ms })) => {
                        let _ = out_tx.try_send(AgentWireMsg::Pong { ts_ms });
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    in_flight.abort_all();
    in_flight_releases.abort_all();
    while in_flight.join_next().await.is_some() {}
    while in_flight_releases.join_next().await.is_some() {}
    let _ = executor.release_all().await;
    drop(out_tx);
    drop(writer_task);
    Ok(())
}

/// Ensure an outgoing `ExecuteResult` never exceeds [`MAX_AGENT_WS_MESSAGE`]:
/// if a `NowPlaying` thumbnail pushes the serialized JSON over the wire limit, strip
/// `thumbnail_bytes` cleanly so track metadata still delivers without breaking the tunnel.
fn guard_execute_result_wire_size(
    req_id: Uuid,
    result: Result<AgentResponse, AgentError>,
) -> AgentWireMsg {
    let msg = AgentWireMsg::ExecuteResult { req_id, result };
    if serde_json::to_vec(&msg).is_ok_and(|raw| raw.len() <= MAX_AGENT_WS_MESSAGE) {
        return msg;
    }
    if let AgentWireMsg::ExecuteResult {
        req_id,
        result: Ok(AgentResponse::NowPlaying(Some(mut np))),
    } = msg
    {
        tracing::warn!(
            %req_id,
            "NowPlaying ExecuteResult exceeded MAX_AGENT_WS_MESSAGE; omitting thumbnail_bytes"
        );
        np.thumbnail_bytes = None;
        let stripped = AgentWireMsg::ExecuteResult {
            req_id,
            result: Ok(AgentResponse::NowPlaying(Some(np))),
        };
        if serde_json::to_vec(&stripped).is_ok_and(|raw| raw.len() <= MAX_AGENT_WS_MESSAGE) {
            return stripped;
        }
    }
    AgentWireMsg::ExecuteResult {
        req_id,
        result: Err(AgentError::Platform(
            "agent response exceeded MAX_AGENT_WS_MESSAGE".to_owned(),
        )),
    }
}

/// Run the outbound Hub connection loop with capped exponential reconnect backoff until
/// `cancel` is triggered.
///
/// Resets backoff back to `cfg.initial_backoff` whenever a session authenticates cleanly.
/// Always releases all held keys on every disconnect and on final exit.
pub async fn run_with_reconnect_backoff<B: OsBackend>(
    cfg: AgentClientConfig,
    executor: AgentExecutor<B>,
    cancel: CancellationToken,
) {
    let min_delay = cfg.initial_backoff.max(Duration::from_millis(50));
    let max_delay = cfg.max_backoff.max(min_delay);
    let mut backoff = min_delay;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        match connect_and_run_once(&cfg, executor.clone(), cancel.clone()).await {
            Ok(()) => {
                backoff = min_delay;
                if cancel.is_cancelled() {
                    break;
                }
                tracing::info!(
                    hub = %cfg.hub_url.ws_uri,
                    retry_ms = backoff.as_millis(),
                    "hub connection closed; reconnecting"
                );
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    break;
                }
                tracing::warn!(
                    hub = %cfg.hub_url.ws_uri,
                    error = %err,
                    retry_ms = backoff.as_millis(),
                    "hub connection attempt failed; backing off"
                );
            }
        }

        let sleep_dur = apply_backoff_jitter(backoff, max_delay);
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(sleep_dur) => {}
        }

        backoff = backoff.saturating_mul(2).min(max_delay);
    }

    let _ = executor.release_all().await;
}

/// Apply bounded random additive jitter (`0..=25%`, capped at `max_delay`) to prevent
/// synchronized reconnect storms across multiple roaming Agents.
fn apply_backoff_jitter(base: Duration, max_delay: Duration) -> Duration {
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let jitter_span = (base_ms / 4).max(1);
    let mut rand_buf = [0u8; 8];
    OsRng.fill_bytes(&mut rand_buf);
    let jitter_ms = u64::from_le_bytes(rand_buf) % (jitter_span + 1);
    Duration::from_millis(base_ms.saturating_add(jitter_ms)).min(max_delay)
}

fn combine_agent_nonces_and_hub(
    agent_nonce: &[u8; 32],
    hub_nonce: &[u8; 32],
    hub_id: &str,
) -> [u8; 32] {
    let hub_bytes = hub_id.as_bytes();
    let hub_len = u32::try_from(hub_bytes.len()).unwrap_or(u32::MAX);
    let mut hasher = Sha256::new();
    hasher.update(agent_nonce);
    hasher.update(hub_nonce);
    hasher.update(hub_len.to_le_bytes());
    hasher.update(hub_bytes);
    hasher.finalize().into()
}

fn generate_nonzero_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    loop {
        OsRng.fill_bytes(&mut nonce);
        if nonce != [0u8; 32] {
            return nonce;
        }
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn decode_exact_32(hex_str: &str) -> Result<[u8; 32], &'static str> {
    let bytes = hex::decode(hex_str.trim()).map_err(|_| "invalid hex")?;
    bytes.try_into().map_err(|_| "expected 32 bytes")
}

fn decode_nonzero_32(hex_str: &str) -> Result<[u8; 32], &'static str> {
    let arr = decode_exact_32(hex_str)?;
    if arr == [0u8; 32] {
        return Err("nonce cannot be all-zero");
    }
    Ok(arr)
}

async fn run_with_deadline<F, T>(
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    fut: F,
) -> Result<T, ClientError>
where
    F: Future<Output = T>,
{
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ClientError::Protocol("cancelled during handshake".to_owned())),
        () = &mut sleep => Err(ClientError::Protocol("timed out during handshake".to_owned())),
        res = fut => Ok(res),
    }
}

async fn send_json_with_deadline<S>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    msg: &AgentWireMsg,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<(), ClientError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    run_with_deadline(deadline, cancel, send_json_msg(sink, msg)).await?
}

async fn send_json_msg<S>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    msg: &AgentWireMsg,
) -> Result<(), ClientError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let text = serde_json::to_string(msg)
        .map_err(|err| ClientError::Protocol(format!("JSON encode failed: {err}")))?;
    sink.send(Message::Text(text.into()))
        .await
        .map_err(|err| ClientError::WebSocket(err.to_string()))
}

async fn recv_json_msg<S>(
    stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>,
) -> Result<Option<AgentWireMsg>, ClientError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => {
                let parsed: AgentWireMsg = serde_json::from_str(&text)
                    .map_err(|err| ClientError::Protocol(format!("JSON decode failed: {err}")))?;
                return Ok(Some(parsed));
            }
            Some(Ok(Message::Binary(bytes))) => {
                let parsed: AgentWireMsg = serde_json::from_slice(&bytes)
                    .map_err(|err| ClientError::Protocol(format!("JSON decode failed: {err}")))?;
                return Ok(Some(parsed));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(Message::Close(_))) | None => return Ok(None),
            Some(Err(err)) => return Err(ClientError::WebSocket(err.to_string())),
        }
    }
}

async fn recv_json_with_deadline<S>(
    stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<AgentWireMsg, ClientError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    run_with_deadline(deadline, cancel, recv_json_msg(stream))
        .await??
        .ok_or_else(|| ClientError::Protocol("EOF during handshake".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hub_wss_url_validates_scheme_and_defaults_agent_path() {
        let p1 = parse_hub_wss_url("wss://127.0.0.1:4171").expect("valid wss");
        assert_eq!(p1.host, "127.0.0.1");
        assert_eq!(p1.port, 4171);
        assert_eq!(p1.ws_uri, "wss://127.0.0.1:4171/ws/agent");

        let p2 = parse_hub_wss_url("wss://hub.lan:4171/ws/agent").expect("valid explicit path");
        assert_eq!(p2.host, "hub.lan");
        assert_eq!(p2.ws_uri, "wss://hub.lan:4171/ws/agent");

        let p3 = parse_hub_wss_url("wss://[::1]:4171/").expect("valid ipv6");
        assert_eq!(p3.host, "::1");
        assert_eq!(p3.ws_uri, "wss://[::1]:4171/ws/agent");

        assert!(parse_hub_wss_url("ws://127.0.0.1:4171/ws/agent").is_err());
        assert!(parse_hub_wss_url("http://127.0.0.1:4171").is_err());
        assert!(parse_hub_wss_url("wss://user:pass@127.0.0.1:4171").is_err());
        assert!(parse_hub_wss_url("wss://127.0.0.1:0/ws/agent").is_err());
    }

    #[test]
    fn parse_pin_sha256_accepts_plain_or_colon_hex_and_rejects_zero() {
        let raw = [0xABu8; 32];
        assert_eq!(parse_pin_sha256(&hex::encode(raw)).expect("plain hex"), raw);

        let colon = (0..32).map(|_| "AB").collect::<Vec<_>>().join(":");
        assert_eq!(parse_pin_sha256(&colon).expect("colon hex"), raw);

        assert!(parse_pin_sha256(&"00".repeat(32)).is_err());
        assert!(parse_pin_sha256("not-hex").is_err());
        assert!(parse_pin_sha256("abcd").is_err());
    }

    #[test]
    fn parse_token_psk_supports_hex_raw_and_explicit_prefixes() {
        let secret_bytes = b"openplaten-remote-agent-psk-789012";
        let hex_token = hex::encode(secret_bytes);
        let psk_from_hex = parse_token_psk(&hex_token).expect("hex token");
        assert_eq!(psk_from_hex.as_bytes(), secret_bytes);

        let psk_from_raw_prefix =
            parse_token_psk("raw:openplaten-remote-agent-psk-789012").expect("raw prefix");
        assert_eq!(psk_from_raw_prefix.as_bytes(), secret_bytes);

        let psk_from_plain_ascii =
            parse_token_psk("openplaten-remote-agent-psk-789012").expect("plain ascii");
        assert_eq!(psk_from_plain_ascii.as_bytes(), secret_bytes);

        assert!(parse_token_psk("short").is_err());
        assert!(parse_token_psk("").is_err());
    }

    #[test]
    fn wire_action_context_clamps_u64_max_budget_without_panicking() {
        let wire = WireActionContext {
            deck_id: "deck-1".to_owned(),
            interaction_id: Uuid::new_v4(),
            scene_revision: 1,
            target_id: "pc".to_owned(),
            target_session: 1,
            remaining_budget_ms: Some(u64::MAX),
        };
        let ctx = wire.into_action_context();
        let rem = ctx.remaining_budget().expect("clamped deadline present");
        assert!(rem <= Duration::from_millis(MAX_WIRE_ACTION_BUDGET_MS));
    }
}
