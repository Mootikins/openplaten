//! `cyd-hub` — Rust Hub daemon, 2-round authenticated USB COBS+CBOR per-deck session actor,
//! transactional scene sender, multi-target router, and hardened loopback Control API.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§2, §4, §5, §7, §8.2, §9, §10).

pub mod api;
pub mod assets;
pub mod config;
pub mod lua_bridge;
pub mod remote_agent;
pub mod router;
pub mod scene;
pub mod serial;
pub mod session;
pub mod store;
pub mod tls;
pub mod ws_deck;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use cyd_agent::{ActionContext, AgentCommand, AgentResponse};
use cyd_assets::ResizeMode;
use cyd_protocol::{ActiveTransport, AssetFormat, AssetTarget, MAX_LABEL_LEN, WidgetDelta};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use api::{
    MAX_API_BODY_BYTES, MAX_ASSET_API_BODY_BYTES, SPA_CONTENT_SECURITY_POLICY, build_router,
    build_router_with_options, build_router_with_port,
};
pub use assets::{
    AssetMetadata, DEFAULT_ASSET_MAX_DIM, HubAssetError, HubAssetStore, IngestAssetOptions,
    MAX_ENCODED_ASSET_BYTES, MAX_HUB_ASSET_UPLOAD_BYTES, parse_asset_format, parse_asset_target,
    parse_hash16_hex,
};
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
    HubPairingInfo, HubState, LatencyStats, MAX_CONCURRENT_TRANSCODES,
    MAX_DEVICE_KNOWN_ASSET_BYTES, MAX_DEVICE_KNOWN_ASSETS, MAX_TOAST_DURATION_MS,
    MIN_TOAST_DURATION_MS, SLIDER_IDLE_TIMEOUT, SceneUpdateError, SessionControlError,
    SessionError, SessionOutcome, UNIFORM_AUTH_REJECT_REASON, run_deck_session,
    run_deck_session_with_port,
};
pub use store::{
    ASSETS_DIR_NAME, DEVICES_FILE_NAME, DEVICES_SCHEMA_VERSION, HubStore, MAX_PERSISTED_ASSETS,
    MAX_PERSISTED_ASSETS_TOTAL_BYTES, MAX_STORE_FILE_BYTES, PairedDeviceMeta, SCENE_FILE_NAME,
    StoreError, atomic_write_bytes, atomic_write_json,
};
pub use tls::{
    HubTlsIdentity, TlsError, build_pinned_client_config, detect_lan_san_hosts,
    encode_leaf_cert_pem, format_fingerprint_colon_hex, parse_fingerprint_hex,
};
pub use ws_deck::{
    MAX_CONCURRENT_WSS_CONNS, WSS_AGENT_PATH, WSS_DECK_PATH, accept_wss_deck_connection,
    deck_websocket_config, run_ws_deck_session, serve_wss_deck_listener, serve_wss_hub_listener,
};

/// Default polling interval for the USB serial candidate scanner.
pub const USB_SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Default interval for pushing live host CPU/RAM telemetry `WidgetPatch` updates to
/// connected decks.
pub const DEFAULT_TELEMETRY_PATCH_INTERVAL: Duration = Duration::from_secs(2);

/// Fast polling interval for change-only bidirectional Windows/OS master volume & mute sync.
pub const VOLUME_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Polling interval for OS SMTC Now Playing metadata & album art updates.
pub const NOW_PLAYING_POLL_INTERVAL: Duration = Duration::from_millis(1500);

/// Window after a user drags a master volume slider during which telemetry polling skips
/// patching the slider so the Hub never fights the user's finger.
pub const VOLUME_DRAG_SUPPRESS_WINDOW: Duration = Duration::from_millis(600);

/// Target width/height (in pixels) for transcoded SMTC album art thumbnails (`96×96` RGB565).
const ALBUM_ART_DIM: u16 = 96;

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

/// All-zero 16-byte `img_hash16` sentinel telling firmware to clear cached album art on a widget.
const CLEAR_IMG_HASH16: [u8; 16] = [0u8; 16];

#[derive(Debug, Default)]
struct TelemetrySyncCache {
    vol_permille: Option<i32>,
    muted: Option<bool>,
    target_id: Option<String>,
    scene_rev: Option<u64>,
    applied_sessions: Vec<(u64, Option<u64>)>,
}

impl TelemetrySyncCache {
    fn sync_session_context(
        &mut self,
        current_applied_sessions: Vec<(u64, Option<u64>)>,
        target_id: &str,
        scene_rev: u64,
    ) {
        if current_applied_sessions != self.applied_sessions
            || self.target_id.as_deref() != Some(target_id)
            || self.scene_rev != Some(scene_rev)
        {
            self.vol_permille = None;
            self.muted = None;
            self.target_id = Some(target_id.to_owned());
            self.scene_rev = Some(scene_rev);
            self.applied_sessions = current_applied_sessions;
        }
    }
}

#[derive(Debug, Default)]
struct NowPlayingSyncCache {
    now_playing_key: Option<(String, String, bool, Option<[u8; 32]>)>,
    had_album_art: bool,
    thumb_sha256: Option<[u8; 32]>,
    thumb_hash16: Option<[u8; 16]>,
    target_id: Option<String>,
    scene_rev: Option<u64>,
    applied_sessions: Vec<(u64, Option<u64>)>,
}

impl NowPlayingSyncCache {
    fn sync_session_context(
        &mut self,
        current_applied_sessions: Vec<(u64, Option<u64>)>,
        target_id: &str,
        scene_rev: u64,
    ) {
        if current_applied_sessions != self.applied_sessions
            || self.target_id.as_deref() != Some(target_id)
            || self.scene_rev != Some(scene_rev)
        {
            self.now_playing_key = None;
            self.target_id = Some(target_id.to_owned());
            self.scene_rev = Some(scene_rev);
            self.applied_sessions = current_applied_sessions;
        }
    }
}

/// RAII single-flight guard ensuring `smtc_in_flight` resets even on panic or cancellation.
struct SingleFlightGuard(Arc<AtomicBool>);

impl Drop for SingleFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn resolve_telemetry_context(
    state: &HubState,
    cache: &mut TelemetrySyncCache,
) -> Option<(Arc<SceneDocument>, ActionContext)> {
    let current_applied_sessions = state.active_applied_sessions();
    if current_applied_sessions.is_empty() {
        cache.applied_sessions.clear();
        return None;
    }
    let scene_doc = state.scene_snapshot();
    let scene_rev = scene_doc.revision;
    let deadline = Some(SystemTime::now() + Duration::from_secs(2));
    let ctx = state
        .targets()
        .resolve_action_context("hub-telemetry", scene_rev, None, deadline)
        .ok()?;
    cache.sync_session_context(current_applied_sessions, &ctx.target_id, scene_rev);
    Some((scene_doc, ctx))
}

fn sanitize_media_text(raw: &str, max_bytes: usize) -> String {
    let mut cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
    }
    cleaned
}

fn empty_widget_delta(widget_id: String) -> WidgetDelta {
    WidgetDelta {
        widget_id,
        label: None,
        sublabel: None,
        bg_rgb: None,
        fg_rgb: None,
        value: None,
        sparkline_push: None,
        img_hash16: None,
        active: None,
        visible: None,
        enabled: None,
    }
}

async fn poll_and_push_stats(state: &HubState, ctx: &ActionContext) {
    let Ok(AgentResponse::Stats(host_stats)) =
        state.targets().dispatch(ctx, AgentCommand::GetStats).await
    else {
        return;
    };

    let cpu_pct = if host_stats.cpu_usage_percent.is_finite() {
        host_stats.cpu_usage_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let cpu_val = (cpu_pct * 10.0).round() as i32;

    let (ram_val, ram_sub) = if host_stats.memory_total_bytes > 0 {
        let used_u128 = u128::from(host_stats.memory_used_bytes);
        let total_u128 = u128::from(host_stats.memory_total_bytes);
        let permille = (used_u128.saturating_mul(1000) + (total_u128 / 2))
            .checked_div(total_u128)
            .unwrap_or(0)
            .min(1000);
        let ram_val = i32::try_from(permille).unwrap_or(1000);
        let ram_pct = (ram_val + 5) / 10;
        (ram_val, format!("{ram_pct}%"))
    } else {
        (0, "0%".to_owned())
    };

    let mut cpu_delta = empty_widget_delta("gauge_cpu".to_owned());
    cpu_delta.sublabel = Some(format!("{cpu_pct:.0}%"));
    cpu_delta.value = Some(cpu_val.clamp(0, 1000));

    let mut ram_delta = empty_widget_delta("gauge_ram".to_owned());
    ram_delta.sublabel = Some(ram_sub);
    ram_delta.value = Some(ram_val.clamp(0, 1000));

    let _ = state.broadcast_widget_patch(&[cpu_delta, ram_delta]);
}

async fn poll_and_push_volume(
    state: &HubState,
    scene_doc: &SceneDocument,
    ctx: &ActionContext,
    cache: &mut TelemetrySyncCache,
) {
    let Ok(AgentResponse::Volume(vol)) = state
        .targets()
        .dispatch(ctx, AgentCommand::GetMasterVolume)
        .await
    else {
        return;
    };

    let mut vol_deltas: Vec<WidgetDelta> = Vec::new();

    if let Some(level) = vol.level_0_to_1000 {
        let val = i32::from(level.min(1000));
        if state.master_volume_recently_dragged(VOLUME_DRAG_SUPPRESS_WINDOW) {
            // Clear cached level so the very first tick after the drag window
            // always reconciles failed/reverted drags back to OS truth.
            cache.vol_permille = None;
        } else if cache.vol_permille != Some(val) {
            let pct = (val + 5) / 10;
            let sublabel = format!("{pct}%");
            for widget_id in scene_doc.master_volume_widget_ids() {
                let mut delta = empty_widget_delta(widget_id);
                delta.sublabel = Some(sublabel.clone());
                delta.value = Some(val);
                vol_deltas.push(delta);
            }
            cache.vol_permille = Some(val);
        }
    }

    if let Some(muted) = vol.muted
        && cache.muted != Some(muted)
    {
        let mut mute_delta = empty_widget_delta("btn_mute".to_owned());
        mute_delta.active = Some(muted);
        vol_deltas.push(mute_delta);
        if scene_doc.has_widget("btn_util_mute") {
            let mut util_mute = empty_widget_delta("btn_util_mute".to_owned());
            util_mute.active = Some(muted);
            vol_deltas.push(util_mute);
        }
        cache.muted = Some(muted);
    }

    if !vol_deltas.is_empty() {
        let _ = state.broadcast_widget_patch(&vol_deltas);
    }
}

async fn transcode_album_art_cached(
    state: &Arc<HubState>,
    thumb_bytes: Vec<u8>,
    thumb_sha256: [u8; 32],
    cache: &mut NowPlayingSyncCache,
) -> Option<[u8; 16]> {
    if cache.thumb_sha256 == Some(thumb_sha256)
        && let Some(hash16) = cache.thumb_hash16
        && state.assets().get_by_hash16(&hash16).is_some()
    {
        return Some(hash16);
    }

    let Ok(_permit) = state.acquire_transcode_permit().await else {
        return None;
    };
    let assets = Arc::clone(state.assets());
    let ingested = tokio::task::spawn_blocking(move || {
        assets.ingest(
            &thumb_bytes,
            &IngestAssetOptions {
                max_width: ALBUM_ART_DIM,
                max_height: ALBUM_ART_DIM,
                mime: None,
                format: Some(AssetFormat::Rgb565),
                target: AssetTarget::Psram,
                resize_mode: ResizeMode::Cover,
            },
        )
    })
    .await;

    match ingested {
        Ok(Ok(meta)) => {
            if let Ok(hash16) = parse_hash16_hex(&meta.hash16_hex) {
                cache.thumb_sha256 = Some(thumb_sha256);
                cache.thumb_hash16 = Some(hash16);
                return Some(hash16);
            }
            None
        }
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "SMTC album art transcode skipped");
            None
        }
        Err(err) => {
            tracing::debug!(error = %err, "SMTC album art blocking task failed");
            None
        }
    }
}

fn build_now_playing_deltas(
    scene_doc: &SceneDocument,
    media_ids: Vec<String>,
    title: &str,
    artist: &str,
    img_hash16: Option<[u8; 16]>,
    is_playing: bool,
) -> Vec<WidgetDelta> {
    let mut deltas = Vec::with_capacity(media_ids.len() + 1);
    for widget_id in media_ids {
        let mut card = empty_widget_delta(widget_id);
        card.label = Some(title.to_owned());
        card.sublabel = Some(artist.to_owned());
        card.img_hash16 = img_hash16;
        card.active = Some(is_playing);
        deltas.push(card);
    }
    if scene_doc.has_widget("btn_play_pause") {
        let mut play_btn = empty_widget_delta("btn_play_pause".to_owned());
        play_btn.active = Some(is_playing);
        deltas.push(play_btn);
    }
    deltas
}

async fn poll_and_push_now_playing(state: &Arc<HubState>, cache: &mut NowPlayingSyncCache) {
    let current_applied_sessions = state.active_applied_sessions();
    if current_applied_sessions.is_empty() {
        cache.applied_sessions.clear();
        return;
    }
    let scene_doc = state.scene_snapshot();
    let media_ids = scene_doc.media_card_widget_ids();
    if media_ids.is_empty() {
        return;
    }
    let scene_rev = scene_doc.revision;
    let deadline = Some(SystemTime::now() + Duration::from_secs(2));
    let Ok(ctx) =
        state
            .targets()
            .resolve_action_context("hub-telemetry", scene_rev, None, deadline)
    else {
        return;
    };
    cache.sync_session_context(current_applied_sessions, &ctx.target_id, scene_rev);

    let Ok(AgentResponse::NowPlaying(maybe_np)) = state
        .targets()
        .dispatch(&ctx, AgentCommand::GetNowPlaying)
        .await
    else {
        return;
    };

    match maybe_np {
        Some(np) => {
            let raw_title = sanitize_media_text(&np.title, MAX_LABEL_LEN);
            let title = if raw_title.is_empty() {
                "Now Playing".to_owned()
            } else {
                raw_title
            };
            let raw_artist = sanitize_media_text(&np.artist, MAX_LABEL_LEN);
            let artist = if raw_artist.is_empty() {
                let raw_album = sanitize_media_text(&np.album, MAX_LABEL_LEN);
                if raw_album.is_empty() {
                    "Windows Media".to_owned()
                } else {
                    raw_album
                }
            } else {
                raw_artist
            };

            let thumb_bytes = np.thumbnail_bytes.filter(|b| !b.is_empty());
            let thumb_sha256 = thumb_bytes
                .as_ref()
                .map(|b| -> [u8; 32] { Sha256::digest(b).into() });

            let key = (title.clone(), artist.clone(), np.is_playing, thumb_sha256);
            if cache.now_playing_key.as_ref() == Some(&key) {
                return;
            }

            let transcoded_hash16 = match (thumb_bytes, thumb_sha256) {
                (Some(bytes), Some(digest)) => {
                    transcode_album_art_cached(state, bytes, digest, cache).await
                }
                _ => None,
            };

            let art_transcode_failed = thumb_sha256.is_some() && transcoded_hash16.is_none();
            let img_hash16 = match transcoded_hash16 {
                Some(h) => {
                    cache.had_album_art = true;
                    Some(h)
                }
                None if cache.had_album_art => {
                    cache.had_album_art = false;
                    Some(CLEAR_IMG_HASH16)
                }
                None => None,
            };

            let deltas = build_now_playing_deltas(
                &scene_doc,
                media_ids,
                &title,
                &artist,
                img_hash16,
                np.is_playing,
            );
            let _ = state.broadcast_widget_patch(&deltas);
            cache.now_playing_key = (!art_transcode_failed).then_some(key);
        }
        None => {
            if cache.now_playing_key.take().is_some() {
                cache.had_album_art = false;
                let deltas = build_now_playing_deltas(
                    &scene_doc,
                    media_ids,
                    "Nothing Playing",
                    "Windows Media",
                    Some(CLEAR_IMG_HASH16),
                    false,
                );
                let _ = state.broadcast_widget_patch(&deltas);
            }
        }
    }
}

/// Spawn a lightweight background loop that pushes:
/// - Host CPU/RAM telemetry (`AgentCommand::GetStats`) every `interval` (default `2000 ms`),
/// - Fast change-only bidirectional master volume & mute sync (`AgentCommand::GetMasterVolume`)
///   every [`VOLUME_POLL_INTERVAL`] (`250 ms`) with [`VOLUME_DRAG_SUPPRESS_WINDOW`] (`600 ms`)
///   drag suppression, and
/// - Non-stalling Windows SMTC Now Playing + SHA-256-cached `96×96` RGB565 album art
///   (`AgentCommand::GetNowPlaying`) every [`NOW_PLAYING_POLL_INTERVAL`] (`1500 ms`) in a
///   single-flight spawned task so slow SMTC queries never delay the 250 ms volume ticker.
#[must_use]
pub fn spawn_telemetry_patch_loop(
    state: Arc<HubState>,
    interval: Duration,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let stats_every = interval.max(Duration::from_millis(50));
    let vol_every = VOLUME_POLL_INTERVAL.min(stats_every);
    let media_every = if stats_every < NOW_PLAYING_POLL_INTERVAL {
        (stats_every.saturating_mul(2)).max(Duration::from_millis(100))
    } else {
        NOW_PLAYING_POLL_INTERVAL
    };

    tokio::spawn(async move {
        let mut stats_ticker = tokio::time::interval(stats_every);
        stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        stats_ticker.tick().await; // skip immediate tick at t=0

        let mut vol_ticker = tokio::time::interval(vol_every);
        vol_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        vol_ticker.tick().await; // skip immediate tick at t=0

        let mut media_ticker = tokio::time::interval(media_every);
        media_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        media_ticker.tick().await; // skip immediate tick at t=0

        let mut cache = TelemetrySyncCache::default();
        let smtc_cache = Arc::new(tokio::sync::Mutex::new(NowPlayingSyncCache::default()));
        let smtc_in_flight = Arc::new(AtomicBool::new(false));

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = stats_ticker.tick() => {
                    if let Some((_scene_doc, ctx)) = resolve_telemetry_context(&state, &mut cache) {
                        poll_and_push_stats(&state, &ctx).await;
                    }
                }
                _ = vol_ticker.tick() => {
                    if let Some((scene_doc, ctx)) = resolve_telemetry_context(&state, &mut cache) {
                        poll_and_push_volume(&state, &scene_doc, &ctx, &mut cache).await;
                    }
                }
                _ = media_ticker.tick() => {
                    if smtc_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let guard = SingleFlightGuard(Arc::clone(&smtc_in_flight));
                        let smtc_state = Arc::clone(&state);
                        let smtc_cache_clone = Arc::clone(&smtc_cache);
                        let smtc_cancel = cancel.clone();
                        tokio::spawn(async move {
                            let _guard = guard;
                            tokio::select! {
                                biased;
                                () = smtc_cancel.cancelled() => {}
                                () = async {
                                    let mut np_cache = smtc_cache_clone.lock().await;
                                    poll_and_push_now_playing(&smtc_state, &mut np_cache).await;
                                } => {}
                            }
                        });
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
