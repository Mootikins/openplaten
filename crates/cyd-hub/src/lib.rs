//! `cyd-hub` — Rust Hub daemon, 2-round authenticated USB COBS+CBOR per-deck session actor,
//! transactional scene sender, multi-target router, and hardened loopback Control API.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§2, §4, §5, §7, §8.2, §9, §10).

pub mod api;
pub mod config;
pub mod remote_agent;
pub mod router;
pub mod scene;
pub mod serial;
pub mod session;
pub mod tls;
pub mod ws_deck;

use std::sync::Arc;
use std::time::Duration;

use cyd_protocol::ActiveTransport;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use api::{build_router, build_router_with_port};
pub use config::{
    ApiToken, ConfigError, DEFAULT_BIND_ADDR, DEFAULT_DECK_IDLE_READ_TIMEOUT,
    DEFAULT_DECK_PING_INTERVAL, HubConfig, HubFileConfig, PairedAgent, PairedAgentFileEntry,
    PairedDevice, PairedDeviceFileEntry, validate_flasher_origin,
};
pub use remote_agent::{
    AgentWireMsg, DEFAULT_REMOTE_AGENT_RPC_TIMEOUT, DOMAIN_AGENT_CLIENT_AUTH,
    DOMAIN_AGENT_HUB_AUTH, MAX_AGENT_WS_MESSAGE, MAX_INFLIGHT_RPCS, REMOTE_AGENT_HANDSHAKE_TIMEOUT,
    REMOTE_AGENT_PING_INTERVAL, REMOTE_AGENT_READ_TIMEOUT, RemoteAgentError, RemoteAgentTarget,
    WireActionContext, agent_websocket_config, connect_remote_agent, run_remote_agent_ws_session,
};
pub use router::{
    LocalAgentTarget, PER_TARGET_RELEASE_TIMEOUT, RouterError, TargetAgent, TargetInfo,
    TargetRegistry,
};
pub use scene::{
    ButtonAction, DEFAULT_LONG_PRESS_MS, DEFAULT_SCREEN_H, DEFAULT_SCREEN_W, MAX_RGB_COLOR,
    MAX_SCENE_BYTES, MAX_SCENE_DOCUMENT_BYTES, MAX_TABS_PER_SCENE, MAX_WIDGETS_PER_TAB,
    SceneDocument, SceneError, TabDef, TabScope, WIRE_SCENE_SCHEMA_VERSION, WidgetDef, WidgetKind,
    WireSceneDocument, WireTab, WireWidget, build_scene_transfer, build_scene_transfer_messages,
    decode_wire_scene_cbor, default_phase1b_scene, encode_scene_cbor,
};
pub use serial::{
    DEFAULT_RELEASE_TTL_SECS, DEFAULT_USB_BAUD_RATE, ESP32_S3_USB_PID, ESP32_S3_USB_VID,
    MAX_ACTIVE_LEASES, MAX_RELEASE_TTL_SECS, MIN_RELEASE_TTL_SECS, PortReservationGuard,
    SERIAL_CLOSE_WAIT_TIMEOUT, SerialError, SerialLeaseManager, SerialReleaseOutcome, UsbCandidate,
    UsbSessionGuard, clamp_release_ttl, normalize_port_name, open_usb_serial, scan_usb_candidates,
};
pub use session::{
    DEFAULT_ACTION_DEADLINE, DEFAULT_HANDSHAKE_TIMEOUT, DeviceSnapshot, HUB_SUPPORTED_CAPS,
    HubState, LatencyStats, SLIDER_IDLE_TIMEOUT, SessionControlError, SessionError, SessionOutcome,
    UNIFORM_AUTH_REJECT_REASON, run_deck_session, run_deck_session_with_port,
};
pub use tls::{
    HubTlsIdentity, TlsError, build_pinned_client_config, format_fingerprint_colon_hex,
    parse_fingerprint_hex,
};
pub use ws_deck::{
    MAX_CONCURRENT_WSS_CONNS, WSS_AGENT_PATH, WSS_DECK_PATH, accept_wss_deck_connection,
    deck_websocket_config, run_ws_deck_session, serve_wss_deck_listener, serve_wss_hub_listener,
};

/// Default polling interval for the USB serial candidate scanner.
pub const USB_SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Graceful join timeout for supervised USB session tasks during Hub shutdown.
const USB_SUPERVISOR_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Serve the hardened loopback Control API on `listener` (enforcing exact bound port on `Host`)
/// until `cancel` is triggered.
pub async fn serve_control_api(
    listener: TcpListener,
    state: Arc<HubState>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let bound_port = listener.local_addr()?.port();
    let app = build_router_with_port(state, Some(bound_port));
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            cancel.cancelled().await;
        })
        .await
}

/// Continuously supervise USB serial ports (either an explicit `explicit_port` or VID/PID
/// `303A:1001` candidates when `serial_scan_enabled` is true) inside a supervised [`JoinSet`].
///
/// Guarantees:
/// - Atomically checks `is_released` & reserves each port via [`SerialLeaseManager::try_reserve_port`]
///   before opening inside `spawn_blocking` (aborting immediately if cancelled mid-open).
/// - RAII [`PortReservationGuard`] releases the port reservation even if a session task panics.
/// - Graceful shutdown drains and joins all active session tasks so stuck-key cleanup finishes.
async fn run_supervised_usb_port(
    state: Arc<HubState>,
    port_name: String,
    reservation: PortReservationGuard,
    cancel: CancellationToken,
) {
    let _reservation = reservation;
    let open_path = port_name.clone();
    let open_handle = tokio::task::spawn_blocking(move || open_usb_serial(&open_path));

    let open_res = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        res = open_handle => res,
    };

    match open_res {
        Ok(Ok(stream)) => {
            if cancel.is_cancelled() || state.serial_leases().is_released(None, Some(&port_name)) {
                drop(stream);
                return;
            }
            tracing::info!(port = %port_name, "opened USB serial candidate");
            match run_deck_session_with_port(
                stream,
                ActiveTransport::Usb,
                Some(port_name.clone()),
                state,
                cancel,
            )
            .await
            {
                Ok(outcome) => {
                    tracing::info!(port = %port_name, ?outcome, "USB deck session ended");
                }
                Err(err) => {
                    tracing::debug!(port = %port_name, error = %err, "USB deck session failed");
                }
            }
        }
        Ok(Err(err)) => {
            tracing::debug!(port = %port_name, error = %err, "failed to open USB candidate");
        }
        Err(err) => {
            tracing::warn!(port = %port_name, error = %err, "USB open blocking task failed");
        }
    }
}

pub async fn run_usb_supervisor(
    state: Arc<HubState>,
    explicit_port: Option<String>,
    cancel: CancellationToken,
) {
    let mut sessions: JoinSet<()> = JoinSet::new();

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let candidates: Vec<String> = if let Some(ref port) = explicit_port {
            vec![port.clone()]
        } else if state.config().serial_scan_enabled {
            match tokio::task::spawn_blocking(scan_usb_candidates).await {
                Ok(Ok(found)) => found.into_iter().map(|c| c.port_name).collect(),
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "USB serial scan failed");
                    Vec::new()
                }
                Err(err) => {
                    tracing::debug!(error = %err, "USB serial scan task failed");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        for port_name in candidates {
            let Some(reservation) = state.serial_leases().try_reserve_port(&port_name) else {
                continue;
            };
            sessions.spawn(run_supervised_usb_port(
                Arc::clone(&state),
                port_name,
                reservation,
                cancel.clone(),
            ));
        }

        let sleep = tokio::time::sleep(USB_SCAN_INTERVAL);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                res = sessions.join_next(), if !sessions.is_empty() => {
                    if let Some(Err(join_err)) = res {
                        tracing::error!(error = %join_err, "supervised USB session task panicked");
                    }
                }
                () = &mut sleep => break,
            }
        }
    }

    let drain = async {
        while let Some(res) = sessions.join_next().await {
            if let Err(join_err) = res {
                tracing::error!(error = %join_err, "supervised USB session task panicked during shutdown");
            }
        }
    };
    if tokio::time::timeout(USB_SUPERVISOR_SHUTDOWN_TIMEOUT, drain)
        .await
        .is_err()
    {
        tracing::warn!("timed out draining supervised USB sessions; aborting remaining tasks");
        sessions.abort_all();
        while sessions.join_next().await.is_some() {}
    }
}
