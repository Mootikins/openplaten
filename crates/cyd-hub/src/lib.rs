//! `cyd-hub` — Rust Hub daemon, 2-round authenticated USB COBS+CBOR per-deck session actor,
//! transactional scene sender, multi-target router, and hardened loopback Control API.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§2, §4, §5, §7, §8.2, §9, §10).

pub mod api;
pub mod assets;
pub mod config;
pub mod lua_bridge;
pub mod meta_widgets;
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
pub use cyd_assets::{IconSearchItem, IconSearchResult, IconSpec};
pub use lua_bridge::{HubLuaBridge, load_scripts_from_dir};
pub use meta_widgets::{
    BUILTIN_META_WIDGET_IDS, MAX_TEMPLATE_DESCRIPTION_LEN, MAX_TEMPLATE_LUA_CODE_BYTES,
    MAX_USER_META_WIDGETS, MetaWidgetError, MetaWidgetSource, MetaWidgetTemplate,
    builtin_media_player_template, builtin_meta_widgets, builtin_sys_monitor_template,
    builtin_volume_strip_template, from_lua_template, generate_lua_code, instantiate_template,
    is_builtin_meta_widget_id, validate_meta_widget_id, validate_meta_widget_template,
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
    ButtonAction, CompositeNode, CompositeNodeKind, DEFAULT_LONG_PRESS_MS, DEFAULT_SCREEN_H,
    DEFAULT_SCREEN_W, MAX_COMPOSITE_DEPTH, MAX_COMPOSITE_NODES_PER_TAB, MAX_NODE_GAP_PX,
    MAX_NODE_GROW, MAX_NODE_H_PX, MAX_NODE_PAD_PX, MAX_NODE_W_PX, MAX_NODES_PER_COMPOSITE,
    MAX_RGB_COLOR, MAX_SCENE_BYTES, MAX_SCENE_DOCUMENT_BYTES, MAX_TABS_PER_SCENE,
    MAX_WIDGETS_PER_TAB, SceneDocument, SceneError, TabDef, TabScope, WIRE_SCENE_SCHEMA_VERSION,
    WidgetDef, WidgetKind, WireNode, WireSceneDocument, WireTab, WireWidget, build_scene_transfer,
    build_scene_transfer_messages, decode_wire_scene_cbor, default_phase1b_scene,
    encode_scene_cbor,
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
    MIN_TOAST_DURATION_MS, PROVISION_NET_TIMEOUT, SLIDER_IDLE_TIMEOUT, SceneUpdateError,
    SessionControlError, SessionError, SessionOutcome, UNIFORM_AUTH_REJECT_REASON,
    resolve_scene_icons, run_deck_session, run_deck_session_with_port,
};
pub use store::{
    ASSETS_DIR_NAME, DEVICES_FILE_NAME, DEVICES_SCHEMA_VERSION, HubStore, MAX_PERSISTED_ASSETS,
    MAX_PERSISTED_ASSETS_TOTAL_BYTES, MAX_STORE_FILE_BYTES, META_WIDGETS_FILE_NAME,
    META_WIDGETS_SCHEMA_VERSION, PairedDeviceMeta, SCENE_FILE_NAME, StoreError, atomic_write_bytes,
    atomic_write_json,
};
pub use tls::{
    HubTlsIdentity, TlsError, build_pinned_client_config, build_suggested_wss_urls,
    detect_lan_san_hosts, encode_leaf_cert_pem, format_fingerprint_colon_hex,
    parse_fingerprint_hex,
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

/// Local interpolation interval for smooth 1-second `media_prog` playback bar ticks
/// between SMTC truth polls.
pub const MEDIA_PROGRESS_TICK_INTERVAL: Duration = Duration::from_secs(1);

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

/// Independent sync cache for Hub-local wall-clock time so `clock_time` / `clock_date` still
/// tick in `--mode hub` even when zero OS Agents are registered.
#[derive(Debug, Default)]
struct LocalClockSyncCache {
    last_clock: Option<(String, String)>,
    scene_rev: Option<u64>,
    applied_sessions: Vec<(u64, Option<u64>)>,
}

impl LocalClockSyncCache {
    fn sync_session_context(
        &mut self,
        current_applied_sessions: Vec<(u64, Option<u64>)>,
        scene_rev: u64,
    ) {
        if current_applied_sessions != self.applied_sessions || self.scene_rev != Some(scene_rev) {
            self.last_clock = None;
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
    last_prog_permille: Option<i32>,
    anchored: Option<(u64, u64, std::time::Instant, bool)>,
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
            self.last_prog_permille = None;
            self.anchored = None;
            self.target_id = Some(target_id.to_owned());
            self.scene_rev = Some(scene_rev);
            self.applied_sessions = current_applied_sessions;
        }
    }
}

/// Compute normalized `0..=1000` media progress permille from optional SMTC timeline fields.
///
/// When `duration_ms` is `None` or `0` (live stream or player without timeline support), falls
/// back to `1000` while playing and `0` when paused/stopped.
#[must_use]
fn compute_media_progress_permille(
    position_ms: Option<u64>,
    duration_ms: Option<u64>,
    is_playing: bool,
) -> i32 {
    match duration_ms {
        Some(dur) if dur > 0 => {
            let pos = position_ms.unwrap_or(0).min(dur);
            (((u128::from(pos) * 1000) / u128::from(dur)) as i32).clamp(0, 1000)
        }
        _ => {
            if is_playing {
                1000
            } else {
                0
            }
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

fn format_clock_strings(
    hour: u16,
    minute: u16,
    wday_0_sun: u16,
    month_1_jan: u16,
    day: u16,
) -> (String, String) {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let day_name = DAYS[usize::from(wday_0_sun % 7)];
    let month_idx = usize::from(month_1_jan.saturating_sub(1).min(11));
    let month_name = MONTHS[month_idx];
    let time_str = format!("{:02}:{:02}", hour.min(23), minute.min(59));
    let date_str = format!("{day_name}, {month_name} {}", day.clamp(1, 31));
    (time_str, date_str)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn local_wall_clock_strings() -> (String, String) {
    #[repr(C)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }

    let mut st = SystemTimeWin {
        year: 0,
        month: 1,
        day_of_week: 0,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    // SAFETY: `st` is a valid, aligned `SYSTEMTIME` struct passed to `GetLocalTime`.
    unsafe { GetLocalTime(&raw mut st) };
    format_clock_strings(st.hour, st.minute, st.day_of_week, st.month, st.day)
}

#[cfg(not(windows))]
#[allow(unsafe_code)]
fn local_wall_clock_strings() -> (String, String) {
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `now` and `tm` are valid stack-allocated pointers passed to thread-safe POSIX `localtime_r`.
    unsafe {
        libc::time(&raw mut now);
        libc::localtime_r(&raw const now, &raw mut tm);
    }
    let hour = u16::try_from(tm.tm_hour).unwrap_or(0);
    let minute = u16::try_from(tm.tm_min).unwrap_or(0);
    let wday = u16::try_from(tm.tm_wday).unwrap_or(0);
    let month = u16::try_from(tm.tm_mon + 1).unwrap_or(1);
    let day = u16::try_from(tm.tm_mday).unwrap_or(1);
    format_clock_strings(hour, minute, wday, month, day)
}

fn push_local_clock_if_needed(state: &HubState, clock_cache: &mut LocalClockSyncCache) {
    let current_applied_sessions = state.active_applied_sessions();
    if current_applied_sessions.is_empty() {
        clock_cache.applied_sessions.clear();
        return;
    }
    let scene_doc = state.scene_snapshot();
    let has_clock_date = scene_doc.has_widget("clock_date");
    clock_cache.sync_session_context(current_applied_sessions, scene_doc.revision);

    let now_clock = local_wall_clock_strings();
    if clock_cache.last_clock.as_ref() == Some(&now_clock) {
        return;
    }

    // Always emit `clock_time` so the firmware's 48px top chrome bar displays live local
    // wall-clock time on every tab/scene (and also updates any `clock_time` widget).
    let mut deltas: Vec<WidgetDelta> = Vec::with_capacity(2);
    let mut d_time = empty_widget_delta("clock_time".to_owned());
    d_time.label = Some(now_clock.0.clone());
    deltas.push(d_time);
    if has_clock_date {
        let mut d = empty_widget_delta("clock_date".to_owned());
        d.label = Some(now_clock.1.clone());
        deltas.push(d);
    }
    clock_cache.last_clock = Some(now_clock);
    let _ = state.broadcast_widget_patch(&deltas);
}

async fn poll_and_push_stats(state: &HubState, scene_doc: &SceneDocument, ctx: &ActionContext) {
    let has_gauge_cpu = scene_doc.has_widget("gauge_cpu");
    let has_gauge_ram = scene_doc.has_widget("gauge_ram");
    let has_bar_cpu = scene_doc.has_widget("bar_cpu");
    let has_lbl_cpu = scene_doc.has_widget("lbl_cpu");
    let has_bar_ram = scene_doc.has_widget("bar_ram");
    let has_lbl_ram = scene_doc.has_widget("lbl_ram");

    let needs_stats =
        has_gauge_cpu || has_gauge_ram || has_bar_cpu || has_lbl_cpu || has_bar_ram || has_lbl_ram;

    if !needs_stats {
        return;
    }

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
    let cpu_val = ((cpu_pct * 10.0).round() as i32).clamp(0, 1000);
    let cpu_str = format!("{cpu_pct:.0}%");

    let (ram_val, ram_str) = if host_stats.memory_total_bytes > 0 {
        let used_u128 = u128::from(host_stats.memory_used_bytes);
        let total_u128 = u128::from(host_stats.memory_total_bytes);
        let permille = (used_u128.saturating_mul(1000) + (total_u128 / 2))
            .checked_div(total_u128)
            .unwrap_or(0)
            .min(1000);
        let ram_val = i32::try_from(permille).unwrap_or(1000).clamp(0, 1000);
        let ram_pct = (ram_val + 5) / 10;
        (ram_val, format!("{ram_pct}%"))
    } else {
        (0, "0%".to_owned())
    };

    let mut deltas: Vec<WidgetDelta> = Vec::new();

    if has_gauge_cpu {
        let mut d = empty_widget_delta("gauge_cpu".to_owned());
        d.sublabel = Some(cpu_str.clone());
        d.value = Some(cpu_val);
        deltas.push(d);
    }
    if has_gauge_ram {
        let mut d = empty_widget_delta("gauge_ram".to_owned());
        d.sublabel = Some(ram_str.clone());
        d.value = Some(ram_val);
        deltas.push(d);
    }
    if has_bar_cpu {
        let mut d = empty_widget_delta("bar_cpu".to_owned());
        d.value = Some(cpu_val);
        deltas.push(d);
    }
    if has_lbl_cpu {
        let mut d = empty_widget_delta("lbl_cpu".to_owned());
        d.label = Some(cpu_str);
        deltas.push(d);
    }
    if has_bar_ram {
        let mut d = empty_widget_delta("bar_ram".to_owned());
        d.value = Some(ram_val);
        deltas.push(d);
    }
    if has_lbl_ram {
        let mut d = empty_widget_delta("lbl_ram".to_owned());
        d.label = Some(ram_str);
        deltas.push(d);
    }

    if !deltas.is_empty() {
        let _ = state.broadcast_widget_patch(&deltas);
    }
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
            let pct_label = format!("{pct}%");
            for widget_id in scene_doc.master_volume_widget_ids() {
                let mut delta = empty_widget_delta(widget_id);
                delta.sublabel = Some(pct_label.clone());
                delta.value = Some(val);
                vol_deltas.push(delta);
            }
            if scene_doc.has_widget("vol_pct") {
                let mut delta = empty_widget_delta("vol_pct".to_owned());
                delta.label = Some(pct_label);
                vol_deltas.push(delta);
            }
            cache.vol_permille = Some(val);
        }
    }

    if let Some(muted) = vol.muted
        && cache.muted != Some(muted)
    {
        if scene_doc.has_widget("btn_mute") {
            let mut mute_delta = empty_widget_delta("btn_mute".to_owned());
            mute_delta.active = Some(muted);
            vol_deltas.push(mute_delta);
        }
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

struct NowPlayingPatch<'a> {
    title: &'a str,
    artist: &'a str,
    img_hash16: Option<[u8; 16]>,
    fallback_art_hash16: Option<[u8; 16]>,
    progress_permille: i32,
    is_playing: bool,
}

fn build_now_playing_deltas(
    scene_doc: &SceneDocument,
    media_ids: Vec<String>,
    patch: &NowPlayingPatch<'_>,
) -> Vec<WidgetDelta> {
    let mut deltas = Vec::with_capacity(media_ids.len() + 5);
    for widget_id in media_ids {
        let mut card = empty_widget_delta(widget_id);
        card.label = Some(patch.title.to_owned());
        card.sublabel = Some(patch.artist.to_owned());
        card.img_hash16 = patch.img_hash16;
        card.active = Some(patch.is_playing);
        deltas.push(card);
    }
    if scene_doc.has_widget("media_title") {
        let mut d = empty_widget_delta("media_title".to_owned());
        d.label = Some(patch.title.to_owned());
        deltas.push(d);
    }
    if scene_doc.has_widget("media_artist") {
        let mut d = empty_widget_delta("media_artist".to_owned());
        d.label = Some(patch.artist.to_owned());
        deltas.push(d);
    }
    if scene_doc.has_widget("media_art") {
        let mut d = empty_widget_delta("media_art".to_owned());
        let resolved_art = match patch.img_hash16 {
            Some(h) if h != CLEAR_IMG_HASH16 => Some(h),
            _ => patch.fallback_art_hash16.or(Some(CLEAR_IMG_HASH16)),
        };
        d.img_hash16 = resolved_art;
        deltas.push(d);
    }
    if scene_doc.has_widget("media_prog") {
        let mut d = empty_widget_delta("media_prog".to_owned());
        d.value = Some(patch.progress_permille.clamp(0, 1000));
        d.active = Some(patch.is_playing);
        deltas.push(d);
    }
    if scene_doc.has_widget("btn_play_pause") {
        let mut play_btn = empty_widget_delta("btn_play_pause".to_owned());
        play_btn.active = Some(patch.is_playing);
        deltas.push(play_btn);
    }
    deltas
}

async fn resolve_fallback_media_art_icon(
    state: &Arc<HubState>,
    need_fallback_art: bool,
) -> Option<[u8; 16]> {
    if !need_fallback_art {
        return None;
    }
    state
        .resolve_icon_async("eighth-notes", 0x0064_748B, 40, 20)
        .await
        .ok()
        .and_then(|meta| parse_hash16_hex(&meta.hash16_hex).ok())
}

fn push_interpolated_media_progress(state: &HubState, cache: &mut NowPlayingSyncCache) {
    let current_applied_sessions = state.active_applied_sessions();
    let scene_doc = state.scene_snapshot();
    let active_target = state.targets().active_target_id();
    if current_applied_sessions.is_empty()
        || current_applied_sessions != cache.applied_sessions
        || cache.scene_rev != Some(scene_doc.revision)
        || active_target.as_deref() != cache.target_id.as_deref()
        || !scene_doc.has_widget("media_prog")
    {
        cache.anchored = None;
        cache.last_prog_permille = None;
        return;
    }
    let Some((pos_ms, dur_ms, anchored_at, true)) = cache.anchored else {
        return;
    };
    if dur_ms == 0 {
        return;
    }
    let elapsed_ms = u64::try_from(anchored_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let interp_pos = pos_ms.saturating_add(elapsed_ms).min(dur_ms);
    let permille = compute_media_progress_permille(Some(interp_pos), Some(dur_ms), true);
    let should_push = match cache.last_prog_permille {
        None => true,
        Some(prev) => (permille - prev).abs() >= 2 || (permille != prev && permille == 1000),
    };
    if should_push {
        let mut d = empty_widget_delta("media_prog".to_owned());
        d.value = Some(permille);
        d.active = Some(true);
        let _ = state.broadcast_widget_patch(&[d]);
        cache.last_prog_permille = Some(permille);
    }
}

#[allow(clippy::too_many_lines)]
async fn poll_and_push_now_playing(state: &Arc<HubState>, cache: &mut NowPlayingSyncCache) {
    let current_applied_sessions = state.active_applied_sessions();
    if current_applied_sessions.is_empty() {
        cache.applied_sessions.clear();
        cache.anchored = None;
        cache.last_prog_permille = None;
        return;
    }
    let scene_doc = state.scene_snapshot();
    let media_ids = scene_doc.media_card_widget_ids();
    let has_composite_media = scene_doc.has_widget("media_art")
        || scene_doc.has_widget("media_title")
        || scene_doc.has_widget("media_artist")
        || scene_doc.has_widget("media_prog");
    if media_ids.is_empty() && !has_composite_media {
        cache.anchored = None;
        cache.last_prog_permille = None;
        return;
    }
    let scene_rev = scene_doc.revision;
    let deadline = Some(SystemTime::now() + Duration::from_secs(2));
    let Ok(ctx) =
        state
            .targets()
            .resolve_action_context("hub-telemetry", scene_rev, None, deadline)
    else {
        cache.anchored = None;
        cache.last_prog_permille = None;
        return;
    };
    cache.sync_session_context(current_applied_sessions, &ctx.target_id, scene_rev);

    let Ok(AgentResponse::NowPlaying(maybe_np)) = state
        .targets()
        .dispatch(&ctx, AgentCommand::GetNowPlaying)
        .await
    else {
        cache.anchored = None;
        cache.last_prog_permille = None;
        return;
    };

    if let Some(np) = maybe_np {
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

        let progress_permille =
            compute_media_progress_permille(np.position_ms, np.duration_ms, np.is_playing);
        cache.anchored = match np.duration_ms {
            Some(dur) if dur > 0 => Some((
                np.position_ms.unwrap_or(0).min(dur),
                dur,
                std::time::Instant::now(),
                np.is_playing,
            )),
            _ => None,
        };

        let thumb_bytes = np.thumbnail_bytes.filter(|b| !b.is_empty());
        let thumb_sha256 = thumb_bytes
            .as_ref()
            .map(|b| -> [u8; 32] { Sha256::digest(b).into() });

        let key = (title.clone(), artist.clone(), np.is_playing, thumb_sha256);
        if cache.now_playing_key.as_ref() == Some(&key) {
            if cache.last_prog_permille != Some(progress_permille)
                && scene_doc.has_widget("media_prog")
            {
                let mut d = empty_widget_delta("media_prog".to_owned());
                d.value = Some(progress_permille);
                d.active = Some(np.is_playing);
                let _ = state.broadcast_widget_patch(&[d]);
                cache.last_prog_permille = Some(progress_permille);
            }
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

        let fallback_art_hash16 =
            resolve_fallback_media_art_icon(state, transcoded_hash16.is_none()).await;

        let deltas = build_now_playing_deltas(
            &scene_doc,
            media_ids,
            &NowPlayingPatch {
                title: &title,
                artist: &artist,
                img_hash16,
                fallback_art_hash16,
                progress_permille,
                is_playing: np.is_playing,
            },
        );
        let _ = state.broadcast_widget_patch(&deltas);
        cache.last_prog_permille = Some(progress_permille);
        cache.now_playing_key = (!art_transcode_failed).then_some(key);
    } else {
        cache.anchored = None;
        cache.last_prog_permille = None;
        if cache.now_playing_key.take().is_some() {
            cache.had_album_art = false;
            let fallback_art_hash16 = resolve_fallback_media_art_icon(state, true).await;
            let deltas = build_now_playing_deltas(
                &scene_doc,
                media_ids,
                &NowPlayingPatch {
                    title: "Nothing Playing",
                    artist: "Windows Media",
                    img_hash16: Some(CLEAR_IMG_HASH16),
                    fallback_art_hash16,
                    progress_permille: 0,
                    is_playing: false,
                },
            );
            let _ = state.broadcast_widget_patch(&deltas);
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
    let prog_every = if stats_every < MEDIA_PROGRESS_TICK_INTERVAL {
        stats_every.max(Duration::from_millis(100))
    } else {
        MEDIA_PROGRESS_TICK_INTERVAL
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

        let mut prog_ticker = tokio::time::interval(prog_every);
        prog_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        prog_ticker.tick().await; // skip immediate tick at t=0

        let mut cache = TelemetrySyncCache::default();
        let mut clock_cache = LocalClockSyncCache::default();
        let smtc_cache = Arc::new(tokio::sync::Mutex::new(NowPlayingSyncCache::default()));
        let smtc_in_flight = Arc::new(AtomicBool::new(false));

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = stats_ticker.tick() => {
                    push_local_clock_if_needed(&state, &mut clock_cache);
                    if let Some((scene_doc, ctx)) = resolve_telemetry_context(&state, &mut cache) {
                        poll_and_push_stats(&state, &scene_doc, &ctx).await;
                    }
                }
                _ = vol_ticker.tick() => {
                    if let Some((scene_doc, ctx)) = resolve_telemetry_context(&state, &mut cache) {
                        poll_and_push_volume(&state, &scene_doc, &ctx, &mut cache).await;
                    }
                }
                _ = prog_ticker.tick() => {
                    if let Ok(mut np_cache) = smtc_cache.try_lock() {
                        push_interpolated_media_progress(&state, &mut np_cache);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_media_progress_permille_handles_timeline_clamping_and_live_streams() {
        assert_eq!(
            compute_media_progress_permille(Some(60_000), Some(180_000), true),
            333
        );
        assert_eq!(
            compute_media_progress_permille(Some(90_000), Some(180_000), false),
            500
        );
        // Position exceeding duration clamps cleanly to 1000
        assert_eq!(
            compute_media_progress_permille(Some(250_000), Some(180_000), true),
            1000
        );
        assert_eq!(
            compute_media_progress_permille(None, Some(180_000), true),
            0
        );
        // Live stream / no duration falls back to 1000 while playing, 0 when paused
        assert_eq!(compute_media_progress_permille(None, None, true), 1000);
        assert_eq!(compute_media_progress_permille(None, None, false), 0);
        assert_eq!(
            compute_media_progress_permille(Some(500), Some(0), true),
            1000
        );
    }

    #[test]
    fn build_now_playing_deltas_uses_fallback_icon_and_real_progress_permille() {
        let scene = default_phase1b_scene();
        let art_hash = [0xABu8; 16];
        let fallback_music = [0xCDu8; 16];

        // 1. Track with artwork sets media_art to Some(art_hash) and media_prog to real permille
        let with_art = build_now_playing_deltas(
            &scene,
            Vec::new(),
            &NowPlayingPatch {
                title: "Song A",
                artist: "Artist A",
                img_hash16: Some(art_hash),
                fallback_art_hash16: Some(fallback_music),
                progress_permille: 425,
                is_playing: true,
            },
        );
        let art_delta = with_art
            .iter()
            .find(|d| d.widget_id == "media_art")
            .expect("media_art delta");
        assert_eq!(art_delta.img_hash16, Some(art_hash));
        let prog_delta = with_art
            .iter()
            .find(|d| d.widget_id == "media_prog")
            .expect("media_prog delta");
        assert_eq!(prog_delta.value, Some(425));
        assert_eq!(prog_delta.active, Some(true));
        let play_delta = with_art
            .iter()
            .find(|d| d.widget_id == "btn_play_pause")
            .expect("btn_play_pause delta");
        assert_eq!(play_delta.active, Some(true));
        assert_eq!(
            play_delta.img_hash16, None,
            "btn_play_pause icon is resolved declaratively by HubState::broadcast_widget_patch"
        );

        // 2. Artless track (img_hash16 = None) patches media_art to fallback_music instead of blank
        let artless = build_now_playing_deltas(
            &scene,
            Vec::new(),
            &NowPlayingPatch {
                title: "Song B",
                artist: "Artist B",
                img_hash16: None,
                fallback_art_hash16: Some(fallback_music),
                progress_permille: 1000,
                is_playing: true,
            },
        );
        let fallback_artless = artless
            .iter()
            .find(|d| d.widget_id == "media_art")
            .expect("media_art fallback delta on artless track");
        assert_eq!(fallback_artless.img_hash16, Some(fallback_music));

        // 3. Playback stop (Some(CLEAR_IMG_HASH16)) patches media_art to fallback_music & prog=0
        let stopped = build_now_playing_deltas(
            &scene,
            Vec::new(),
            &NowPlayingPatch {
                title: "Nothing Playing",
                artist: "Windows Media",
                img_hash16: Some(CLEAR_IMG_HASH16),
                fallback_art_hash16: Some(fallback_music),
                progress_permille: 0,
                is_playing: false,
            },
        );
        let fallback_stop = stopped
            .iter()
            .find(|d| d.widget_id == "media_art")
            .expect("media_art fallback delta on stop");
        assert_eq!(fallback_stop.img_hash16, Some(fallback_music));
        let stop_prog = stopped
            .iter()
            .find(|d| d.widget_id == "media_prog")
            .expect("media_prog delta on stop");
        assert_eq!(stop_prog.value, Some(0));
        assert_eq!(stop_prog.active, Some(false));
        let stop_play = stopped
            .iter()
            .find(|d| d.widget_id == "btn_play_pause")
            .expect("btn_play_pause delta on stop");
        assert_eq!(stop_play.active, Some(false));
    }
}
