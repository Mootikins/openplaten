//! `openplaten-hub` — Rust Hub daemon, 2-round authenticated USB COBS+CBOR per-deck session actor,
//! transactional scene sender, multi-target router, and hardened loopback Control API.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§2, §4, §5, §7, §8.2, §9, §10).

pub mod api;
pub mod assets;
pub mod config;
pub mod lua_bridge;
pub mod macos_integration;
pub mod meta_widgets;
pub mod platform_integration;
pub mod remote_agent;
pub mod router;
pub mod runner;
pub mod scene;
pub mod serial;
pub mod session;
pub mod store;
pub mod tls;
pub mod windows_integration;
pub mod ws_deck;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use openplaten_agent::{ActionContext, AgentCommand, AgentResponse};
use openplaten_assets::ResizeMode;
use openplaten_protocol::{ActiveTransport, AssetFormat, AssetTarget, MAX_LABEL_LEN, WidgetDelta};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use api::{MAX_API_BODY_BYTES, MAX_ASSET_API_BODY_BYTES, build_router, build_router_with_port};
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
pub use lua_bridge::{
    DiscoveredScriptFile, HubLuaBridge, MAX_SCRIPT_REL_PATH_LEN, ScriptEntry, ScriptKind,
    ScriptPathError, ScriptsListResponse, ValidatedScriptPath, discover_top_level_scripts,
    enumerate_script_files, load_scripts_from_dir, load_scripts_from_dir_with_errors,
    validate_script_rel_path,
};
pub use meta_widgets::{
    BUILTIN_META_WIDGET_IDS, MAX_TEMPLATE_DESCRIPTION_LEN, MAX_TEMPLATE_LUA_CODE_BYTES,
    MAX_USER_META_WIDGETS, MetaWidgetError, MetaWidgetSource, MetaWidgetTemplate,
    builtin_media_player_template, builtin_meta_widgets, builtin_sys_monitor_template,
    builtin_volume_strip_template, from_lua_template, generate_lua_code, instantiate_template,
    is_builtin_meta_widget_id, validate_meta_widget_id, validate_meta_widget_template,
};
pub use openplaten_assets::{IconSearchItem, IconSearchResult, IconSpec};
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
    BoundTarget, ButtonAction, CompositeNode, CompositeNodeKind, DEFAULT_LONG_PRESS_MS,
    DEFAULT_SCREEN_H, DEFAULT_SCREEN_W, DataBinding, FlexAlignCross, FlexAlignMain, IconPos,
    ImageFit, LAYOUT_FLAG_SCROLL_TEXT, LAYOUT_FLAG_SQUARE, MAX_BORDER_PX, MAX_COMPOSITE_DEPTH,
    MAX_COMPOSITE_NODES_PER_TAB, MAX_NODE_GAP_PX, MAX_NODE_GROW, MAX_NODE_H_PX, MAX_NODE_PAD_PX,
    MAX_NODE_W_PX, MAX_NODES_PER_COMPOSITE, MAX_PAD_X_PX, MAX_PAD_Y_PX, MAX_RADIUS_PX,
    MAX_RGB_COLOR, MAX_SCENE_BYTES, MAX_SCENE_DOCUMENT_BYTES, MAX_TABS_PER_SCENE, MAX_TEXT_LINES,
    MAX_WIDGETS_PER_TAB, MEDIA_SOURCE_BINDING_KEY, SceneDocument, SceneError, TabDef, TabScope,
    TextAlign, WIRE_SCENE_SCHEMA_VERSION, WidgetDef, WidgetKind, WireNode, WireSceneDocument,
    WireTab, WireWidget, build_scene_transfer, build_scene_transfer_messages,
    decode_wire_scene_cbor, default_phase1b_scene, encode_scene_cbor, media_source_binding,
    pack_node_layout_flags, strip_numeric_suffix,
};
pub use serial::{
    DEFAULT_RELEASE_TTL_SECS, DEFAULT_USB_BAUD_RATE, ESP32_S3_USB_PID, ESP32_S3_USB_VID,
    MAX_ACTIVE_LEASES, MAX_RELEASE_TTL_SECS, MIN_RELEASE_TTL_SECS, PortReservationGuard,
    SERIAL_CLOSE_WAIT_TIMEOUT, SerialError, SerialLeaseManager, SerialReleaseOutcome, UsbCandidate,
    UsbSessionGuard, clamp_release_ttl, normalize_port_name, open_usb_serial, scan_usb_candidates,
};
pub use session::{
    DEFAULT_ACTION_DEADLINE, DEFAULT_HANDSHAKE_TIMEOUT, DeleteMetaWidgetOutcome,
    DeleteScriptOutcome, DeviceConfigError, DeviceSnapshot, HUB_SUPPORTED_CAPS, HubPairingInfo,
    HubState, LatencyStats, LiveLuaBindingValue, LiveMediaState, LiveStateSnapshot,
    MAX_CONCURRENT_TRANSCODES, MAX_DEVICE_KNOWN_ASSET_BYTES, MAX_DEVICE_KNOWN_ASSETS,
    MAX_TOAST_DURATION_MS, MEDIA_SOURCE_AUTO_ITEM_ID, MEDIA_SOURCE_OVERLAY_ID,
    MIN_TOAST_DURATION_MS, PROVISION_NET_TIMEOUT, PairDeviceError, PairDeviceOutcome, ProfileError,
    ProfileSummary, PutScriptOutcome, SLIDER_IDLE_TIMEOUT, SceneUpdateError, ScriptApiError,
    SessionControlError, SessionError, SessionOutcome, SyncInstancesError, SyncInstancesRequest,
    SyncInstancesResponse, UNIFORM_AUTH_REJECT_REASON, build_media_source_overlay, eval_binding,
    format_media_source_label, live_bindings, next_media_source_id, resolve_scene_icons,
    run_deck_session, run_deck_session_with_port,
};
pub use store::{
    ASSETS_DIR_NAME, DEFAULT_PROFILE_ID, DEVICES_FILE_NAME, DEVICES_SCHEMA_VERSION,
    DeviceDisplayPowerConfig, DisplaySleepMode, HubStore, MAX_PERSISTED_ASSETS,
    MAX_PERSISTED_ASSETS_TOTAL_BYTES, MAX_PROFILE_ID_LEN, MAX_PROFILES, MAX_STORE_FILE_BYTES,
    META_WIDGETS_FILE_NAME, META_WIDGETS_SCHEMA_VERSION, PAIRED_DEVICE_KEYS_FILE_NAME,
    PAIRED_DEVICE_KEYS_SCHEMA_VERSION, PairedDeviceMeta, SCENE_FILE_NAME, SCENES_DIR_NAME,
    StoreError, atomic_write_bytes, atomic_write_json, normalize_opt_profile_id,
    validate_profile_id,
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

/// Maximum transcoded SMTC album art dimension (480×480 RGB565 = 450 KiB), staying strictly
/// under `MAX_ENCODED_ASSET_BYTES` (512 KiB) and within firmware's 1 MiB PSRAM cache pool so
/// large media cards render crisp cover art and legible cover text without LVGL upscaling blur.
pub const MAX_ALBUM_ART_DIM: u16 = 480;

/// Firmware top chrome bar height in pixels used for grid pixel-box estimation.
const FIRMWARE_CHROME_BAR_H: u32 = 48;

/// Firmware grid outer padding in pixels (`pad=12`).
const FIRMWARE_GRID_PAD_PX: u32 = 12;

/// Firmware grid cell gap in pixels (`gap=10`).
const FIRMWARE_GRID_GAP_PX: u32 = 10;

/// Compute the optimal square RGB565 album art bucket (`96`, `160`, `256`, `384`, or `480` px)
/// from the maximum rendered pixel box across ALL `media.art` and `media.card` targets in
/// `scene_doc` using firmware grid math (`screen_w`, `screen_h - 48`, `pad = 12`, `gap = 10`).
#[must_use]
pub fn optimal_album_art_dim_for_scene(scene_doc: &SceneDocument) -> u16 {
    let mut max_dim: u32 = 0;

    for target in scene_doc
        .targets_for_binding(&DataBinding::MediaArt)
        .into_iter()
        .chain(scene_doc.targets_for_binding(&DataBinding::MediaCard))
    {
        let dim = estimate_target_art_box_px(scene_doc, &target);
        if dim > max_dim {
            max_dim = dim;
        }
    }

    if max_dim <= 96 {
        96
    } else if max_dim <= 160 {
        160
    } else if max_dim <= 256 {
        256
    } else if max_dim <= 384 {
        384
    } else {
        MAX_ALBUM_ART_DIM
    }
}

fn estimate_widget_box_px(
    scene_doc: &SceneDocument,
    tab: &TabDef,
    widget: &WidgetDef,
) -> (u32, u32) {
    let screen_w = u32::from(scene_doc.screen_w);
    let screen_h = u32::from(scene_doc.screen_h);
    let avail_w = screen_w.saturating_sub(FIRMWARE_GRID_PAD_PX * 2);
    let avail_h = screen_h
        .saturating_sub(FIRMWARE_CHROME_BAR_H)
        .saturating_sub(FIRMWARE_GRID_PAD_PX * 2);
    let cols = u32::from(tab.cols.max(1));
    let rows = u32::from(tab.rows.max(1));
    let cell_w = avail_w.saturating_sub(FIRMWARE_GRID_GAP_PX * cols.saturating_sub(1)) / cols;
    let cell_h = avail_h.saturating_sub(FIRMWARE_GRID_GAP_PX * rows.saturating_sub(1)) / rows;
    let col_span = u32::from(widget.col_span.max(1));
    let row_span = u32::from(widget.row_span.max(1));
    let widget_w = cell_w * col_span + FIRMWARE_GRID_GAP_PX * col_span.saturating_sub(1);
    let widget_h = cell_h * row_span + FIRMWARE_GRID_GAP_PX * row_span.saturating_sub(1);
    (widget_w, widget_h)
}

#[allow(clippy::too_many_lines)]
fn estimate_target_art_box_px(scene_doc: &SceneDocument, target: &BoundTarget<'_>) -> u32 {
    let (widget_w, widget_h) = estimate_widget_box_px(scene_doc, target.tab, target.widget);
    let (Some(node), Some(node_idx)) = (target.node, target.node_index) else {
        return widget_w.min(widget_h);
    };

    // Fast path: explicit positive w_px and h_px both set on the leaf image node.
    if let (Some(w), Some(h)) = (node.w_px.filter(|&v| v > 0), node.h_px.filter(|&v| v > 0)) {
        return if node.square == Some(true) {
            u32::from(w.min(h))
        } else {
            u32::from(w.max(h))
        };
    }

    // Walk ancestor chain from root (0) down to `node_idx` estimating flex allocations.
    let nodes = &target.widget.nodes;
    let mut chain = Vec::new();
    let mut cursor = node_idx;
    let mut guard = 0usize;
    while cursor < nodes.len() && guard <= nodes.len() {
        chain.push(cursor);
        guard += 1;
        match nodes[cursor].parent_idx {
            Some(p) if p >= 0 => {
                let pu = usize::try_from(p).unwrap_or(usize::MAX);
                if pu >= cursor {
                    break;
                }
                cursor = pu;
            }
            _ => break,
        }
    }
    chain.reverse();

    let mut cur_w = widget_w;
    let mut cur_h = widget_h;

    for win in chain.windows(2) {
        let parent_i = win[0];
        let child_i = win[1];
        let parent = &nodes[parent_i];
        let child = &nodes[child_i];

        let pad_x = u32::from(
            parent
                .pad_x_px
                .map(u16::from)
                .or(parent.pad_px)
                .unwrap_or(0),
        );
        let pad_y = u32::from(
            parent
                .pad_y_px
                .map(u16::from)
                .or(parent.pad_px)
                .unwrap_or(0),
        );
        let inner_w = cur_w.saturating_sub(pad_x * 2);
        let inner_h = cur_h.saturating_sub(pad_y * 2);
        let gap = u32::from(parent.gap_px.unwrap_or(0));

        // Gather direct siblings of `child_i`.
        let siblings: Vec<&CompositeNode> = nodes
            .iter()
            .enumerate()
            .skip(parent_i + 1)
            .filter(|(_, n)| n.parent_idx == i16::try_from(parent_i).ok())
            .map(|(_, n)| n)
            .collect();
        let sib_count = siblings.len() as u32;
        let total_gaps = gap * sib_count.saturating_sub(1);

        match parent.kind {
            CompositeNodeKind::Row => {
                let fixed_w: u32 = siblings
                    .iter()
                    .map(|s| u32::from(s.w_px.unwrap_or(0)))
                    .sum();
                let total_grow: u32 = siblings
                    .iter()
                    .filter(|s| s.w_px.unwrap_or(0) == 0)
                    .map(|s| u32::from(s.grow.unwrap_or(0)))
                    .sum();
                let flex_avail = inner_w.saturating_sub(total_gaps).saturating_sub(fixed_w);
                cur_w = if let Some(explicit_w) = child.w_px.filter(|&v| v > 0) {
                    u32::from(explicit_w)
                } else if child.grow.unwrap_or(0) > 0 && total_grow > 0 {
                    (flex_avail * u32::from(child.grow.unwrap_or(1))) / total_grow
                } else {
                    inner_w / sib_count.max(1)
                };
                cur_h = child.h_px.filter(|&v| v > 0).map_or(inner_h, u32::from);
            }
            CompositeNodeKind::Col => {
                let fixed_h: u32 = siblings
                    .iter()
                    .map(|s| u32::from(s.h_px.unwrap_or(0)))
                    .sum();
                let total_grow: u32 = siblings
                    .iter()
                    .filter(|s| s.h_px.unwrap_or(0) == 0)
                    .map(|s| u32::from(s.grow.unwrap_or(0)))
                    .sum();
                let flex_avail = inner_h.saturating_sub(total_gaps).saturating_sub(fixed_h);
                cur_h = if let Some(explicit_h) = child.h_px.filter(|&v| v > 0) {
                    u32::from(explicit_h)
                } else if child.grow.unwrap_or(0) > 0 && total_grow > 0 {
                    (flex_avail * u32::from(child.grow.unwrap_or(1))) / total_grow
                } else {
                    inner_h / sib_count.max(1)
                };
                cur_w = child.w_px.filter(|&v| v > 0).map_or(inner_w, u32::from);
            }
            _ => {}
        }
    }

    let final_w = node.w_px.filter(|&v| v > 0).map_or(cur_w, u32::from);
    let final_h = node.h_px.filter(|&v| v > 0).map_or(cur_h, u32::from);
    if node.square == Some(true) {
        final_w.min(final_h)
    } else {
        final_w.max(final_h)
    }
}

/// Hardcoded insecure PSK used ONLY when `--dev-bench-device <id>` is explicitly passed
/// for local hardware bench bring-up (never enabled by default).
pub const DEV_BENCH_PSK: &str = "openplaten-dev-bench-psk-do-not-use-in-prod";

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

/// All-zero 16-byte `img_hash16` sentinel telling firmware to clear cached album art on a widget.
const CLEAR_IMG_HASH16: [u8; 16] = [0u8; 16];

#[derive(Debug, Default)]
struct ProfileTelemetryState {
    vol_permille: Option<i32>,
    muted: Option<bool>,
    pushed_active_target: Option<String>,
    target_id: Option<String>,
    scene_rev: Option<u64>,
    applied_sessions: Vec<(u64, Option<u64>)>,
}

impl ProfileTelemetryState {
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
            self.pushed_active_target = None;
            self.target_id = Some(target_id.to_owned());
            self.scene_rev = Some(scene_rev);
            self.applied_sessions = current_applied_sessions;
        }
    }
}

#[derive(Debug, Default)]
struct TelemetrySyncCache {
    per_profile: HashMap<String, ProfileTelemetryState>,
}

/// Independent sync cache for Hub-local wall-clock time so `clock_time` / `clock_date` still
/// tick in `--mode hub` even when zero OS Agents are registered.
#[derive(Debug, Default)]
struct ProfileClockState {
    last_clock: Option<(String, String)>,
    scene_rev: Option<u64>,
    applied_sessions: Vec<(u64, Option<u64>)>,
}

impl ProfileClockState {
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
struct LocalClockSyncCache {
    per_profile: HashMap<String, ProfileClockState>,
}

type NowPlayingCacheKey = (String, String, String, String, bool, Option<[u8; 32]>, u16);

#[derive(Debug, Default)]
struct ProfileNowPlayingState {
    now_playing_key: Option<NowPlayingCacheKey>,
    has_displayed_media: bool,
    had_album_art: bool,
    last_prog_permille: Option<i32>,
    last_elapsed_str: Option<String>,
    target_id: Option<String>,
    scene_rev: Option<u64>,
    applied_sessions: Vec<(u64, Option<u64>)>,
}

impl ProfileNowPlayingState {
    fn sync_session_context(
        &mut self,
        current_applied_sessions: Vec<(u64, Option<u64>)>,
        target_id: &str,
        scene_rev: u64,
    ) {
        let session_or_scene_changed =
            current_applied_sessions != self.applied_sessions || self.scene_rev != Some(scene_rev);
        if session_or_scene_changed {
            self.has_displayed_media = false;
            self.had_album_art = false;
        }
        if session_or_scene_changed || self.target_id.as_deref() != Some(target_id) {
            self.now_playing_key = None;
            self.last_prog_permille = None;
            self.last_elapsed_str = None;
            self.target_id = Some(target_id.to_owned());
            self.scene_rev = Some(scene_rev);
            self.applied_sessions = current_applied_sessions;
        }
    }
}

#[derive(Debug, Default)]
struct NowPlayingSyncCache {
    per_profile: HashMap<String, ProfileNowPlayingState>,
    thumb_art_hashes: HashMap<([u8; 32], u16), [u8; 16]>,
    thumb_src_dims: HashMap<[u8; 32], (u32, u32)>,
    last_art_identity: Option<(String, String, String, Option<[u8; 32]>)>,
    anchored: Option<(u64, u64, std::time::Instant, bool)>,
}

/// Format an optional playback timestamp in milliseconds as `"m:ss"` (e.g. `"1:05"`, `"0:00"`).
#[must_use]
fn format_media_mm_ss(ms: Option<u64>) -> String {
    let total_secs = ms.unwrap_or(0) / 1000;
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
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

type ProfileSceneGroup = (String, Arc<SceneDocument>);
type MediaProfileGroup = (String, Vec<(u64, Option<u64>)>, Arc<SceneDocument>);

fn resolve_telemetry_context(
    state: &HubState,
    cache: &mut TelemetrySyncCache,
) -> Option<(Vec<ProfileSceneGroup>, ActionContext)> {
    let by_profile = state.active_applied_sessions_by_profile();
    if by_profile.is_empty() {
        cache.per_profile.clear();
        return None;
    }
    cache
        .per_profile
        .retain(|pid, _| by_profile.contains_key(pid));

    let default_rev = state.scene_snapshot().revision;
    let deadline = Some(SystemTime::now() + Duration::from_secs(2));
    let ctx = state
        .targets()
        .resolve_action_context("hub-telemetry", default_rev, None, deadline)
        .ok()?;

    let mut groups = Vec::with_capacity(by_profile.len());
    for (profile_id, sessions) in by_profile {
        let Some(scene_doc) = state.profile_scene_snapshot(&profile_id) else {
            continue;
        };
        let entry = cache.per_profile.entry(profile_id.clone()).or_default();
        entry.sync_session_context(sessions, &ctx.target_id, scene_doc.revision);
        groups.push((profile_id, scene_doc));
    }
    if groups.is_empty() {
        return None;
    }
    Some((groups, ctx))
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
pub(crate) fn local_wall_clock_strings() -> (String, String) {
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
pub(crate) fn local_wall_clock_strings() -> (String, String) {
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
    let now_clock = local_wall_clock_strings();
    state.update_live_state(|st| {
        st.clock_time.clone_from(&now_clock.0);
        st.clock_date.clone_from(&now_clock.1);
    });

    let by_profile = state.active_applied_sessions_by_profile();
    if by_profile.is_empty() {
        clock_cache.per_profile.clear();
        return;
    }
    clock_cache
        .per_profile
        .retain(|pid, _| by_profile.contains_key(pid));

    for (profile_id, sessions) in by_profile {
        let Some(scene_doc) = state.profile_scene_snapshot(&profile_id) else {
            continue;
        };
        let entry = clock_cache
            .per_profile
            .entry(profile_id.clone())
            .or_default();
        entry.sync_session_context(sessions, scene_doc.revision);

        if entry.last_clock.as_ref() == Some(&now_clock) {
            continue;
        }

        let time_targets = scene_doc.targets_for_binding(&DataBinding::ClockTime);
        let date_targets = scene_doc.targets_for_binding(&DataBinding::ClockDate);

        let mut deltas: Vec<WidgetDelta> =
            Vec::with_capacity(time_targets.len() + date_targets.len() + 1);
        let mut emitted_chrome_clock = false;
        for t in &time_targets {
            if t.id == "clock_time" {
                emitted_chrome_clock = true;
            }
            let mut d = empty_widget_delta(t.id.to_owned());
            d.label = Some(now_clock.0.clone());
            deltas.push(d);
        }
        // Always emit synthetic `clock_time` if no widget uses exact ID `"clock_time"` so the
        // firmware's 48px top chrome bar displays live local wall-clock time on every tab/scene.
        if !emitted_chrome_clock {
            let mut d_time = empty_widget_delta("clock_time".to_owned());
            d_time.label = Some(now_clock.0.clone());
            deltas.push(d_time);
        }
        for t in &date_targets {
            let mut d = empty_widget_delta(t.id.to_owned());
            d.label = Some(now_clock.1.clone());
            deltas.push(d);
        }
        entry.last_clock = Some(now_clock.clone());
        let _ = state.broadcast_widget_patch_for_profile(&profile_id, &deltas);
    }
}

fn push_active_target_if_needed(
    state: &HubState,
    groups: &[(String, Arc<SceneDocument>)],
    ctx: &ActionContext,
    cache: &mut TelemetrySyncCache,
) {
    state.update_live_state(|st| {
        st.active_target = Some(ctx.target_id.clone());
    });
    for (profile_id, scene_doc) in groups {
        let entry = cache.per_profile.entry(profile_id.clone()).or_default();
        if entry.pushed_active_target.as_deref() == Some(ctx.target_id.as_str()) {
            continue;
        }
        let targets = scene_doc.targets_for_binding(&DataBinding::HostActiveTarget);
        if !targets.is_empty() {
            let deltas: Vec<WidgetDelta> = targets
                .into_iter()
                .map(|t| {
                    let mut d = empty_widget_delta(t.id.to_owned());
                    d.label = Some(ctx.target_id.clone());
                    d
                })
                .collect();
            let _ = state.broadcast_widget_patch_for_profile(profile_id, &deltas);
        }
        entry.pushed_active_target = Some(ctx.target_id.clone());
    }
}

fn upsert_delta_slot<'a>(
    deltas: &'a mut Vec<WidgetDelta>,
    index: &mut HashMap<String, usize>,
    widget_id: &str,
) -> &'a mut WidgetDelta {
    if let Some(&pos) = index.get(widget_id) {
        return &mut deltas[pos];
    }
    let pos = deltas.len();
    index.insert(widget_id.to_owned(), pos);
    deltas.push(empty_widget_delta(widget_id.to_owned()));
    &mut deltas[pos]
}

#[allow(clippy::too_many_lines)]
async fn poll_and_push_stats(
    state: &HubState,
    groups: &[(String, Arc<SceneDocument>)],
    ctx: &ActionContext,
) {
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

    let (ram_val, ram_pct_u8, ram_str) = if host_stats.memory_total_bytes > 0 {
        let used_u128 = u128::from(host_stats.memory_used_bytes);
        let total_u128 = u128::from(host_stats.memory_total_bytes);
        let permille = (used_u128.saturating_mul(1000) + (total_u128 / 2))
            .checked_div(total_u128)
            .unwrap_or(0)
            .min(1000);
        let ram_val = i32::try_from(permille).unwrap_or(1000).clamp(0, 1000);
        let ram_pct = ((ram_val + 5) / 10).clamp(0, 100) as u8;
        (ram_val, ram_pct, format!("{ram_pct}%"))
    } else {
        (0, 0, "0%".to_owned())
    };
    let ram_used_mib = u32::try_from(host_stats.memory_used_bytes / 1_048_576).unwrap_or(u32::MAX);
    let ram_used_gb = (f64::from(ram_used_mib) / 1024.0) as f32;
    let ram_gb_str = format!("{ram_used_gb:.1} GB");

    state.update_live_state(|st| {
        st.cpu_pct = Some(cpu_pct);
        st.ram_pct = Some(ram_pct_u8);
        st.ram_used_gb = Some(ram_used_gb);
        st.mic_muted = host_stats.mic_muted;
        st.foreground_app.clone_from(&host_stats.foreground_app);
        st.foreground_title.clone_from(&host_stats.foreground_title);
    });

    for (profile_id, scene_doc) in groups {
        let cpu_pct_targets = scene_doc.targets_for_binding(&DataBinding::SysCpuPct);
        let cpu_bar_targets = scene_doc.targets_for_binding(&DataBinding::SysCpuBar);
        let ram_pct_targets = scene_doc.targets_for_binding(&DataBinding::SysRamPct);
        let ram_bar_targets = scene_doc.targets_for_binding(&DataBinding::SysRamBar);
        let ram_gb_targets = scene_doc.targets_for_binding(&DataBinding::SysRamUsedGb);
        let mic_muted_targets =
            scene_doc.targets_for_binding(&DataBinding::LuaState("audio.mic_muted".to_owned()));
        let window_app_targets =
            scene_doc.targets_for_binding(&DataBinding::LuaState("window.app".to_owned()));
        let window_title_targets =
            scene_doc.targets_for_binding(&DataBinding::LuaState("window.title".to_owned()));

        let mut deltas: Vec<WidgetDelta> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();

        for t in &cpu_pct_targets {
            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
            if t.node.is_none() && t.widget.kind == WidgetKind::Gauge {
                d.sublabel = Some(cpu_str.clone());
                d.value.get_or_insert(cpu_val);
            } else {
                d.label = Some(cpu_str.clone());
            }
        }
        for t in &cpu_bar_targets {
            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
            d.value = Some(cpu_val);
            if t.node.is_none() && t.widget.kind == WidgetKind::Gauge && d.sublabel.is_none() {
                d.sublabel = Some(cpu_str.clone());
            }
        }
        for t in &ram_pct_targets {
            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
            if t.node.is_none() && t.widget.kind == WidgetKind::Gauge {
                d.sublabel = Some(ram_str.clone());
                d.value.get_or_insert(ram_val);
            } else {
                d.label = Some(ram_str.clone());
            }
        }
        for t in &ram_bar_targets {
            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
            d.value = Some(ram_val);
            if t.node.is_none() && t.widget.kind == WidgetKind::Gauge && d.sublabel.is_none() {
                d.sublabel = Some(ram_str.clone());
            }
        }
        for t in &ram_gb_targets {
            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
            d.label = Some(ram_gb_str.clone());
        }
        if let Some(muted) = host_stats.mic_muted {
            let mic_label = if muted { "Muted" } else { "Live" }.to_owned();
            for t in &mic_muted_targets {
                let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                d.active = Some(muted);
                d.label = Some(mic_label.clone());
            }
        }
        if let Some(ref app) = host_stats.foreground_app {
            let clean = sanitize_media_text(app, MAX_LABEL_LEN);
            for t in &window_app_targets {
                let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                d.label = Some(clean.clone());
            }
        }
        if let Some(ref title) = host_stats.foreground_title {
            let clean = sanitize_media_text(title, MAX_LABEL_LEN);
            for t in &window_title_targets {
                let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                d.label = Some(clean.clone());
            }
        }

        if !deltas.is_empty() {
            let _ = state.broadcast_widget_patch_for_profile(profile_id, &deltas);
        }
    }
}

async fn poll_and_push_volume(
    state: &HubState,
    groups: &[(String, Arc<SceneDocument>)],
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

    state.update_live_state(|st| {
        if let Some(level) = vol.level_0_to_1000 {
            let pct = ((i32::from(level.min(1000)) + 5) / 10).clamp(0, 100) as u8;
            st.volume_pct = Some(pct);
        }
        if let Some(m) = vol.muted {
            st.muted = Some(m);
        }
    });

    let recently_dragged = state.master_volume_recently_dragged(VOLUME_DRAG_SUPPRESS_WINDOW);
    for (profile_id, scene_doc) in groups {
        let entry = cache.per_profile.entry(profile_id.clone()).or_default();
        let mut vol_deltas: Vec<WidgetDelta> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();

        if let Some(level) = vol.level_0_to_1000 {
            let val = i32::from(level.min(1000));
            if recently_dragged {
                // Clear cached level so the very first tick after the drag window
                // always reconciles failed/reverted drags back to OS truth.
                entry.vol_permille = None;
            } else if entry.vol_permille != Some(val) {
                let pct = (val + 5) / 10;
                let pct_label = format!("{pct}%");
                for t in scene_doc.targets_for_binding(&DataBinding::AudioVolumeLevel) {
                    let d = upsert_delta_slot(&mut vol_deltas, &mut index, t.id);
                    d.sublabel = Some(pct_label.clone());
                    d.value = Some(val);
                }
                for t in scene_doc.targets_for_binding(&DataBinding::AudioVolumePct) {
                    let d = upsert_delta_slot(&mut vol_deltas, &mut index, t.id);
                    d.label = Some(pct_label.clone());
                }
                entry.vol_permille = Some(val);
            }
        }

        if let Some(muted) = vol.muted
            && entry.muted != Some(muted)
        {
            for t in scene_doc.targets_for_binding(&DataBinding::AudioMuted) {
                let d = upsert_delta_slot(&mut vol_deltas, &mut index, t.id);
                d.active = Some(muted);
            }
            entry.muted = Some(muted);
        }

        if !vol_deltas.is_empty() {
            let _ = state.broadcast_widget_patch_for_profile(profile_id, &vol_deltas);
        }
    }
}

async fn transcode_album_art_cached(
    state: &Arc<HubState>,
    thumb_bytes: Vec<u8>,
    thumb_sha256: [u8; 32],
    target_dim: u16,
    cache: &mut NowPlayingSyncCache,
) -> Option<[u8; 16]> {
    let key = (thumb_sha256, target_dim);
    if let Some(&hash16) = cache.thumb_art_hashes.get(&key)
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
                max_width: target_dim,
                max_height: target_dim,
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
                if cache.thumb_art_hashes.len() >= 16 {
                    cache.thumb_art_hashes.clear();
                }
                cache.thumb_art_hashes.insert(key, hash16);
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
    album: &'a str,
    source_label: &'a str,
    img_hash16: Option<[u8; 16]>,
    per_target_fallback_art: &'a HashMap<String, [u8; 16]>,
    progress_permille: i32,
    time_elapsed: &'a str,
    time_total: &'a str,
    is_playing: bool,
}

fn build_now_playing_deltas(
    scene_doc: &SceneDocument,
    patch: &NowPlayingPatch<'_>,
) -> Vec<WidgetDelta> {
    let mut deltas = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for t in scene_doc.targets_for_binding(&DataBinding::MediaCard) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.title.to_owned());
        d.sublabel = Some(patch.artist.to_owned());
        d.img_hash16 = match patch.img_hash16 {
            Some(h) if h != CLEAR_IMG_HASH16 => Some(h),
            Some(_) => t
                .widget
                .img_hash16
                .as_deref()
                .and_then(|s| parse_hash16_hex(s).ok())
                .or(Some(CLEAR_IMG_HASH16)),
            None => None,
        };
        d.active = Some(patch.is_playing);
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaTitle) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.title.to_owned());
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaArtist) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.artist.to_owned());
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaAlbum) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.album.to_owned());
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaArt) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        let resolved_art = match patch.img_hash16 {
            Some(h) if h != CLEAR_IMG_HASH16 => Some(h),
            _ => patch
                .per_target_fallback_art
                .get(t.id)
                .copied()
                .or(Some(CLEAR_IMG_HASH16)),
        };
        d.img_hash16 = resolved_art;
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaProgress) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.value = Some(patch.progress_permille.clamp(0, 1000));
        d.active = Some(patch.is_playing);
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaTimeElapsed) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.time_elapsed.to_owned());
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaTimeTotal) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.time_total.to_owned());
    }
    for t in scene_doc.targets_for_binding(&DataBinding::MediaIsPlaying) {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.active = Some(patch.is_playing);
    }
    for t in scene_doc.media_source_targets() {
        let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
        d.label = Some(patch.source_label.to_owned());
    }
    deltas
}

async fn resolve_per_target_fallback_art(
    state: &Arc<HubState>,
    scene_doc: &SceneDocument,
    need_fallback_art: bool,
) -> HashMap<String, [u8; 16]> {
    let mut map = HashMap::new();
    if !need_fallback_art {
        return map;
    }

    let targets = scene_doc.targets_for_binding(&DataBinding::MediaArt);
    for t in targets {
        let (existing_hex, icon_spec, fallback_fg, fallback_size) = match t.node {
            Some(node) => (
                node.img_hash16.as_deref(),
                node.icon.as_ref(),
                node.fg_rgb.or(t.widget.fg_rgb).unwrap_or(0x0064_748B),
                32u16,
            ),
            None => (
                t.widget.img_hash16.as_deref(),
                t.widget.icon.as_ref(),
                t.widget.fg_rgb.unwrap_or(0x0064_748B),
                36u16,
            ),
        };
        if let Some(hex_str) = existing_hex
            && let Ok(hash16) = parse_hash16_hex(hex_str)
            && hash16 != CLEAR_IMG_HASH16
            && state.assets().get_by_hash16(&hash16).is_some()
        {
            map.insert(t.id.to_owned(), hash16);
            continue;
        }
        if let Some(spec) = icon_spec {
            let color = spec.color_rgb.unwrap_or(fallback_fg) & MAX_RGB_COLOR;
            let size = spec.size_px.unwrap_or(fallback_size);
            let stroke = spec.stroke_width_x10.unwrap_or(20);
            if let Ok(meta) = state
                .resolve_icon_async(&spec.name, color, size, stroke)
                .await
                && let Ok(hash16) = parse_hash16_hex(&meta.hash16_hex)
            {
                map.insert(t.id.to_owned(), hash16);
            }
        }
    }
    map
}

fn scene_has_any_media_targets(scene_doc: &SceneDocument) -> bool {
    !scene_doc
        .targets_for_binding(&DataBinding::MediaCard)
        .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaTitle)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaArtist)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaAlbum)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaArt)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaProgress)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaTimeElapsed)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaTimeTotal)
            .is_empty()
        || !scene_doc
            .targets_for_binding(&DataBinding::MediaIsPlaying)
            .is_empty()
        || !scene_doc.media_source_targets().is_empty()
}

fn push_interpolated_media_progress(state: &HubState, cache: &mut NowPlayingSyncCache) {
    let by_profile = state.active_applied_sessions_by_profile();
    let active_target = state.targets().active_target_id();
    if by_profile.is_empty() {
        cache.per_profile.clear();
        cache.anchored = None;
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
    let elapsed_str = format_media_mm_ss(Some(interp_pos));

    state.update_live_state(|st| {
        st.media.progress_permille = permille;
        st.media.position_ms = Some(interp_pos);
    });

    for (profile_id, sessions) in by_profile {
        let Some(scene_doc) = state.profile_scene_snapshot(&profile_id) else {
            continue;
        };
        let Some(entry) = cache.per_profile.get_mut(&profile_id) else {
            continue;
        };
        let prog_targets = scene_doc.targets_for_binding(&DataBinding::MediaProgress);
        let elapsed_targets = scene_doc.targets_for_binding(&DataBinding::MediaTimeElapsed);
        if sessions != entry.applied_sessions
            || entry.scene_rev != Some(scene_doc.revision)
            || active_target.as_deref() != entry.target_id.as_deref()
            || (prog_targets.is_empty() && elapsed_targets.is_empty())
        {
            entry.last_prog_permille = None;
            entry.last_elapsed_str = None;
            continue;
        }

        let push_prog = !prog_targets.is_empty()
            && match entry.last_prog_permille {
                None => true,
                Some(prev) => {
                    (permille - prev).abs() >= 2 || (permille != prev && permille == 1000)
                }
            };
        let push_elapsed =
            !elapsed_targets.is_empty() && entry.last_elapsed_str.as_deref() != Some(&elapsed_str);

        if !push_prog && !push_elapsed {
            continue;
        }

        let mut deltas = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        if push_prog {
            for t in &prog_targets {
                let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                d.value = Some(permille);
                d.active = Some(true);
            }
            entry.last_prog_permille = Some(permille);
        }
        if push_elapsed {
            for t in &elapsed_targets {
                let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                d.label = Some(elapsed_str.clone());
            }
            entry.last_elapsed_str = Some(elapsed_str.clone());
        }
        if !deltas.is_empty() {
            let _ = state.broadcast_widget_patch_for_profile(&profile_id, &deltas);
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn poll_and_push_now_playing(state: &Arc<HubState>, cache: &mut NowPlayingSyncCache) {
    let by_profile = state.active_applied_sessions_by_profile();
    if by_profile.is_empty() {
        cache.per_profile.clear();
        cache.anchored = None;
        return;
    }
    cache
        .per_profile
        .retain(|pid, _| by_profile.contains_key(pid));

    let mut media_groups: Vec<MediaProfileGroup> = Vec::new();
    for (profile_id, sessions) in by_profile {
        let Some(scene_doc) = state.profile_scene_snapshot(&profile_id) else {
            continue;
        };
        if scene_has_any_media_targets(&scene_doc) {
            media_groups.push((profile_id, sessions, scene_doc));
        } else if let Some(entry) = cache.per_profile.get_mut(&profile_id) {
            entry.last_prog_permille = None;
            entry.last_elapsed_str = None;
        }
    }
    if media_groups.is_empty() {
        cache.anchored = None;
        return;
    }

    let default_rev = state.scene_snapshot().revision;
    let deadline = Some(SystemTime::now() + Duration::from_secs(2));
    let Ok(ctx) =
        state
            .targets()
            .resolve_action_context("hub-telemetry", default_rev, None, deadline)
    else {
        cache.anchored = None;
        for entry in cache.per_profile.values_mut() {
            entry.last_prog_permille = None;
            entry.last_elapsed_str = None;
        }
        return;
    };

    for (profile_id, sessions, scene_doc) in &media_groups {
        let entry = cache.per_profile.entry(profile_id.clone()).or_default();
        entry.sync_session_context(sessions.clone(), &ctx.target_id, scene_doc.revision);
    }

    let Ok(AgentResponse::NowPlaying(maybe_np)) = state
        .targets()
        .dispatch(&ctx, AgentCommand::GetNowPlaying)
        .await
    else {
        cache.anchored = None;
        for entry in cache.per_profile.values_mut() {
            entry.last_prog_permille = None;
            entry.last_elapsed_str = None;
        }
        return;
    };

    if let Some(np) = maybe_np {
        let raw_title = sanitize_media_text(&np.title, MAX_LABEL_LEN);
        let title = if raw_title.is_empty() {
            "Now Playing".to_owned()
        } else {
            raw_title
        };
        let album = sanitize_media_text(&np.album, MAX_LABEL_LEN);
        let raw_artist = sanitize_media_text(&np.artist, MAX_LABEL_LEN);
        let artist = if raw_artist.is_empty() {
            if album.is_empty() {
                "Windows Media".to_owned()
            } else {
                album.clone()
            }
        } else {
            raw_artist
        };

        let progress_permille =
            compute_media_progress_permille(np.position_ms, np.duration_ms, np.is_playing);
        let time_elapsed = format_media_mm_ss(np.position_ms);
        let time_total = format_media_mm_ss(np.duration_ms);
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
        let art_src_dims = match (thumb_bytes.as_deref(), thumb_sha256) {
            (Some(bytes), Some(digest)) => {
                if let Some(&dims) = cache.thumb_src_dims.get(&digest) {
                    Some(dims)
                } else {
                    let peeked = openplaten_assets::peek_raster_dimensions(bytes);
                    if let Some(dims) = peeked {
                        if cache.thumb_src_dims.len() >= 16 {
                            cache.thumb_src_dims.clear();
                        }
                        cache.thumb_src_dims.insert(digest, dims);
                        tracing::debug!(
                            src_w = dims.0,
                            src_h = dims.1,
                            title = %title,
                            artist = %artist,
                            "peeked SMTC album art source dimensions"
                        );
                    }
                    peeked
                }
            }
            _ => None,
        };
        let same_art_identity = cache.last_art_identity.as_ref().is_some_and(
            |(prev_title, prev_artist, prev_album, prev_sha)| {
                prev_title == &title
                    && prev_artist == &artist
                    && prev_album == &album
                    && *prev_sha == thumb_sha256
            },
        );
        let preserved_art_hash16: Option<[u8; 16]> = if same_art_identity {
            state
                .live_state_snapshot()
                .media
                .art_hash16_hex
                .as_deref()
                .and_then(|s| parse_hash16_hex(s).ok())
                .filter(|h| *h != CLEAR_IMG_HASH16 && state.assets().get_by_hash16(h).is_some())
        } else {
            None
        };

        let active_source_app = np.source_app.as_deref().or_else(|| {
            np.sessions
                .iter()
                .find(|s| s.is_selected)
                .map(|s| s.app_name.as_str())
        });
        let session_count = if np.sessions.is_empty() {
            1
        } else {
            np.sessions.len()
        };
        let source_label = format_media_source_label(active_source_app, session_count);
        state.set_media_sessions(np.selected_source_id.clone(), np.sessions.clone());

        let mut latest_art_hex: Option<String> = None;

        for (profile_id, _sessions, scene_doc) in &media_groups {
            let target_dim = optimal_album_art_dim_for_scene(scene_doc);
            let key = (
                title.clone(),
                artist.clone(),
                album.clone(),
                source_label.clone(),
                np.is_playing,
                thumb_sha256,
                target_dim,
            );

            let key_matched = cache
                .per_profile
                .get(profile_id)
                .is_some_and(|e| e.now_playing_key.as_ref() == Some(&key));
            if key_matched {
                if let Some(entry) = cache.per_profile.get_mut(profile_id) {
                    let mut deltas = Vec::new();
                    let mut index: HashMap<String, usize> = HashMap::new();
                    if entry.last_prog_permille != Some(progress_permille) {
                        for t in scene_doc.targets_for_binding(&DataBinding::MediaProgress) {
                            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                            d.value = Some(progress_permille);
                            d.active = Some(np.is_playing);
                        }
                        entry.last_prog_permille = Some(progress_permille);
                    }
                    if entry.last_elapsed_str.as_deref() != Some(&time_elapsed) {
                        for t in scene_doc.targets_for_binding(&DataBinding::MediaTimeElapsed) {
                            let d = upsert_delta_slot(&mut deltas, &mut index, t.id);
                            d.label = Some(time_elapsed.clone());
                        }
                        entry.last_elapsed_str = Some(time_elapsed.clone());
                    }
                    if !deltas.is_empty() {
                        let _ = state.broadcast_widget_patch_for_profile(profile_id, &deltas);
                    }
                }
                if latest_art_hex.is_none() {
                    if let Some(h) = preserved_art_hash16 {
                        latest_art_hex = Some(hex::encode(h));
                    } else if let Some(digest) = thumb_sha256
                        && let Some(&h) = cache.thumb_art_hashes.get(&(digest, target_dim))
                    {
                        latest_art_hex = Some(hex::encode(h));
                    }
                }
                continue;
            }

            let transcoded_hash16 = if let Some(h) = preserved_art_hash16 {
                Some(h)
            } else {
                match (thumb_bytes.as_ref(), thumb_sha256) {
                    (Some(bytes), Some(digest)) => {
                        transcode_album_art_cached(state, bytes.clone(), digest, target_dim, cache)
                            .await
                    }
                    _ => None,
                }
            };
            if latest_art_hex.is_none() {
                latest_art_hex = transcoded_hash16.map(hex::encode);
            }

            let art_transcode_failed = preserved_art_hash16.is_none()
                && thumb_sha256.is_some()
                && transcoded_hash16.is_none();
            let entry = cache.per_profile.entry(profile_id.clone()).or_default();
            let img_hash16 = match transcoded_hash16 {
                Some(h) => {
                    entry.had_album_art = true;
                    Some(h)
                }
                None if entry.had_album_art => {
                    entry.had_album_art = false;
                    Some(CLEAR_IMG_HASH16)
                }
                None => None,
            };

            let per_target_fallback_art =
                resolve_per_target_fallback_art(state, scene_doc, transcoded_hash16.is_none())
                    .await;

            let deltas = build_now_playing_deltas(
                scene_doc,
                &NowPlayingPatch {
                    title: &title,
                    artist: &artist,
                    album: &album,
                    source_label: &source_label,
                    img_hash16,
                    per_target_fallback_art: &per_target_fallback_art,
                    progress_permille,
                    time_elapsed: &time_elapsed,
                    time_total: &time_total,
                    is_playing: np.is_playing,
                },
            );
            let _ = state.broadcast_widget_patch_for_profile(profile_id, &deltas);
            entry.has_displayed_media = true;
            entry.last_prog_permille = Some(progress_permille);
            entry.last_elapsed_str = Some(time_elapsed.clone());
            entry.now_playing_key = (!art_transcode_failed).then_some(key);
        }

        cache.last_art_identity =
            Some((title.clone(), artist.clone(), album.clone(), thumb_sha256));
        state.update_live_state(|st| {
            let art_hex = latest_art_hex.or_else(|| {
                (st.media.title == title && st.media.artist == artist)
                    .then(|| st.media.art_hash16_hex.clone())
                    .flatten()
            });
            st.media = LiveMediaState {
                title,
                artist,
                album,
                is_playing: np.is_playing,
                progress_permille,
                position_ms: np.position_ms,
                duration_ms: np.duration_ms,
                art_hash16_hex: art_hex,
                art_src_w: art_src_dims.map(|(w, _)| w),
                art_src_h: art_src_dims.map(|(_, h)| h),
                source_id: np.source_id,
                source_app: np.source_app,
                source_label: Some(source_label),
                selected_source_id: np.selected_source_id,
                sessions: np.sessions,
            };
        });
    } else {
        cache.anchored = None;
        cache.last_art_identity = None;
        state.set_media_sessions(None, Vec::new());
        state.update_live_state(|st| {
            st.media = LiveMediaState::default();
        });
        for (profile_id, _sessions, scene_doc) in &media_groups {
            let should_clear = {
                let entry = cache.per_profile.entry(profile_id.clone()).or_default();
                entry.last_prog_permille = None;
                entry.last_elapsed_str = None;
                let had = entry.now_playing_key.take().is_some() || entry.has_displayed_media;
                entry.has_displayed_media = false;
                entry.had_album_art = false;
                had
            };
            if should_clear {
                let per_target_fallback_art =
                    resolve_per_target_fallback_art(state, scene_doc, true).await;
                let deltas = build_now_playing_deltas(
                    scene_doc,
                    &NowPlayingPatch {
                        title: "Nothing Playing",
                        artist: "Windows Media",
                        album: "",
                        source_label: "No Media",
                        img_hash16: Some(CLEAR_IMG_HASH16),
                        per_target_fallback_art: &per_target_fallback_art,
                        progress_permille: 0,
                        time_elapsed: "0:00",
                        time_total: "0:00",
                        is_playing: false,
                    },
                );
                let _ = state.broadcast_widget_patch_for_profile(profile_id, &deltas);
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
#[allow(clippy::too_many_lines)]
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
        let smtc_refresh_pending = Arc::new(AtomicBool::new(false));
        let media_refresh = state.media_refresh_notify();

        let spawn_smtc_poll = |state: &Arc<HubState>,
                               smtc_cache: &Arc<tokio::sync::Mutex<NowPlayingSyncCache>>,
                               smtc_in_flight: &Arc<AtomicBool>,
                               smtc_refresh_pending: &Arc<AtomicBool>,
                               cancel: &CancellationToken| {
            if smtc_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let guard = SingleFlightGuard(Arc::clone(smtc_in_flight));
                let smtc_state = Arc::clone(state);
                let smtc_cache_clone = Arc::clone(smtc_cache);
                let pending_clone = Arc::clone(smtc_refresh_pending);
                let smtc_cancel = cancel.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    loop {
                        pending_clone.store(false, Ordering::Release);
                        tokio::select! {
                            biased;
                            () = smtc_cancel.cancelled() => break,
                            () = async {
                                let mut np_cache = smtc_cache_clone.lock().await;
                                poll_and_push_now_playing(&smtc_state, &mut np_cache).await;
                            } => {}
                        }
                        if smtc_cancel.is_cancelled()
                            || !pending_clone.swap(false, Ordering::AcqRel)
                        {
                            break;
                        }
                    }
                });
            } else {
                smtc_refresh_pending.store(true, Ordering::Release);
            }
        };

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = stats_ticker.tick() => {
                    push_local_clock_if_needed(&state, &mut clock_cache);
                    if let Some((groups, ctx)) = resolve_telemetry_context(&state, &mut cache) {
                        push_active_target_if_needed(&state, &groups, &ctx, &mut cache);
                        poll_and_push_stats(&state, &groups, &ctx).await;
                    }
                }
                _ = vol_ticker.tick() => {
                    if let Some((groups, ctx)) = resolve_telemetry_context(&state, &mut cache) {
                        poll_and_push_volume(&state, &groups, &ctx, &mut cache).await;
                    }
                }
                _ = prog_ticker.tick() => {
                    if let Ok(mut np_cache) = smtc_cache.try_lock() {
                        push_interpolated_media_progress(&state, &mut np_cache);
                    }
                }
                () = media_refresh.notified() => {
                    spawn_smtc_poll(&state, &smtc_cache, &smtc_in_flight, &smtc_refresh_pending, &cancel);
                }
                _ = media_ticker.tick() => {
                    spawn_smtc_poll(&state, &smtc_cache, &smtc_in_flight, &smtc_refresh_pending, &cancel);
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

    #[allow(clippy::too_many_lines)]
    #[test]
    fn build_now_playing_deltas_uses_fallback_icon_and_real_progress_permille() {
        let scene = default_phase1b_scene();
        let art_hash = [0xABu8; 16];
        let fallback_music = [0xCDu8; 16];
        let mut per_target_fallback = HashMap::new();
        per_target_fallback.insert("media_art".to_owned(), fallback_music);

        // 1. Track with artwork sets media_art to Some(art_hash) and media_prog to real permille
        let with_art = build_now_playing_deltas(
            &scene,
            &NowPlayingPatch {
                title: "Song A",
                artist: "Artist A",
                album: "Album A",
                source_label: "Spotify (2)",
                img_hash16: Some(art_hash),
                per_target_fallback_art: &per_target_fallback,
                progress_permille: 425,
                time_elapsed: "1:12",
                time_total: "2:50",
                is_playing: true,
            },
        );
        let source_delta = with_art
            .iter()
            .find(|d| d.widget_id == "btn_media_source")
            .expect("btn_media_source delta");
        assert_eq!(source_delta.label.as_deref(), Some("Spotify (2)"));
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
            &NowPlayingPatch {
                title: "Song B",
                artist: "Artist B",
                album: "",
                source_label: "Spotify",
                img_hash16: None,
                per_target_fallback_art: &per_target_fallback,
                progress_permille: 1000,
                time_elapsed: "0:00",
                time_total: "0:00",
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
            &NowPlayingPatch {
                title: "Nothing Playing",
                artist: "Windows Media",
                album: "",
                source_label: "No Media",
                img_hash16: Some(CLEAR_IMG_HASH16),
                per_target_fallback_art: &per_target_fallback,
                progress_permille: 0,
                time_elapsed: "0:00",
                time_total: "0:00",
                is_playing: false,
            },
        );
        let stop_source = stopped
            .iter()
            .find(|d| d.widget_id == "btn_media_source")
            .expect("btn_media_source stop delta");
        assert_eq!(stop_source.label.as_deref(), Some("No Media"));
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
