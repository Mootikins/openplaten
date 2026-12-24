//! `cyd-hub` — Rust Hub daemon, 2-round authenticated USB COBS+CBOR per-deck session actor,
//! transactional scene sender, multi-target router, and hardened loopback Control API.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§2, §4, §5, §7, §8.2, §9, §10).

pub mod api;
pub mod config;
pub mod lua_bridge;
pub mod remote_agent;
pub mod router;
pub mod scene;
pub mod serial;
pub mod session;
pub mod tls;
pub mod ws_deck;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cyd_agent::{AgentCommand, AgentResponse};
use cyd_protocol::{ActiveTransport, WidgetDelta};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use api::{build_router, build_router_with_options, build_router_with_port};
pub use config::{
    ApiToken, ConfigError, DEFAULT_BIND_ADDR, DEFAULT_DECK_IDLE_READ_TIMEOUT,
    DEFAULT_DECK_PING_INTERVAL, HubConfig, HubFileConfig, PairedAgent, PairedAgentFileEntry,
    PairedDevice, PairedDeviceFileEntry, validate_flasher_origin,
};
pub use lua_bridge::{HubLuaBridge, load_scripts_from_dir};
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

/// Default interval for pushing live host CPU/RAM telemetry `WidgetPatch` updates to decks.
pub const DEFAULT_TELEMETRY_PATCH_INTERVAL: Duration = Duration::from_secs(2);

/// Hardcoded insecure PSK used ONLY when `--dev-bench-device <id>` is explicitly passed
/// for local hardware bench bring-up (never enabled by default).
pub const DEV_BENCH_PSK: &str = "cyd-deck-dev-bench-psk-012345678";

/// Graceful join timeout for supervised USB session tasks during Hub shutdown.
const USB_SUPERVISOR_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Serve the hardened loopback Control API on `listener` (enforcing exact bound port on `Host`)
/// until `cancel` is triggered.
pub async fn serve_control_api(
    listener: TcpListener,
    state: Arc<HubState>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    serve_control_api_with_web_dir(listener, state, None, cancel).await
}

/// Serve the hardened loopback Control API plus optional static Config SPA files from `web_dir`.
pub async fn serve_control_api_with_web_dir(
    listener: TcpListener,
    state: Arc<HubState>,
    web_dir: Option<PathBuf>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let bound_port = listener.local_addr()?.port();
    let app = build_router_with_options(state, Some(bound_port), web_dir);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            cancel.cancelled().await;
        })
        .await
}

/// Spawn a lightweight background loop that queries `AgentCommand::GetStats` on the active target
/// every `interval` and pushes coalesced `gauge_cpu` / `gauge_ram` [`cyd_protocol::WidgetPatch`]
/// updates to every connected authenticated deck session.
#[must_use]
pub fn spawn_telemetry_patch_loop(
    state: Arc<HubState>,
    interval: Duration,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let poll_every = interval.max(Duration::from_millis(50));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(poll_every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // skip immediate tick at t=0

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if state.active_device_count() == 0 {
                        continue;
                    }
                    let scene_rev = state.scene_snapshot().revision;
                    let deadline = Some(SystemTime::now() + Duration::from_secs(2));
                    let Ok(ctx) = state.targets().resolve_action_context(
                        "hub-telemetry",
                        scene_rev,
                        None,
                        deadline,
                    ) else {
                        continue;
                    };
                    if let Ok(AgentResponse::Stats(stats)) =
                        state.targets().dispatch(&ctx, AgentCommand::GetStats).await
                    {
                        let cpu_pct = stats.cpu_usage_percent.clamp(0.0, 100.0);
                        let cpu_val = (cpu_pct * 10.0).round() as i32;

                        let (ram_val, ram_sub) = if stats.memory_total_bytes > 0 {
                            let used_u128 = u128::from(stats.memory_used_bytes);
                            let total_u128 = u128::from(stats.memory_total_bytes);
                            let permille = (used_u128.saturating_mul(1000) + (total_u128 / 2))
                                .checked_div(total_u128)
                                .unwrap_or(0)
                                .min(1000);
                            let ram_val = i32::try_from(permille).unwrap_or(1000);
                            let used_gb = f64::from(
                                u32::try_from(stats.memory_used_bytes / (1024 * 1024))
                                    .unwrap_or(u32::MAX),
                            ) / 1024.0;
                            let total_gb = f64::from(
                                u32::try_from(stats.memory_total_bytes / (1024 * 1024))
                                    .unwrap_or(u32::MAX),
                            ) / 1024.0;
                            (ram_val, format!("{used_gb:.1}/{total_gb:.0} GB"))
                        } else {
                            (0, "0/0 GB".to_owned())
                        };

                        let deltas = [
                            WidgetDelta {
                                widget_id: "gauge_cpu".to_owned(),
                                label: None,
                                sublabel: Some(format!("{cpu_pct:.0}%")),
                                bg_rgb: None,
                                fg_rgb: None,
                                value: Some(cpu_val.clamp(0, 1000)),
                                sparkline_push: None,
                                img_hash16: None,
                                active: None,
                                visible: None,
                                enabled: None,
                            },
                            WidgetDelta {
                                widget_id: "gauge_ram".to_owned(),
                                label: None,
                                sublabel: Some(ram_sub),
                                bg_rgb: None,
                                fg_rgb: None,
                                value: Some(ram_val.clamp(0, 1000)),
                                sparkline_push: None,
                                img_hash16: None,
                                active: None,
                                visible: None,
                                enabled: None,
                            },
                        ];
                        let _ = state.broadcast_widget_patch(&deltas);
                    }
                }
            }
        }
    })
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
