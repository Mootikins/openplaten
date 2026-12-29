//! Per-deck authenticated session actor, 2-round mutual transcript handshake,
//! dedicated outbound writer with transmit-time monotonic `seq`, coalesced scene resync,
//! deduplication, immutable [`ActionContext`] tracking, stuck-key safety, and latency telemetry.
//!
//! Matches `protocol/schema.cddl` and `docs/ARCHITECTURE.md` §2.4, §4.2, §4.3, §4.4, §8.2.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use futures_util::SinkExt;
use openplaten_agent::{
    ActionContext, AgentCommand, AgentError, HotkeyMode, MAX_VOLUME_LEVEL, MediaSessionInfo,
};
use openplaten_assets::{
    AssetError, EncodedAsset, IconSpec, MAX_ICON_SIZE_PX, MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX,
    MIN_STROKE_WIDTH_X10, normalize_icon_name, transcode_lucide_icon,
};
use openplaten_lua::{InteractionMeta, LoadReport, LuaRuntimeError, LuaSupervisor};
use openplaten_protocol::{
    ActiveTransport, AssetAck, AssetPutChunk, AssetPutCommit, AssetPutStart, AuthChallenge,
    AuthResponse, CAP_OVERLAY_MODAL, CreditGrant, CreditWindow, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, Envelope, FlowConfig, FrameError, HandshakeTranscript, Hello, HelloAck,
    InputEvent, InputKind, Lane, MAX_ASSET_CHUNK, MAX_CBOR_PAYLOAD, MAX_DEVICE_ID_LEN,
    MAX_OVERLAY_BADGE_LEN, MAX_OVERLAY_ID_LEN, MAX_OVERLAY_ITEMS, MAX_OVERLAY_SUBTITLE_LEN,
    MAX_OVERLAY_TIMEOUT_MS, MAX_OVERLAY_TITLE_LEN, MAX_PATCHES_PER_FRAME, MAX_PROVISION_PSK_LEN,
    MAX_WIRE_USB_FRAME, MIN_PSK_LEN, OverlayDismiss, OverlayItem, OverlayShow, PROTOCOL_VERSION,
    Payload, PingPong, PriorityScheduler, ProtoError, ProtoErrorCode, ProtocolError, ProvisionNet,
    ProvisionNetAck, Psk, ReleaseReason, Superseded, Telemetry, Toast, UsbCobsCodec, WidgetDelta,
    WidgetPatch, compute_transcript_mac, decode_envelope, encode_envelope, verify_transcript_mac,
};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::codec::{Decoder, FramedWrite};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::assets::{AssetMetadata, HubAssetError, HubAssetStore, parse_hash16_hex};
use crate::config::{ConfigError, HubConfig, PairedDevice};
use crate::lua_bridge::{
    ScriptEntry, ScriptKind, ScriptPathError, ScriptsListResponse, discover_top_level_scripts,
    enumerate_script_files, prepare_script_write_target, resolve_existing_script_file,
    validate_script_rel_path,
};
use crate::meta_widgets::{
    MAX_USER_META_WIDGETS, MetaWidgetError, MetaWidgetSource, MetaWidgetTemplate,
    builtin_meta_widgets, from_lua_template, generate_lua_code, is_builtin_meta_widget_id,
    validate_meta_widget_id, validate_meta_widget_template,
};
use crate::router::TargetRegistry;
use crate::scene::{
    ButtonAction, CompositeNodeKind, DataBinding, MAX_RGB_COLOR, SceneDocument, SceneError,
    TabScope, WidgetKind, build_scene_transfer, encode_scene_cbor, strip_numeric_suffix,
};
use crate::serial::{SerialError, SerialLeaseManager, SerialReleaseOutcome, UsbSessionGuard};
use crate::store::{
    DEFAULT_PROFILE_ID, DeviceDisplayPowerConfig, HubStore, MAX_PROFILES, PairedDeviceMeta,
    StoreError, atomic_write_bytes, normalize_opt_profile_id, validate_profile_id,
};

/// Bitmask of protocol v1 capabilities supported by this Hub.
pub const HUB_SUPPORTED_CAPS: u64 = 0x0000_FFFF;

/// Uniform wire `HelloAck.reject_reason` returned on any authentication failure
/// (detailed causes remain in server-side logs only).
pub const UNIFORM_AUTH_REJECT_REASON: &str = "authentication failed";

/// Default timeout waiting for the 2-round handshake (`Hello` + `AuthResponse`) to complete.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default per-command action execution deadline.
pub const DEFAULT_ACTION_DEADLINE: Duration = Duration::from_secs(5);

/// Idle timeout after which an open slider drag interaction context expires.
pub const SLIDER_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum number of recent `(event_id, kind)` entries retained per session for deduplication.
const DEDUP_RING_CAPACITY: usize = 1024;

/// Maximum number of touch->Agent latency samples retained per device for percentile calculation.
const LATENCY_WINDOW_CAPACITY: usize = 256;

/// Bounded outbound writer channel capacity.
const WRITER_CHANNEL_CAPACITY: usize = 128;

/// Dedicated lossless priority channel capacity for peer `CreditGrant` and `AssetAck` frames.
const WRITER_ACK_CREDIT_CHANNEL_CAPACITY: usize = 64;

/// Maximum concurrent `POST /api/v1/assets` decode/transcode jobs to bound peak RAM.
pub const MAX_CONCURRENT_TRANSCODES: usize = 2;

/// Minimum allowed toast banner duration in milliseconds.
pub const MIN_TOAST_DURATION_MS: u32 = 250;

/// Maximum allowed toast banner duration in milliseconds.
pub const MAX_TOAST_DURATION_MS: u32 = 10_000;

/// Maximum `OverlayShow` modals permitted per device within [`OVERLAY_RATE_WINDOW`].
pub const MAX_OVERLAY_SHOWS_PER_WINDOW: usize = 5;

/// Sliding window for per-device `OverlayShow` rate limiting.
pub const OVERLAY_RATE_WINDOW: Duration = Duration::from_secs(1);

/// Per-session `known_assets` LRU entry cap matching firmware `kMaxCachedAssets = 64`.
pub const MAX_DEVICE_KNOWN_ASSETS: usize = 64;

/// Per-session `known_assets` LRU byte cap (`768 KiB`), mirroring firmware's 1 MiB PSRAM pool
/// with headroom so evicted device assets are re-probed rather than assumed cached.
pub const MAX_DEVICE_KNOWN_ASSET_BYTES: usize = 768 * 1024;

/// Maximum in-flight chunk sequence numbers retained for strict `StreamingChunks` `AssetAck` correlation.
const MAX_TRACKED_CHUNK_SEQS: usize = 64;

/// Bounded session control channel capacity.
const SESSION_CTRL_CHANNEL_CAPACITY: usize = 32;

/// Graceful drain timeout for the outbound writer task on normal shutdown/supersede.
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded brief flush cap when terminating an authenticated session on `release-serial` / cancel
/// so firmware receives `Superseded` before the OS COM handle drops.
const CANCEL_WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);

/// Maximum number of queued pending asset uploads per connected deck session.
const MAX_PENDING_ASSETS_PER_SESSION: usize = 64;

/// Timeout waiting for a device `AssetAck` after `AssetPutStart` or `AssetPutCommit` so an
/// unresponsive device can never stall Bulk scene delivery forever.
const ASSET_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout waiting for a device `ProvisionNetAck` correlated to a transmitted `ProvisionNet`.
pub const PROVISION_NET_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors returned by [`run_deck_session`].
#[derive(Debug, Error)]
pub enum SessionError {
    /// Transport closed or timed out before authentication completed.
    #[error("handshake failed: {0}")]
    HandshakeFailed(String),

    /// Device failed protocol version or 2-round HMAC-SHA256 transcript authentication.
    #[error("authentication rejected: {0}")]
    AuthRejected(String),

    /// Underlying I/O error on the stream.
    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Protocol encode/decode failure.
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    /// Scene encoding error.
    #[error("scene error: {0}")]
    Scene(#[from] SceneError),
}

/// Errors returned by Hub-to-session control commands (such as API-triggered scene resync
/// or USB-only Wi-Fi & WSS provisioning).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SessionControlError {
    /// Device does not have an active authenticated session.
    #[error("device `{0}` is not connected")]
    DeviceOffline(String),

    /// Provisioning attempted while device is connected over Wi-Fi rather than USB.
    #[error("Wi-Fi & WSS provisioning requires an active USB connection")]
    UsbRequired(String),

    /// Another provisioning request is already in flight on this session.
    #[error("a provisioning request is already in flight for `{0}`")]
    ProvisionBusy(String),

    /// Device did not reply with a correlated `ProvisionNetAck` before the timeout expired.
    #[error("timed out waiting for provisioning acknowledgement from `{0}`")]
    ProvisionTimeout(String),

    /// Device session closed or was superseded before acknowledging provisioning.
    #[error("device `{0}` disconnected before acknowledging provisioning")]
    ProvisionCancelled(String),

    /// Session control channel is full or closed.
    #[error("session control channel unavailable for `{0}`")]
    ChannelUnavailable(String),

    /// Overlay payload failed sanitization or protocol bounds validation.
    #[error("invalid overlay: {0}")]
    InvalidOverlay(String),

    /// Device firmware did not negotiate support for this control feature.
    #[error("device `{0}` does not support overlay modals (CAP_OVERLAY_MODAL missing)")]
    Unsupported(String),

    /// Per-device overlay rate limit exceeded.
    #[error("overlay rate limit exceeded for `{0}`")]
    RateLimited(String),
}

/// Errors returned while validating, persisting, and publishing a live scene update.
#[derive(Debug, Error)]
pub enum SceneUpdateError {
    /// Candidate scene failed validation or wire CBOR size bounds (`<= 16 KiB`).
    #[error("invalid scene: {0}")]
    Invalid(#[from] SceneError),

    /// Atomic persistence to `--data-dir` failed.
    #[error("failed to persist scene: {0}")]
    Persist(#[from] StoreError),
}

/// Summary metadata for a named scene profile returned by `GET /api/v1/profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    pub revision: u64,
    pub screen_w: u16,
    pub screen_h: u16,
    pub is_default: bool,
    pub assigned_devices: Vec<String>,
}

/// Errors returned while creating, updating, querying, or deleting named scene profiles.
#[derive(Debug, Error)]
pub enum ProfileError {
    /// Profile slug failed `[a-z0-9][a-z0-9_-]{0,47}` validation.
    #[error("invalid profile id: {0}")]
    InvalidId(String),

    /// Profile display name failed validation.
    #[error("invalid profile name: {0}")]
    InvalidName(String),

    /// Attempted to create or delete the built-in `"default"` profile.
    #[error("{0}")]
    CannotModifyDefault(&'static str),

    /// Profile ID already exists.
    #[error("profile `{0}` already exists")]
    AlreadyExists(String),

    /// Profile ID does not exist.
    #[error("profile `{0}` not found")]
    NotFound(String),

    /// Maximum profile limit reached.
    #[error("maximum profile limit ({MAX_PROFILES}) reached")]
    TooManyProfiles,

    /// Candidate scene failed validation or wire CBOR size bounds.
    #[error("invalid scene: {0}")]
    InvalidScene(#[from] SceneError),

    /// Atomic persistence failed.
    #[error("failed to persist profile: {0}")]
    Persist(#[from] StoreError),
}

/// Errors returned while updating per-device profile or display power settings.
#[derive(Debug, Error)]
pub enum DeviceConfigError {
    /// Device ID is not in the paired device registry.
    #[error("device `{0}` not found")]
    DeviceNotFound(String),

    /// Profile slug failed validation.
    #[error("invalid profile id: {0}")]
    InvalidProfileId(String),

    /// Referenced profile does not exist.
    #[error("profile `{0}` not found")]
    ProfileNotFound(String),

    /// Display power setting failed numeric bounds validation.
    #[error("invalid display power config: {0}")]
    InvalidDisplayPower(String),

    /// Atomic persistence to `devices.json` failed.
    #[error("failed to persist device config: {0}")]
    Persist(#[from] StoreError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DevicePrefs {
    scene_profile: Option<String>,
    display_power: DeviceDisplayPowerConfig,
}

/// Errors returned while syncing placed widget instances to a meta-widget template.
#[derive(Debug, Error)]
pub enum SyncInstancesError {
    /// Requested template ID does not exist in built-in, user, or Lua template catalogs.
    #[error("meta-widget template `{0}` not found")]
    TemplateNotFound(String),

    /// Resulting synced scene failed validation or wire CBOR size bounds.
    #[error("invalid synced scene: {0}")]
    Invalid(#[from] SceneError),

    /// Atomic persistence to `--data-dir` failed.
    #[error("failed to persist synced scene: {0}")]
    Persist(#[from] StoreError),
}

/// Result returned by [`HubState::test_action`] (`POST /api/v1/actions/test`).
#[derive(Debug, Clone, Serialize)]
pub struct TestActionOutcome {
    /// Whether the test execution succeeded.
    pub ok: bool,
    /// `true` when the action was validated/simulated without firing a live OS command.
    pub simulated: bool,
    /// Human-readable status summary for UI toasts and CLI output.
    pub message: String,
}

/// Errors returned while dynamically pairing or updating a deck device at runtime.
#[derive(Debug, Error)]
pub enum PairDeviceError {
    /// `device_id` failed validation (`1..=64` ASCII `[a-zA-Z0-9._:-]`).
    #[error("invalid device_id: {0}")]
    InvalidDeviceId(String),

    /// Device display name failed validation.
    #[error("invalid device name: {0}")]
    InvalidName(String),

    /// Supplied `psk_hex` failed hexadecimal decoding or length validation (`16..=64` bytes).
    #[error("invalid psk_hex: {0}")]
    InvalidPsk(String),

    /// Atomic persistence to `HubStore` failed.
    #[error("failed to persist paired device: {0}")]
    Persist(#[from] StoreError),

    /// Paired device registry lock was poisoned.
    #[error("paired device registry lock poisoned")]
    LockPoisoned,
}

/// Outcome returned by [`HubState::pair_device`].
///
/// Redacts `psk_hex` from `Debug` output and automatically zeroizes secret memory on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct PairDeviceOutcome {
    /// Paired persistent device identifier.
    pub device_id: String,
    /// Human-readable device display name.
    pub name: String,
    /// Lowercase hex-encoded pre-shared key (newly generated or supplied).
    pub psk_hex: String,
    /// `true` if `device_id` was already registered and updated; `false` if newly added.
    #[zeroize(skip)]
    pub already_paired: bool,
}

impl std::fmt::Debug for PairDeviceOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairDeviceOutcome")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("psk_hex", &"[REDACTED]")
            .field("already_paired", &self.already_paired)
            .finish()
    }
}

const fn default_true() -> bool {
    true
}

/// Request payload for `POST /api/v1/meta-widgets/{id}/sync-instances`.
#[derive(Debug, Clone, Deserialize)]
pub struct SyncInstancesRequest {
    /// Optional explicit subset of placed widget IDs to update; updates all instances when omitted.
    #[serde(default)]
    pub widget_ids: Option<Vec<String>>,
    /// Keep each instance's existing `col_span`/`row_span` (default `true`).
    #[serde(default = "default_true")]
    pub preserve_span: bool,
    /// Keep existing customized `scene.actions` on surviving sub-nodes (default `true`).
    #[serde(default = "default_true")]
    pub preserve_custom_actions: bool,
}

impl Default for SyncInstancesRequest {
    fn default() -> Self {
        Self {
            widget_ids: None,
            preserve_span: true,
            preserve_custom_actions: true,
        }
    }
}

/// Response payload for `POST /api/v1/meta-widgets/{id}/sync-instances`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncInstancesResponse {
    pub template_id: String,
    pub template_revision: u64,
    pub updated_widget_ids: Vec<String>,
    pub scene: SceneDocument,
}

/// Outcome returned by [`HubState::delete_user_meta_widget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteMetaWidgetOutcome {
    /// Custom user meta-widget template was deleted from memory and disk.
    Deleted,
    /// Built-in starter template override (if any) was cleared and its factory default restored.
    ResetToDefault(MetaWidgetTemplate),
    /// Custom user meta-widget template ID was not found.
    NotFound,
}

/// Reserved overlay ID for the Hub's built-in multi-source media picker modal.
pub const MEDIA_SOURCE_OVERLAY_ID: &str = "__hub_media_source_picker";

/// Reserved overlay item ID selecting Auto (follow the OS current media session).
pub const MEDIA_SOURCE_AUTO_ITEM_ID: &str = "__auto__";

/// Default idle timeout for the built-in media source picker modal.
const MEDIA_SOURCE_OVERLAY_TIMEOUT_MS: u32 = 20_000;

/// Live Now-Playing media snapshot returned inside [`LiveStateSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveMediaState {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub is_playing: bool,
    pub progress_permille: i32,
    pub position_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub art_hash16_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_src_w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_src_h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<MediaSessionInfo>,
}

/// Format a crisp ASCII-safe label for `media.source` widgets (LVGL Montserrat safe).
#[must_use]
pub fn format_media_source_label(source_app: Option<&str>, session_count: usize) -> String {
    if session_count == 0 {
        return "No Media".to_owned();
    }
    let app = source_app
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Media");
    let clean_app = crate::scene::sanitize_lvgl_text(app, 28);
    let label_base = if clean_app.trim().is_empty() {
        "Media"
    } else {
        clean_app.trim()
    };
    if session_count == 1 {
        label_base.to_owned()
    } else {
        format!("{label_base} ({session_count})")
    }
}

/// Build the native touchscreen [`OverlayShow`] modal listing Auto plus active media sessions.
#[must_use]
pub fn build_media_source_overlay(
    selected_source_id: Option<&str>,
    sessions: &[MediaSessionInfo],
) -> OverlayShow {
    let mut items = Vec::with_capacity(MAX_OVERLAY_ITEMS.min(sessions.len() + 1));
    let auto_selected = selected_source_id.is_none();
    items.push(OverlayItem {
        id: MEDIA_SOURCE_AUTO_ITEM_ID.to_owned(),
        label: "Auto (Active)".to_owned(),
        sublabel: Some("Follow system media player".to_owned()),
        badge: Some(if auto_selected { "ACTIVE" } else { "AUTO" }.to_owned()),
        accent_rgb: auto_selected.then_some(0x0038_BDF8),
        disabled: None,
    });

    let max_sessions = MAX_OVERLAY_ITEMS.saturating_sub(1);
    let capped_sessions = &sessions[..sessions.len().min(max_sessions)];

    let mut app_totals: HashMap<String, usize> = HashMap::new();
    for s in capped_sessions {
        let key = s.app_name.trim().to_ascii_lowercase();
        *app_totals.entry(key).or_insert(0) += 1;
    }
    let mut app_seen: HashMap<String, usize> = HashMap::new();

    for sess in capped_sessions {
        let safe_id: String = sess
            .source_id
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_owned();
        if safe_id.is_empty() || safe_id.len() > MAX_OVERLAY_ID_LEN {
            continue;
        }
        let raw_app = crate::scene::sanitize_lvgl_text(&sess.app_name, MAX_OVERLAY_TITLE_LEN);
        let app_base = if raw_app.trim().is_empty() {
            "Media".to_owned()
        } else {
            raw_app.trim().to_owned()
        };
        let app_key = sess.app_name.trim().to_ascii_lowercase();
        let label = if app_totals.get(&app_key).copied().unwrap_or(1) > 1 {
            let ord = app_seen.entry(app_key).or_insert(0);
            *ord += 1;
            let suffix = format!(" #{ord}");
            let mut base = app_base;
            let max_base = MAX_OVERLAY_TITLE_LEN.saturating_sub(suffix.len());
            if base.len() > max_base {
                let mut end = max_base;
                while end > 0 && !base.is_char_boundary(end) {
                    end -= 1;
                }
                base.truncate(end);
            }
            format!("{}{suffix}", base.trim_end())
        } else {
            app_base
        };

        let clean_title = crate::scene::sanitize_lvgl_text(&sess.title, MAX_OVERLAY_SUBTITLE_LEN);
        let clean_artist = crate::scene::sanitize_lvgl_text(&sess.artist, MAX_OVERLAY_SUBTITLE_LEN);
        let combined_sub = match (clean_title.trim(), clean_artist.trim()) {
            ("", "") => None,
            (t, "") => Some(t.to_owned()),
            ("", a) => Some(a.to_owned()),
            (t, a) => Some(crate::scene::sanitize_lvgl_text(
                &format!("{t} - {a}"),
                MAX_OVERLAY_SUBTITLE_LEN,
            )),
        };

        let is_selected = selected_source_id == Some(sess.source_id.as_str());
        let badge = match (is_selected, sess.is_playing) {
            (true, true) => "PLAY*",
            (true, false) => "ACTIVE",
            (false, true) => "PLAY",
            (false, false) => "PAUSE",
        };
        items.push(OverlayItem {
            id: safe_id,
            label,
            sublabel: combined_sub,
            badge: Some(badge.to_owned()),
            accent_rgb: is_selected.then_some(0x0038_BDF8),
            disabled: None,
        });
    }

    let subtitle = if sessions.is_empty() {
        "No active media sessions found"
    } else {
        "Choose active player"
    };
    OverlayShow {
        overlay_id: MEDIA_SOURCE_OVERLAY_ID.to_owned(),
        title: "Media Source".to_owned(),
        subtitle: Some(subtitle.to_owned()),
        items,
        timeout_ms: Some(MEDIA_SOURCE_OVERLAY_TIMEOUT_MS),
    }
}

/// Compute the next media source ID when cycling without overlay modal support:
/// `Auto (None) -> sessions[0] -> sessions[1] -> ... -> Auto (None)`.
#[must_use]
pub fn next_media_source_id(
    selected_source_id: Option<&str>,
    sessions: &[MediaSessionInfo],
) -> Option<String> {
    if sessions.is_empty() {
        return None;
    }
    match selected_source_id {
        None => Some(sessions[0].source_id.clone()),
        Some(sel) => {
            if let Some(idx) = sessions.iter().position(|s| s.source_id == sel) {
                sessions.get(idx + 1).map(|s| s.source_id.clone())
            } else {
                Some(sessions[0].source_id.clone())
            }
        }
    }
}

/// Latest cached value published by a userspace Lua script via `ui:patch("lua:<key>", ...)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveLuaBindingValue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sublabel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<i32>,
}

/// Live host & media state snapshot exposed via `GET /api/v1/live-state` for Web & GPUI preview
/// canvases and the Binding Picker.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveStateSnapshot {
    pub clock_time: String,
    pub clock_date: String,
    pub cpu_pct: Option<f32>,
    pub ram_pct: Option<u8>,
    pub ram_used_gb: Option<f32>,
    pub volume_pct: Option<u8>,
    pub muted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_muted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_title: Option<String>,
    pub active_target: Option<String>,
    pub media: LiveMediaState,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lua_bindings: BTreeMap<String, LiveLuaBindingValue>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lua_handlers: BTreeMap<String, Vec<String>>,
}

/// Evaluates a single canonical declarative binding string (including `audio.mic_muted`,
/// `window.app`, `window.title`, standard host/media/clock bindings, and `lua:<key>`) against
/// a [`LiveStateSnapshot`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn eval_binding(snapshot: &LiveStateSnapshot, binding: &str) -> Option<LiveLuaBindingValue> {
    match binding {
        "audio.mic_muted" => snapshot.mic_muted.map(|muted| LiveLuaBindingValue {
            label: Some(if muted { "Muted" } else { "Live" }.to_owned()),
            sublabel: None,
            active: Some(muted),
            value: Some(i32::from(muted)),
        }),
        "window.app" => snapshot
            .foreground_app
            .as_ref()
            .map(|app| LiveLuaBindingValue {
                label: Some(app.clone()),
                sublabel: snapshot.foreground_title.clone(),
                active: None,
                value: None,
            }),
        "window.title" => snapshot
            .foreground_title
            .as_ref()
            .map(|title| LiveLuaBindingValue {
                label: Some(title.clone()),
                sublabel: snapshot.foreground_app.clone(),
                active: None,
                value: None,
            }),
        "clock.time" => (!snapshot.clock_time.is_empty()).then(|| LiveLuaBindingValue {
            label: Some(snapshot.clock_time.clone()),
            ..LiveLuaBindingValue::default()
        }),
        "clock.date" => (!snapshot.clock_date.is_empty()).then(|| LiveLuaBindingValue {
            label: Some(snapshot.clock_date.clone()),
            ..LiveLuaBindingValue::default()
        }),
        "sys.cpu_pct" => snapshot.cpu_pct.map(|pct| LiveLuaBindingValue {
            label: Some(format!("{pct:.0}%")),
            value: Some(((pct.clamp(0.0, 100.0) * 10.0).round() as i32).clamp(0, 1000)),
            ..LiveLuaBindingValue::default()
        }),
        "sys.cpu_bar" => snapshot.cpu_pct.map(|pct| LiveLuaBindingValue {
            value: Some(((pct.clamp(0.0, 100.0) * 10.0).round() as i32).clamp(0, 1000)),
            ..LiveLuaBindingValue::default()
        }),
        "sys.ram_pct" => snapshot.ram_pct.map(|pct| LiveLuaBindingValue {
            label: Some(format!("{pct}%")),
            value: Some(i32::from(pct.min(100)) * 10),
            ..LiveLuaBindingValue::default()
        }),
        "sys.ram_bar" => snapshot.ram_pct.map(|pct| LiveLuaBindingValue {
            value: Some(i32::from(pct.min(100)) * 10),
            ..LiveLuaBindingValue::default()
        }),
        "sys.ram_used_gb" => snapshot.ram_used_gb.map(|gb| LiveLuaBindingValue {
            label: Some(format!("{gb:.1} GB")),
            ..LiveLuaBindingValue::default()
        }),
        "audio.volume_pct" => snapshot.volume_pct.map(|pct| LiveLuaBindingValue {
            label: Some(format!("{pct}%")),
            value: Some(i32::from(pct.min(100)) * 10),
            ..LiveLuaBindingValue::default()
        }),
        "audio.volume_level" => snapshot.volume_pct.map(|pct| LiveLuaBindingValue {
            sublabel: Some(format!("{pct}%")),
            value: Some(i32::from(pct.min(100)) * 10),
            ..LiveLuaBindingValue::default()
        }),
        "audio.muted" => snapshot.muted.map(|muted| LiveLuaBindingValue {
            active: Some(muted),
            value: Some(i32::from(muted)),
            ..LiveLuaBindingValue::default()
        }),
        "host.active_target" => snapshot
            .active_target
            .as_ref()
            .map(|t| LiveLuaBindingValue {
                label: Some(t.clone()),
                ..LiveLuaBindingValue::default()
            }),
        "media.title" => (!snapshot.media.title.is_empty()).then(|| LiveLuaBindingValue {
            label: Some(snapshot.media.title.clone()),
            ..LiveLuaBindingValue::default()
        }),
        "media.artist" => (!snapshot.media.artist.is_empty()).then(|| LiveLuaBindingValue {
            label: Some(snapshot.media.artist.clone()),
            ..LiveLuaBindingValue::default()
        }),
        "media.album" => (!snapshot.media.album.is_empty()).then(|| LiveLuaBindingValue {
            label: Some(snapshot.media.album.clone()),
            ..LiveLuaBindingValue::default()
        }),
        "media.is_playing" => Some(LiveLuaBindingValue {
            active: Some(snapshot.media.is_playing),
            value: Some(i32::from(snapshot.media.is_playing)),
            ..LiveLuaBindingValue::default()
        }),
        "media.progress" => Some(LiveLuaBindingValue {
            active: Some(snapshot.media.is_playing),
            value: Some(snapshot.media.progress_permille.clamp(0, 1000)),
            ..LiveLuaBindingValue::default()
        }),
        "media.source" => {
            let label = snapshot.media.source_label.clone().unwrap_or_else(|| {
                let count = if snapshot.media.sessions.is_empty() {
                    usize::from(
                        snapshot.media.source_app.is_some() || !snapshot.media.title.is_empty(),
                    )
                } else {
                    snapshot.media.sessions.len()
                };
                format_media_source_label(snapshot.media.source_app.as_deref(), count)
            });
            Some(LiveLuaBindingValue {
                label: Some(label),
                sublabel: snapshot.media.selected_source_id.clone(),
                active: Some(snapshot.media.selected_source_id.is_some()),
                value: Some(i32::try_from(snapshot.media.sessions.len()).unwrap_or(i32::MAX)),
            })
        }
        key if key.starts_with("lua:") => snapshot.lua_bindings.get(key).cloned(),
        _ => None,
    }
}

/// Returns a deterministic map of all currently populated live bindings from `snapshot`,
/// including `audio.mic_muted`, `window.app`, and `window.title`.
#[must_use]
pub fn live_bindings(snapshot: &LiveStateSnapshot) -> BTreeMap<String, LiveLuaBindingValue> {
    const BUILTIN_KEYS: [&str; 17] = [
        "audio.mic_muted",
        "audio.muted",
        "audio.volume_level",
        "audio.volume_pct",
        "clock.date",
        "clock.time",
        "host.active_target",
        "media.album",
        "media.artist",
        "media.is_playing",
        "media.progress",
        "media.title",
        "sys.cpu_bar",
        "sys.cpu_pct",
        "sys.ram_bar",
        "sys.ram_pct",
        "sys.ram_used_gb",
    ];
    let mut out = BTreeMap::new();
    for key in BUILTIN_KEYS {
        if let Some(val) = eval_binding(snapshot, key) {
            out.insert(key.to_owned(), val);
        }
    }
    for key in ["media.source", "window.app", "window.title"] {
        if let Some(val) = eval_binding(snapshot, key) {
            out.insert(key.to_owned(), val);
        }
    }
    for (k, v) in &snapshot.lua_bindings {
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Public TLS pinning metadata exposed by `GET /api/v1/hub/pairing` for provisioning Wi-Fi decks.
///
/// Never contains PSKs or API bearer tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPairingInfo {
    /// Bound `wss://` TCP port when the TLS WebSocket listener is active.
    pub wss_port: Option<u16>,
    /// Lowercase 64-char SHA-256 hex fingerprint of the Hub's ECDSA P-256 leaf DER cert.
    pub cert_sha256_hex: Option<String>,
    /// PEM-encoded public Hub certificate.
    pub cert_pem: Option<String>,
    /// Auto-detected and explicitly configured `wss://` deck URLs prioritized for LAN IPv4
    /// reachability (e.g. `["wss://192.168.0.121:4171/ws/deck"]`).
    #[serde(default)]
    pub suggested_wss_urls: Vec<String>,
}

/// Terminal reason reported when [`run_deck_session`] finishes cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Peer closed stream / USB cable disconnected (EOF or I/O error).
    TransportClosed {
        device_id: String,
        session_id: u64,
        released_keys: usize,
    },
    /// Session was superseded by a newer authenticated session for the same `device_id`.
    Superseded {
        device_id: String,
        session_id: u64,
        new_session_id: u64,
        released_keys: usize,
    },
    /// Session was cancelled externally (e.g. `release-serial` or Hub shutdown).
    Cancelled {
        device_id: String,
        session_id: u64,
        released_keys: usize,
    },
}

/// Rolling percentile statistics for touch->Agent execution latency (in microseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyStats {
    /// Number of samples currently in the rolling window.
    pub sample_count: usize,
    /// Median (50th percentile) latency in microseconds.
    pub p50_us: u64,
    /// 95th percentile latency in microseconds.
    pub p95_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
    /// Maximum latency observed in the rolling window in microseconds.
    pub max_us: u64,
}

#[derive(Debug)]
struct LatencyTracker {
    samples: VecDeque<u64>,
    capacity: usize,
}

impl LatencyTracker {
    fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    fn record_us(&mut self, micros: u64) {
        if self.samples.len() >= self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(micros);
    }

    fn snapshot(&self) -> LatencyStats {
        if self.samples.is_empty() {
            return LatencyStats::default();
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let len = sorted.len();
        LatencyStats {
            sample_count: len,
            p50_us: percentile_nearest_rank(&sorted, 50),
            p95_us: percentile_nearest_rank(&sorted, 95),
            p99_us: percentile_nearest_rank(&sorted, 99),
            max_us: sorted[len - 1],
        }
    }
}

fn percentile_nearest_rank(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_mul(pct).div_ceil(100)).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Debug)]
struct DeviceRuntimeState {
    latest_telemetry: Option<Telemetry>,
    applied_scene_rev: Option<u64>,
    latency: LatencyTracker,
    framing_errors: u64,
    protocol_errors: u64,
    events_processed: u64,
    events_deduplicated: u64,
}

impl Default for DeviceRuntimeState {
    fn default() -> Self {
        Self {
            latest_telemetry: None,
            applied_scene_rev: None,
            latency: LatencyTracker::new(LATENCY_WINDOW_CAPACITY),
            framing_errors: 0,
            protocol_errors: 0,
            events_processed: 0,
            events_deduplicated: 0,
        }
    }
}

/// Bounded deduplication ring for `(event_id, kind)` within a single session.
#[derive(Debug)]
struct EventDeduplicator {
    order: VecDeque<(u64, InputKind)>,
    seen: HashSet<(u64, InputKind)>,
    capacity: usize,
}

impl EventDeduplicator {
    fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::with_capacity(capacity),
            seen: HashSet::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    /// Returns `true` if this event is a duplicate and must NOT be re-executed.
    fn is_duplicate_or_record(&mut self, event_id: u64, kind: InputKind) -> bool {
        if kind == InputKind::SliderMove {
            return false;
        }
        let key = (event_id, kind);
        if self.seen.contains(&key) {
            return true;
        }
        if self.order.len() >= self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.seen.remove(&evicted);
        }
        self.order.push_back(key);
        self.seen.insert(key);
        false
    }
}

/// Bounded 64-entry / 768 KiB LRU tracking assets known to be cached on a single connected deck
/// (matches firmware `kMaxCachedAssets = 64` and 1 MiB PSRAM eviction budget with headroom).
#[derive(Debug, Default)]
struct KnownAssetsLru {
    entries: VecDeque<([u8; 16], usize)>,
    total_bytes: usize,
}

impl KnownAssetsLru {
    fn contains(&self, hash16: &[u8; 16]) -> bool {
        self.entries.iter().any(|(h, _)| h == hash16)
    }

    fn mark_known(&mut self, hash16: [u8; 16], byte_len: usize) {
        if byte_len > MAX_DEVICE_KNOWN_ASSET_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(h, _)| h == &hash16)
            && let Some((_, prev_len)) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(prev_len);
        }
        while self.entries.len() >= MAX_DEVICE_KNOWN_ASSETS
            || self.total_bytes.saturating_add(byte_len) > MAX_DEVICE_KNOWN_ASSET_BYTES
        {
            let Some((_, evicted_len)) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted_len);
        }
        self.entries.push_back((hash16, byte_len));
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    const fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

#[derive(Debug)]
enum SessionControl {
    Supersede {
        new_session_id: u64,
        reason: Option<String>,
    },
    /// Live scene edit broadcast (`PUT /api/v1/scene`): keeps the 64-entry `known_assets` LRU.
    PushScene,
    /// Explicit full resync (`POST /api/v1/devices/{id}/scene/resync`): clears `known_assets` LRU
    /// so evicted device assets are cleanly re-probed/re-uploaded.
    ResyncScene,
    /// Reassign this active session to `profile_id` and push that profile's scene.
    SetProfile {
        profile_id: String,
    },
    SendWidgetPatch(WidgetPatch),
    SendToast(Toast),
    SendOverlayShow(OverlayShow),
    SendOverlayDismiss(OverlayDismiss),
    ProvisionNet {
        req: Box<ProvisionNet>,
        reply: oneshot::Sender<Result<ProvisionNetAck, SessionControlError>>,
    },
}

#[derive(Debug, Clone)]
struct ActiveSessionHandle {
    session_id: u64,
    transport: ActiveTransport,
    port_name: Option<String>,
    fw_version: String,
    screen_w: u16,
    screen_h: u16,
    negotiated_caps: u64,
    scene_profile: String,
    applied_scene_rev: Option<u64>,
    ctrl_tx: mpsc::Sender<SessionControl>,
    cancel: CancellationToken,
}

impl ActiveSessionHandle {
    const fn has_overlay_modal_cap(&self) -> bool {
        (self.negotiated_caps & (CAP_OVERLAY_MODAL as u64)) != 0
    }
}

#[derive(Default)]
struct SessionTable {
    active: HashMap<String, ActiveSessionHandle>,
    highest_session_id: HashMap<String, u64>,
}

enum RegisterSessionResult {
    Registered {
        displaced: Option<ActiveSessionHandle>,
    },
    AlreadySuperseded {
        authoritative_session_id: u64,
    },
}

/// Serializable device status view exposed by `GET /api/v1/devices`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    /// Persistent device identifier.
    pub device_id: String,
    /// Human-readable device name.
    pub name: String,
    /// Whether an authenticated session is currently active.
    pub connected: bool,
    /// Active monotonic session ID, if connected.
    pub session_id: Option<u64>,
    /// Active transport (`Usb` or `Wifi`), if connected.
    pub transport: Option<ActiveTransport>,
    /// OS serial port path, if connected over USB.
    pub port_name: Option<String>,
    /// Firmware version reported in `Hello`, if connected.
    pub fw_version: Option<String>,
    /// Display width in pixels reported in `Hello`.
    pub screen_w: Option<u16>,
    /// Display height in pixels reported in `Hello`.
    pub screen_h: Option<u16>,
    /// Latest committed scene revision acknowledged by the device.
    pub applied_scene_rev: Option<u64>,
    /// Resolved scene profile ID assigned to this device (e.g. `"default"` or `"7b-studio"`).
    pub scene_profile: String,
    /// Persisted per-device display backlight / sleep policy.
    pub display_power: DeviceDisplayPowerConfig,
    /// Whether serial port ownership is currently released for flashing.
    pub serial_released: bool,
    /// Latest device health and power telemetry, if received.
    pub latest_telemetry: Option<Telemetry>,
    /// Rolling touch->Agent execution latency statistics in microseconds.
    pub latency: LatencyStats,
    /// Count of COBS/CRC framing errors recovered on this device.
    pub framing_errors: u64,
    /// Count of CBOR/protocol errors observed on this device.
    pub protocol_errors: u64,
    /// Count of unique input events processed for this device.
    pub events_processed: u64,
    /// Count of duplicate input events suppressed for this device.
    pub events_deduplicated: u64,
}

/// Error returned by Hub Scripts CRUD & Hot-Reload operations.
#[derive(Debug)]
pub enum ScriptApiError {
    ScriptsDirNotConfigured,
    LuaNotConfigured,
    InvalidPath(String),
    PathEscape(String),
    NotFound(String),
    CannotDeleteEntry,
    InvalidContent(String),
    BinaryBytecodeForbidden(String),
    ContentTooLarge(String),
    ReloadFailed {
        message: String,
        line: Option<u32>,
        saved: bool,
        previous_generation_kept: bool,
    },
    Io(String),
}

impl From<ScriptPathError> for ScriptApiError {
    fn from(err: ScriptPathError) -> Self {
        match err {
            ScriptPathError::Invalid(m) => Self::InvalidPath(m),
            ScriptPathError::Escape(m) => Self::PathEscape(m),
            ScriptPathError::NotFound(m) => Self::NotFound(m),
            ScriptPathError::Io(m) => Self::Io(m),
        }
    }
}

/// Outcome returned by [`HubState::put_and_reload_script`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutScriptOutcome {
    pub path: String,
    pub saved: bool,
    pub reloaded: bool,
    pub handlers: Vec<String>,
    pub timers: usize,
}

/// Outcome returned by [`HubState::delete_and_reload_script`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteScriptOutcome {
    pub path: String,
    pub deleted: bool,
    pub reloaded_scripts: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reload_errors: BTreeMap<String, String>,
}

struct LuaDispatchTable {
    supervisor: Arc<LuaSupervisor>,
    handlers: HashMap<String, Vec<String>>,
    handler_files: BTreeMap<String, Vec<String>>,
    reports: BTreeMap<String, LoadReport>,
    errors: BTreeMap<String, String>,
    cancel: CancellationToken,
}

struct BuiltLuaDispatch {
    handlers: HashMap<String, Vec<String>>,
    handler_files: BTreeMap<String, Vec<String>>,
    lua_templates: BTreeMap<String, MetaWidgetTemplate>,
}

fn build_lua_dispatch_and_templates(reports: &BTreeMap<String, LoadReport>) -> BuiltLuaDispatch {
    let mut handlers: HashMap<String, Vec<String>> = HashMap::new();
    let mut handler_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut lua_templates: BTreeMap<String, MetaWidgetTemplate> = BTreeMap::new();
    for report in reports.values() {
        for handler in &report.handlers {
            let script_list = handlers.entry(handler.clone()).or_default();
            if !script_list.iter().any(|s| s == &report.script_id) {
                script_list.push(report.script_id.clone());
            }
            let rel_file = report
                .handler_sources
                .get(handler)
                .cloned()
                .unwrap_or_else(|| format!("{}.lua", report.script_id));
            let file_list = handler_files.entry(handler.clone()).or_default();
            if !file_list.iter().any(|f| f == &rel_file) {
                file_list.push(rel_file);
            }
        }
        for def in &report.widget_templates {
            if is_builtin_meta_widget_id(&def.id) {
                tracing::warn!(
                    script_id = %report.script_id,
                    template_id = %def.id,
                    "ignoring Lua widget template conflicting with built-in meta-widget"
                );
                continue;
            }
            match from_lua_template(def) {
                Ok(tpl) => {
                    lua_templates.insert(tpl.id.clone(), tpl);
                }
                Err(err) => {
                    tracing::warn!(
                        script_id = %report.script_id,
                        template_id = %def.id,
                        error = %err,
                        "ignoring invalid Lua widget template"
                    );
                }
            }
        }
    }
    BuiltLuaDispatch {
        handlers,
        handler_files,
        lua_templates,
    }
}

/// Cache key for transcoded Lucide icons: `(normalized_name, color_rgb, size_px, stroke_width_x10)`.
type IconCacheKey = (String, u32, u16, u8);

/// Hard upper bound on entries retained in [`IconLruCache`] (bounds memory even if callers
/// request arbitrary icon color/size combinations over long Hub uptime).
pub const MAX_ICON_CACHE_ENTRIES: usize = 512;

/// Bounded LRU map from `(name, color_rgb, size_px, stroke_width_x10)` to `hash16`.
#[derive(Debug, Default)]
struct IconLruCache {
    entries: HashMap<IconCacheKey, ([u8; 16], u64)>,
    tick: u64,
}

impl IconLruCache {
    fn get(&mut self, key: &IconCacheKey) -> Option<[u8; 16]> {
        let entry = self.entries.get_mut(key)?;
        self.tick = self.tick.wrapping_add(1);
        entry.1 = self.tick;
        Some(entry.0)
    }

    fn remove(&mut self, key: &IconCacheKey) {
        self.entries.remove(key);
    }

    fn insert(&mut self, key: IconCacheKey, hash16: [u8; 16]) {
        self.tick = self.tick.wrapping_add(1);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= MAX_ICON_CACHE_ENTRIES
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(key, (hash16, self.tick));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Default foreground color used when resolving a Lucide icon with no explicit or inherited RGB.
const DEFAULT_ICON_FG_RGB: u32 = 0x00F1_F5F9;

/// Default top-level button icon canvas size in pixels.
const DEFAULT_WIDGET_ICON_SIZE_PX: u16 = 36;

/// Default composite button/generic node icon canvas size in pixels.
const DEFAULT_COMPOSITE_BUTTON_ICON_SIZE_PX: u16 = 24;

/// Default composite `Image` node icon canvas size in pixels.
const DEFAULT_COMPOSITE_IMAGE_ICON_SIZE_PX: u16 = 32;

/// Default Lucide icon stroke width multiplied by 10 (`2.0`).
const DEFAULT_ICON_STROKE_WIDTH_X10: u8 = 20;

fn resolve_icon_into(
    assets: &HubAssetStore,
    icon_cache: &Mutex<IconLruCache>,
    name: &str,
    color_rgb: u32,
    size_px: u16,
    stroke_width_x10: u8,
) -> Result<AssetMetadata, HubAssetError> {
    let norm = normalize_icon_name(name)
        .ok_or_else(|| HubAssetError::Transcode(AssetError::UnknownIcon(name.to_owned())))?;
    let masked_rgb = color_rgb & MAX_RGB_COLOR;
    let clamped_size = size_px.clamp(MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX);
    let clamped_sw = stroke_width_x10.clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10);
    let key = (norm.to_owned(), masked_rgb, clamped_size, clamped_sw);

    let cached_hash16 = icon_cache.lock().ok().and_then(|mut guard| guard.get(&key));
    if let Some(hash16) = cached_hash16 {
        if let Some(encoded) = assets.get_by_hash16(&hash16) {
            return Ok(AssetMetadata::from_encoded(&encoded));
        }
        // Evicted from HubAssetStore LRU -> purge stale cache mapping before re-transcoding.
        if let Ok(mut guard) = icon_cache.lock() {
            guard.remove(&key);
        }
    }

    let encoded = transcode_lucide_icon(norm, masked_rgb, clamped_size, clamped_sw)?;
    let hash16 = encoded.hash16;
    let meta = assets.insert_encoded(encoded)?;
    if let Ok(mut guard) = icon_cache.lock() {
        guard.insert(key, hash16);
    }
    Ok(meta)
}

fn map_icon_err_to_scene_err(err: HubAssetError) -> SceneError {
    match err {
        HubAssetError::Transcode(AssetError::UnknownIcon(name)) => SceneError::UnknownIcon(name),
        other => SceneError::IconRender(other.to_string()),
    }
}

fn scene_has_any_icons(scene: &SceneDocument) -> bool {
    scene.tabs.iter().any(|tab| {
        tab.widgets.iter().any(|w| {
            w.icon.is_some()
                || w.active_icon.is_some()
                || w.nodes
                    .iter()
                    .any(|n| n.icon.is_some() || n.active_icon.is_some())
        })
    })
}

fn resolve_scene_icons_into(
    assets: &HubAssetStore,
    icon_cache: &Mutex<IconLruCache>,
    scene: &mut SceneDocument,
) -> Result<(), SceneError> {
    for tab in &mut scene.tabs {
        for widget in &mut tab.widgets {
            let widget_fg = widget.fg_rgb;
            let widget_default_size = widget
                .icon
                .as_ref()
                .and_then(|i| i.size_px)
                .unwrap_or(DEFAULT_WIDGET_ICON_SIZE_PX);
            if let Some(ref spec) = widget.icon {
                let color =
                    spec.color_rgb.or(widget_fg).unwrap_or(DEFAULT_ICON_FG_RGB) & MAX_RGB_COLOR;
                let size = spec.size_px.unwrap_or(DEFAULT_WIDGET_ICON_SIZE_PX);
                let stroke = spec
                    .stroke_width_x10
                    .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                let meta = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke)
                    .map_err(map_icon_err_to_scene_err)?;
                widget.img_hash16 = Some(meta.hash16_hex);
            }
            // Pre-transcode and warm cache for `active_icon` without overwriting default `img_hash16`.
            if let Some(ref spec) = widget.active_icon {
                let color = spec
                    .color_rgb
                    .or(widget.active_fg_rgb)
                    .or(widget_fg)
                    .unwrap_or(DEFAULT_ICON_FG_RGB)
                    & MAX_RGB_COLOR;
                let size = spec.size_px.unwrap_or(widget_default_size);
                let stroke = spec
                    .stroke_width_x10
                    .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                let _ = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke)
                    .map_err(map_icon_err_to_scene_err)?;
            }
            for node in &mut widget.nodes {
                let fallback_size = match node.kind {
                    CompositeNodeKind::Image => DEFAULT_COMPOSITE_IMAGE_ICON_SIZE_PX,
                    _ => DEFAULT_COMPOSITE_BUTTON_ICON_SIZE_PX,
                };
                let node_default_size = node
                    .icon
                    .as_ref()
                    .and_then(|i| i.size_px)
                    .unwrap_or(fallback_size);
                if let Some(ref spec) = node.icon {
                    let color = spec
                        .color_rgb
                        .or(node.fg_rgb)
                        .or(widget_fg)
                        .unwrap_or(DEFAULT_ICON_FG_RGB)
                        & MAX_RGB_COLOR;
                    let size = spec.size_px.unwrap_or(fallback_size);
                    let stroke = spec
                        .stroke_width_x10
                        .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                    let meta =
                        resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke)
                            .map_err(map_icon_err_to_scene_err)?;
                    node.img_hash16 = Some(meta.hash16_hex);
                }
                if let Some(ref spec) = node.active_icon {
                    let color = spec
                        .color_rgb
                        .or(node.active_fg_rgb)
                        .or(node.fg_rgb)
                        .or(widget_fg)
                        .unwrap_or(DEFAULT_ICON_FG_RGB)
                        & MAX_RGB_COLOR;
                    let size = spec.size_px.unwrap_or(node_default_size);
                    let stroke = spec
                        .stroke_width_x10
                        .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                    let _ = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke)
                        .map_err(map_icon_err_to_scene_err)?;
                }
            }
        }
    }
    Ok(())
}

/// Self-heal any evicted Lucide scene icons back into [`HubAssetStore`] on demand without
/// mutating `scene` (e.g., if heavy album-art churn evicted static icons from the LRU).
fn ensure_scene_icons_cached(
    assets: &HubAssetStore,
    icon_cache: &Mutex<IconLruCache>,
    scene: &SceneDocument,
) {
    for tab in &scene.tabs {
        for widget in &tab.widgets {
            let widget_fg = widget.fg_rgb;
            let widget_default_size = widget
                .icon
                .as_ref()
                .and_then(|i| i.size_px)
                .unwrap_or(DEFAULT_WIDGET_ICON_SIZE_PX);
            if let Some(ref spec) = widget.icon {
                let color =
                    spec.color_rgb.or(widget_fg).unwrap_or(DEFAULT_ICON_FG_RGB) & MAX_RGB_COLOR;
                let size = spec.size_px.unwrap_or(DEFAULT_WIDGET_ICON_SIZE_PX);
                let stroke = spec
                    .stroke_width_x10
                    .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                let _ = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke);
            }
            if let Some(ref spec) = widget.active_icon {
                let color = spec
                    .color_rgb
                    .or(widget.active_fg_rgb)
                    .or(widget_fg)
                    .unwrap_or(DEFAULT_ICON_FG_RGB)
                    & MAX_RGB_COLOR;
                let size = spec.size_px.unwrap_or(widget_default_size);
                let stroke = spec
                    .stroke_width_x10
                    .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                let _ = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke);
            }
            for node in &widget.nodes {
                let fallback_size = match node.kind {
                    CompositeNodeKind::Image => DEFAULT_COMPOSITE_IMAGE_ICON_SIZE_PX,
                    _ => DEFAULT_COMPOSITE_BUTTON_ICON_SIZE_PX,
                };
                let node_default_size = node
                    .icon
                    .as_ref()
                    .and_then(|i| i.size_px)
                    .unwrap_or(fallback_size);
                if let Some(ref spec) = node.icon {
                    let color = spec
                        .color_rgb
                        .or(node.fg_rgb)
                        .or(widget_fg)
                        .unwrap_or(DEFAULT_ICON_FG_RGB)
                        & MAX_RGB_COLOR;
                    let size = spec.size_px.unwrap_or(fallback_size);
                    let stroke = spec
                        .stroke_width_x10
                        .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                    let _ = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke);
                }
                if let Some(ref spec) = node.active_icon {
                    let color = spec
                        .color_rgb
                        .or(node.active_fg_rgb)
                        .or(node.fg_rgb)
                        .or(widget_fg)
                        .unwrap_or(DEFAULT_ICON_FG_RGB)
                        & MAX_RGB_COLOR;
                    let size = spec.size_px.unwrap_or(node_default_size);
                    let stroke = spec
                        .stroke_width_x10
                        .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                    let _ = resolve_icon_into(assets, icon_cache, &spec.name, color, size, stroke);
                }
            }
        }
    }
}

struct ActiveStyleTarget<'a> {
    default_icon: Option<&'a IconSpec>,
    default_img_hash16: Option<&'a str>,
    active_icon: Option<&'a IconSpec>,
    default_label: &'a str,
    active_label: Option<&'a str>,
    default_bg_rgb: Option<u32>,
    active_bg_rgb: Option<u32>,
    default_fg_rgb: Option<u32>,
    active_fg_rgb: Option<u32>,
    default_icon_size: u16,
}

fn find_active_style_target<'a>(
    scene: &'a SceneDocument,
    widget_id: &str,
) -> Option<ActiveStyleTarget<'a>> {
    for tab in &scene.tabs {
        for widget in &tab.widgets {
            if widget.id == widget_id {
                return Some(ActiveStyleTarget {
                    default_icon: widget.icon.as_ref(),
                    default_img_hash16: widget.img_hash16.as_deref(),
                    active_icon: widget.active_icon.as_ref(),
                    default_label: widget.label.as_str(),
                    active_label: widget.active_label.as_deref(),
                    default_bg_rgb: widget.bg_rgb,
                    active_bg_rgb: widget.active_bg_rgb,
                    default_fg_rgb: widget.fg_rgb,
                    active_fg_rgb: widget.active_fg_rgb,
                    default_icon_size: DEFAULT_WIDGET_ICON_SIZE_PX,
                });
            }
            for node in &widget.nodes {
                if node.id.as_deref() == Some(widget_id) {
                    let default_icon_size = match node.kind {
                        CompositeNodeKind::Image => DEFAULT_COMPOSITE_IMAGE_ICON_SIZE_PX,
                        _ => DEFAULT_COMPOSITE_BUTTON_ICON_SIZE_PX,
                    };
                    return Some(ActiveStyleTarget {
                        default_icon: node.icon.as_ref(),
                        default_img_hash16: node.img_hash16.as_deref(),
                        active_icon: node.active_icon.as_ref(),
                        default_label: node.text.as_deref().unwrap_or(""),
                        active_label: node.active_label.as_deref(),
                        default_bg_rgb: node.bg_rgb,
                        active_bg_rgb: node.active_bg_rgb,
                        default_fg_rgb: node.fg_rgb.or(widget.fg_rgb),
                        active_fg_rgb: node.active_fg_rgb,
                        default_icon_size,
                    });
                }
            }
        }
    }
    None
}

/// Walk every tab, widget, and composite node in `scene` and resolve any `icon` specification
/// into a cached LVGL `RGB565A8` asset registered in `state.assets()`, setting `img_hash16`.
///
/// Widgets and composite nodes with `icon: None` preserve their existing `img_hash16` untouched.
pub fn resolve_scene_icons(state: &HubState, scene: &mut SceneDocument) -> Result<(), SceneError> {
    resolve_scene_icons_into(&state.assets, &state.icon_cache, scene)
}

/// Central shared Hub state owned across session actors, the USB scanner, and the Control API.
///
/// All internal locks are synchronous `std::sync::{Mutex, RwLock}` and are **never** held across
/// `.await` points (except `scene_mutation_lock`, a dedicated async mutex serializing
/// `PUT /api/v1/scene` disk persistence without blocking readers or deck sessions).
pub struct HubState {
    config: HubConfig,
    paired_devices: RwLock<Vec<PairedDevice>>,
    targets: Arc<TargetRegistry>,
    serial_leases: Arc<SerialLeaseManager>,
    assets: Arc<HubAssetStore>,
    icon_cache: Arc<Mutex<IconLruCache>>,
    transcode_permits: Arc<Semaphore>,
    store: Option<Arc<HubStore>>,
    pairing_info: RwLock<HubPairingInfo>,
    live_state: RwLock<LiveStateSnapshot>,
    media_sessions: RwLock<(Option<String>, Vec<MediaSessionInfo>)>,
    media_refresh_notify: Arc<Notify>,
    profiles: RwLock<BTreeMap<String, Arc<SceneDocument>>>,
    device_prefs: RwLock<HashMap<String, DevicePrefs>>,
    scene_mutation_lock: tokio::sync::Mutex<()>,
    user_meta_widgets: RwLock<BTreeMap<String, MetaWidgetTemplate>>,
    lua_meta_widgets: RwLock<BTreeMap<String, MetaWidgetTemplate>>,
    meta_widgets_mutation_lock: tokio::sync::Mutex<()>,
    scripts_dir: RwLock<Option<PathBuf>>,
    lua_reload_lock: tokio::sync::Mutex<()>,
    lua_dispatch: RwLock<Option<Arc<LuaDispatchTable>>>,
    next_session_id: AtomicU64,
    next_patch_seq: AtomicU64,
    sessions: Mutex<SessionTable>,
    overlay_rate_limits: Mutex<HashMap<String, VecDeque<Instant>>>,
    device_status: Mutex<HashMap<String, DeviceRuntimeState>>,
    last_master_volume_drag: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for HubState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubState")
            .field("hub_id", &self.config.hub_id)
            .field("active_devices", &self.active_device_count())
            .field("targets", &self.targets)
            .finish_non_exhaustive()
    }
}

fn load_merged_paired_devices(
    config_devices: &[PairedDevice],
    store: Option<&HubStore>,
) -> Vec<PairedDevice> {
    let mut merged = config_devices.to_vec();
    let Some(disk_store) = store else {
        return merged;
    };
    match disk_store.load_paired_device_keys() {
        Ok(persisted) => {
            let loaded_count = persisted.len();
            for dev in persisted {
                if let Some(existing) = merged.iter_mut().find(|d| d.device_id == dev.device_id) {
                    *existing = dev;
                } else {
                    merged.push(dev);
                }
            }
            if loaded_count > 0 {
                tracing::info!(
                    count = loaded_count,
                    path = %disk_store.paired_device_keys_path().display(),
                    "preloaded persisted paired device keys"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed loading persisted paired_device_keys.json; continuing with configured devices"
            );
        }
    }
    merged
}

impl HubState {
    /// Construct and validate shared [`HubState`] without disk persistence.
    pub fn new(
        config: HubConfig,
        targets: Arc<TargetRegistry>,
        scene: SceneDocument,
    ) -> Result<Self, ConfigError> {
        Self::with_store(config, targets, scene, None)
    }

    /// Construct and validate shared [`HubState`] with optional atomic [`HubStore`] persistence.
    ///
    /// When `store` is `Some`, preloads valid persisted `.lvgl` asset blobs from
    /// `<data_dir>/assets/` into [`HubAssetStore`] so `scene.json` icons survive Hub restarts.
    #[allow(clippy::too_many_lines)]
    pub fn with_store(
        config: HubConfig,
        targets: Arc<TargetRegistry>,
        mut scene: SceneDocument,
        store: Option<Arc<HubStore>>,
    ) -> Result<Self, ConfigError> {
        config.validate()?;
        let assets = Arc::new(HubAssetStore::default());
        let icon_cache = Arc::new(Mutex::new(IconLruCache::default()));
        let mut initial_user_meta_widgets = BTreeMap::new();
        let mut initial_profiles: BTreeMap<String, Arc<SceneDocument>> = BTreeMap::new();
        let mut initial_device_prefs: HashMap<String, DevicePrefs> = HashMap::new();
        let initial_paired_devices =
            load_merged_paired_devices(&config.paired_devices, store.as_deref());
        if let Some(ref disk_store) = store {
            match disk_store.load_asset_blobs() {
                Ok(blobs) => {
                    let mut loaded = 0usize;
                    for blob in blobs {
                        if assets.insert_encoded(blob).is_ok() {
                            loaded += 1;
                        }
                    }
                    if loaded > 0 {
                        tracing::info!(
                            count = loaded,
                            dir = %disk_store.assets_dir().display(),
                            "preloaded persisted LVGL assets into HubAssetStore"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed loading persisted assets directory; starting with empty asset cache"
                    );
                }
            }
            match disk_store.load_meta_widgets() {
                Ok(Some(templates)) => {
                    let loaded_count = templates.len();
                    for tpl in templates {
                        initial_user_meta_widgets.insert(tpl.id.clone(), tpl);
                    }
                    if loaded_count > 0 {
                        tracing::info!(
                            count = loaded_count,
                            path = %disk_store.meta_widgets_path().display(),
                            "preloaded persisted user meta-widget templates"
                        );
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed loading persisted meta_widgets.json; starting with built-in templates only"
                    );
                }
            }
            match disk_store.load_all_profile_scenes() {
                Ok(loaded_profiles) => {
                    for (pid, mut pscene) in loaded_profiles {
                        if let Err(err) =
                            resolve_scene_icons_into(&assets, &icon_cache, &mut pscene)
                        {
                            tracing::warn!(
                                profile_id = %pid,
                                error = %err,
                                "failed resolving one or more Lucide icons in persisted profile"
                            );
                        }
                        initial_profiles.insert(pid, Arc::new(pscene));
                    }
                    if !initial_profiles.is_empty() {
                        tracing::info!(
                            count = initial_profiles.len(),
                            dir = %disk_store.scenes_dir().display(),
                            "preloaded persisted named scene profiles"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed loading persisted scenes directory; starting with default profile only"
                    );
                }
            }
            match disk_store.load_paired_devices() {
                Ok(Some(metas)) => {
                    for meta in metas {
                        let scene_profile = match meta.scene_profile {
                            Some(ref pid) if pid == DEFAULT_PROFILE_ID => None,
                            Some(pid) if validate_profile_id(&pid).is_ok() => {
                                if initial_profiles.contains_key(&pid) {
                                    Some(pid)
                                } else {
                                    tracing::warn!(
                                        device_id = %meta.device_id,
                                        profile_id = %pid,
                                        "device assigned to missing profile; falling back to default"
                                    );
                                    None
                                }
                            }
                            Some(bad) => {
                                tracing::warn!(
                                    device_id = %meta.device_id,
                                    profile_id = %bad,
                                    "device assigned to invalid profile id; falling back to default"
                                );
                                None
                            }
                            None => None,
                        };
                        let display_power = if meta.display_power.validate().is_ok() {
                            meta.display_power
                        } else {
                            tracing::warn!(
                                device_id = %meta.device_id,
                                "persisted display_power out of bounds; using defaults"
                            );
                            DeviceDisplayPowerConfig::default()
                        };
                        initial_device_prefs.insert(
                            meta.device_id,
                            DevicePrefs {
                                scene_profile,
                                display_power,
                            },
                        );
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed loading persisted devices.json preferences; using defaults"
                    );
                }
            }
        }
        if let Err(err) = resolve_scene_icons_into(&assets, &icon_cache, &mut scene) {
            tracing::warn!(
                error = %err,
                "failed resolving one or more Lucide icons in initial scene"
            );
        }
        initial_profiles.insert(DEFAULT_PROFILE_ID.to_owned(), Arc::new(scene));
        let (clock_time, clock_date) = crate::local_wall_clock_strings();
        let initial_live_state = LiveStateSnapshot {
            clock_time,
            clock_date,
            active_target: targets.active_target_id(),
            ..LiveStateSnapshot::default()
        };
        Ok(Self {
            config,
            paired_devices: RwLock::new(initial_paired_devices),
            targets,
            serial_leases: Arc::new(SerialLeaseManager::new()),
            assets,
            icon_cache,
            transcode_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_TRANSCODES)),
            store,
            pairing_info: RwLock::new(HubPairingInfo::default()),
            live_state: RwLock::new(initial_live_state),
            media_sessions: RwLock::new((None, Vec::new())),
            media_refresh_notify: Arc::new(Notify::new()),
            profiles: RwLock::new(initial_profiles),
            device_prefs: RwLock::new(initial_device_prefs),
            scene_mutation_lock: tokio::sync::Mutex::new(()),
            user_meta_widgets: RwLock::new(initial_user_meta_widgets),
            lua_meta_widgets: RwLock::new(BTreeMap::new()),
            meta_widgets_mutation_lock: tokio::sync::Mutex::new(()),
            scripts_dir: RwLock::new(None),
            lua_reload_lock: tokio::sync::Mutex::new(()),
            lua_dispatch: RwLock::new(None),
            next_session_id: AtomicU64::new(1),
            next_patch_seq: AtomicU64::new(1),
            sessions: Mutex::new(SessionTable::default()),
            overlay_rate_limits: Mutex::new(HashMap::new()),
            device_status: Mutex::new(HashMap::new()),
            last_master_volume_drag: Mutex::new(None),
        })
    }

    /// Borrow immutable [`HubConfig`].
    #[must_use]
    pub fn config(&self) -> &HubConfig {
        &self.config
    }

    /// Look up a paired device by `device_id` from the live runtime paired device registry.
    #[must_use]
    pub fn find_paired_device(&self, device_id: &str) -> Option<PairedDevice> {
        self.paired_devices
            .read()
            .ok()?
            .iter()
            .find(|dev| dev.device_id == device_id)
            .cloned()
    }

    /// Snapshot all currently paired devices (static config merged with runtime-paired devices).
    #[must_use]
    pub fn paired_devices_snapshot(&self) -> Vec<PairedDevice> {
        self.paired_devices
            .read()
            .map_or_default(|guard| guard.clone())
    }

    /// Pair a new deck device (or update an existing device's name/PSK) live at runtime without
    /// restarting `openplaten-hub`, persisting atomically to `HubStore` when attached.
    pub fn pair_device(
        &self,
        device_id: &str,
        name: Option<&str>,
        psk_hex: Option<&str>,
    ) -> Result<PairDeviceOutcome, PairDeviceError> {
        if device_id.is_empty() || device_id.len() > MAX_DEVICE_ID_LEN {
            return Err(PairDeviceError::InvalidDeviceId(format!(
                "device_id must be 1..={MAX_DEVICE_ID_LEN} ASCII characters"
            )));
        }
        if !device_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        {
            return Err(PairDeviceError::InvalidDeviceId(
                "device_id may only contain ASCII [a-zA-Z0-9._:-]".to_owned(),
            ));
        }

        let explicit_name = match name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(trimmed) => {
                if trimmed.len() > MAX_DEVICE_ID_LEN {
                    return Err(PairDeviceError::InvalidName(format!(
                        "name must be at most {MAX_DEVICE_ID_LEN} bytes"
                    )));
                }
                if trimmed.chars().any(char::is_control) {
                    return Err(PairDeviceError::InvalidName(
                        "name cannot contain control characters".to_owned(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };

        let (psk, resolved_psk_hex): (Psk, Zeroizing<String>) = if let Some(raw_hex) = psk_hex {
            let mut decoded = hex::decode(raw_hex.trim()).map_err(|_| {
                PairDeviceError::InvalidPsk("psk_hex must be valid hexadecimal".to_owned())
            })?;
            if !(MIN_PSK_LEN..=MAX_PROVISION_PSK_LEN).contains(&decoded.len()) {
                let len = decoded.len();
                decoded.zeroize();
                return Err(PairDeviceError::InvalidPsk(format!(
                    "decoded PSK length {len} must be in {MIN_PSK_LEN}..={MAX_PROVISION_PSK_LEN} bytes"
                )));
            }
            let normalized_hex = Zeroizing::new(hex::encode(&decoded));
            let psk = match Psk::new(std::mem::take(&mut decoded)) {
                Ok(psk) => psk,
                Err(err) => {
                    decoded.zeroize();
                    return Err(PairDeviceError::InvalidPsk(err.to_string()));
                }
            };
            (psk, normalized_hex)
        } else {
            let mut raw = [0u8; 32];
            OsRng.fill_bytes(&mut raw);
            let generated_hex = Zeroizing::new(hex::encode(raw));
            let psk_res = Psk::new(raw.to_vec());
            raw.zeroize();
            let psk = psk_res.map_err(|err| PairDeviceError::InvalidPsk(err.to_string()))?;
            (psk, generated_hex)
        };

        let mut guard = self
            .paired_devices
            .write()
            .map_err(|_| PairDeviceError::LockPoisoned)?;

        let mut next_devices = guard.clone();
        let existing_pos = next_devices.iter().position(|d| d.device_id == device_id);
        let already_paired = existing_pos.is_some();
        let resolved_name = explicit_name.unwrap_or_else(|| {
            existing_pos
                .map(|idx| next_devices[idx].name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| device_id.to_owned())
        });

        let updated_entry = PairedDevice::new(device_id, psk, &resolved_name)
            .map_err(|err| PairDeviceError::InvalidDeviceId(err.to_string()))?;

        if let Some(idx) = existing_pos {
            next_devices[idx] = updated_entry;
        } else {
            next_devices.push(updated_entry);
        }

        if let Some(ref store) = self.store {
            store.save_paired_device_keys(&next_devices)?;
            let meta = self.build_paired_device_metas(&next_devices);
            store.save_paired_devices(&meta)?;
        }

        *guard = next_devices;
        drop(guard);

        tracing::info!(
            device_id = %device_id,
            name = %resolved_name,
            already_paired,
            "paired deck device at runtime"
        );

        Ok(PairDeviceOutcome {
            device_id: device_id.to_owned(),
            name: resolved_name,
            psk_hex: (*resolved_psk_hex).clone(),
            already_paired,
        })
    }

    /// Borrow the multi-target [`TargetRegistry`].
    #[must_use]
    pub fn targets(&self) -> &Arc<TargetRegistry> {
        &self.targets
    }

    /// Borrow the USB [`SerialLeaseManager`].
    #[must_use]
    pub fn serial_leases(&self) -> &Arc<SerialLeaseManager> {
        &self.serial_leases
    }

    /// Borrow the Hub's bounded LVGL asset store ([`HubAssetStore`]).
    #[must_use]
    pub fn assets(&self) -> &Arc<HubAssetStore> {
        &self.assets
    }

    /// Synchronously resolve a Lucide icon `(name, color_rgb, size_px, stroke_width_x10)` using
    /// the in-memory icon cache and register its transcoded `RGB565A8` asset in [`HubAssetStore`].
    pub fn resolve_icon_sync(
        &self,
        name: &str,
        color_rgb: u32,
        size_px: u16,
        stroke_width_x10: u8,
    ) -> Result<[u8; 16], HubAssetError> {
        let meta = resolve_icon_into(
            &self.assets,
            &self.icon_cache,
            name,
            color_rgb,
            size_px,
            stroke_width_x10,
        )?;
        parse_hash16_hex(&meta.hash16_hex)
    }

    /// Asynchronously resolve a Lucide icon, returning immediately on cache hit and gating
    /// cache-miss transcoding with `transcode_permits` inside `tokio::task::spawn_blocking`.
    pub async fn resolve_icon_async(
        &self,
        name: &str,
        color_rgb: u32,
        size_px: u16,
        stroke_width_x10: u8,
    ) -> Result<AssetMetadata, HubAssetError> {
        let norm = normalize_icon_name(name)
            .ok_or_else(|| HubAssetError::Transcode(AssetError::UnknownIcon(name.to_owned())))?;
        let masked_rgb = color_rgb & MAX_RGB_COLOR;
        let clamped_size = size_px.clamp(MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX);
        let clamped_sw = stroke_width_x10.clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10);
        let key = (norm.to_owned(), masked_rgb, clamped_size, clamped_sw);

        let cached_hash16 = self
            .icon_cache
            .lock()
            .ok()
            .and_then(|mut guard| guard.get(&key));
        if let Some(hash16) = cached_hash16 {
            if let Some(encoded) = self.assets.get_by_hash16(&hash16) {
                return Ok(AssetMetadata::from_encoded(&encoded));
            }
            if let Ok(mut guard) = self.icon_cache.lock() {
                guard.remove(&key);
            }
        }

        let permit = self
            .acquire_transcode_permit()
            .await
            .map_err(|_| HubAssetError::LockPoisoned)?;
        let assets = Arc::clone(&self.assets);
        let icon_cache = Arc::clone(&self.icon_cache);
        let owned_name = norm.to_owned();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            resolve_icon_into(
                &assets,
                &icon_cache,
                &owned_name,
                masked_rgb,
                clamped_size,
                clamped_sw,
            )
        })
        .await
        .map_err(|_| HubAssetError::LockPoisoned)?
    }

    /// Configure the active Lua scripts directory exposed by the Scripts Control API.
    pub fn set_scripts_dir(&self, dir: Option<PathBuf>) {
        if let Ok(mut guard) = self.scripts_dir.write() {
            *guard = dir;
        }
    }

    /// Return the configured Lua scripts directory, if any.
    #[must_use]
    pub fn scripts_dir(&self) -> Option<PathBuf> {
        self.scripts_dir.read().ok().and_then(|g| g.clone())
    }

    /// Attach a running [`LuaSupervisor`] and its loaded script handler index so deck widget
    /// presses (such as `btn_focus_pomo`) automatically invoke matching `deck:on(widget_id, ...)`
    /// Lua handlers, and any `deck:define_widget(...)` templates are published into the Hub's
    /// meta-widget library (`source: "lua"`).
    pub fn attach_lua_supervisor(&self, supervisor: Arc<LuaSupervisor>, reports: &[LoadReport]) {
        self.attach_lua_supervisor_with_errors(supervisor, reports, BTreeMap::new());
    }

    /// Attach a running [`LuaSupervisor`], its loaded [`LoadReport`]s, and any initial per-file
    /// load error diagnostics.
    pub fn attach_lua_supervisor_with_errors(
        &self,
        supervisor: Arc<LuaSupervisor>,
        reports: &[LoadReport],
        errors: BTreeMap<String, String>,
    ) {
        let mut reports_map: BTreeMap<String, LoadReport> = BTreeMap::new();
        for report in reports {
            reports_map.insert(report.script_id.clone(), report.clone());
        }
        self.publish_lua_dispatch(supervisor, reports_map, errors);
    }

    fn publish_lua_dispatch(
        &self,
        supervisor: Arc<LuaSupervisor>,
        reports: BTreeMap<String, LoadReport>,
        errors: BTreeMap<String, String>,
    ) {
        let BuiltLuaDispatch {
            handlers,
            handler_files,
            lua_templates,
        } = build_lua_dispatch_and_templates(&reports);
        if let Ok(mut guard) = self.lua_meta_widgets.write() {
            *guard = lua_templates;
        }
        if let Ok(mut guard) = self.lua_dispatch.write() {
            let cancel = match guard.take() {
                Some(prev) if Arc::ptr_eq(&prev.supervisor, &supervisor) => prev.cancel.clone(),
                Some(prev) => {
                    prev.cancel.cancel();
                    CancellationToken::new()
                }
                None => CancellationToken::new(),
            };
            *guard = Some(Arc::new(LuaDispatchTable {
                supervisor,
                handlers,
                handler_files,
                reports,
                errors,
                cancel,
            }));
        }
    }

    fn record_lua_script_error(&self, rel_path: &str, message: String) {
        if let Ok(mut guard) = self.lua_dispatch.write()
            && let Some(prev) = guard.as_ref()
        {
            let mut next_errors = prev.errors.clone();
            next_errors.insert(rel_path.to_owned(), message);
            *guard = Some(Arc::new(LuaDispatchTable {
                supervisor: Arc::clone(&prev.supervisor),
                handlers: prev.handlers.clone(),
                handler_files: prev.handler_files.clone(),
                reports: prev.reports.clone(),
                errors: next_errors,
                cancel: prev.cancel.clone(),
            }));
        }
    }

    fn clear_lua_script_error(&self, rel_path: &str) {
        if let Ok(mut guard) = self.lua_dispatch.write()
            && let Some(prev) = guard.as_ref()
            && prev.errors.contains_key(rel_path)
        {
            let mut next_errors = prev.errors.clone();
            next_errors.remove(rel_path);
            *guard = Some(Arc::new(LuaDispatchTable {
                supervisor: Arc::clone(&prev.supervisor),
                handlers: prev.handlers.clone(),
                handler_files: prev.handler_files.clone(),
                reports: prev.reports.clone(),
                errors: next_errors,
                cancel: prev.cancel.clone(),
            }));
        }
    }

    /// Enumerate Lua scripts in `scripts_dir` enriched with live load state, handler attribution,
    /// timer counts, and any recorded diagnostics (`GET /api/v1/scripts`).
    #[allow(clippy::too_many_lines)]
    pub fn list_scripts(&self) -> Result<ScriptsListResponse, ScriptApiError> {
        let Some(dir) = self.scripts_dir() else {
            return Ok(ScriptsListResponse {
                scripts_dir_configured: false,
                has_init_lua: false,
                scripts: Vec::new(),
            });
        };

        let (has_init_lua, discovered) = enumerate_script_files(&dir)
            .map_err(|err| ScriptApiError::Io(format!("failed to scan scripts_dir: {err}")))?;
        let dispatch = self.lua_dispatch_snapshot();
        let scripts = discovered
            .into_iter()
            .map(|file| {
                let (loaded, handlers, timers, error) = if let Some(ref disp) = dispatch {
                    let err = disp.errors.get(&file.rel_path).cloned();
                    match file.kind {
                        ScriptKind::Entry => {
                            let loaded = disp.reports.contains_key("init");
                            let mut h: Vec<String> = disp.reports.get("init").map_or_default(|r| {
                                r.handlers
                                    .iter()
                                    .filter(|name| {
                                        r.handler_sources
                                            .get(*name)
                                            .is_none_or(|src| src == "init.lua")
                                    })
                                    .cloned()
                                    .collect()
                            });
                            h.sort();
                            let t = disp
                                .reports
                                .get("init")
                                .and_then(|r| r.timer_sources.get("init.lua").copied())
                                .unwrap_or(0);
                            (loaded, h, t, err)
                        }
                        ScriptKind::Standalone => {
                            let stem = file.rel_path.strip_suffix(".lua").unwrap_or(&file.rel_path);
                            let loaded = disp.reports.contains_key(stem);
                            let mut h: Vec<String> = disp.reports.get(stem).map_or_default(|r| {
                                r.handlers
                                    .iter()
                                    .filter(|name| {
                                        r.handler_sources
                                            .get(*name)
                                            .is_none_or(|src| src == &file.rel_path)
                                    })
                                    .cloned()
                                    .collect()
                            });
                            h.sort();
                            let t = disp
                                .reports
                                .get(stem)
                                .and_then(|r| r.timer_sources.get(&file.rel_path).copied())
                                .unwrap_or(0);
                            (loaded, h, t, err)
                        }
                        ScriptKind::Component | ScriptKind::Lib => {
                            let mut loaded = false;
                            let mut h_set = BTreeSet::new();
                            let mut timers = 0usize;
                            for r in disp.reports.values() {
                                if r.dependencies.iter().any(|dep| dep == &file.canonical_path) {
                                    loaded = true;
                                }
                                for (handler_name, src) in &r.handler_sources {
                                    if src == &file.rel_path {
                                        h_set.insert(handler_name.clone());
                                    }
                                }
                                timers = timers.saturating_add(
                                    r.timer_sources.get(&file.rel_path).copied().unwrap_or(0),
                                );
                            }
                            (loaded, h_set.into_iter().collect(), timers, err)
                        }
                    }
                } else {
                    (false, Vec::new(), 0, None)
                };

                ScriptEntry {
                    path: file.rel_path,
                    kind: file.kind,
                    size_bytes: file.size_bytes,
                    loaded,
                    handlers,
                    timers,
                    error,
                }
            })
            .collect();

        Ok(ScriptsListResponse {
            scripts_dir_configured: true,
            has_init_lua,
            scripts,
        })
    }

    /// Read a validated `.lua` script file inside `scripts_dir` (`GET /api/v1/scripts/{*path}`).
    pub fn read_script(&self, raw_path: &str) -> Result<(String, String), ScriptApiError> {
        let dir = self
            .scripts_dir()
            .ok_or(ScriptApiError::ScriptsDirNotConfigured)?;
        let validated = validate_script_rel_path(raw_path)?;
        let canon_file = resolve_existing_script_file(&dir, &validated)?;
        let meta = std::fs::metadata(&canon_file)
            .map_err(|e| ScriptApiError::Io(format!("failed to read metadata: {e}")))?;
        if meta.len() > openplaten_lua::DEFAULT_MAX_CHUNK_BYTES as u64 {
            return Err(ScriptApiError::ContentTooLarge(format!(
                "script `{}` exceeds maximum readable size ({} bytes)",
                validated.rel_path,
                openplaten_lua::DEFAULT_MAX_CHUNK_BYTES
            )));
        }
        let content = std::fs::read_to_string(&canon_file)
            .map_err(|e| ScriptApiError::Io(format!("failed to read script: {e}")))?;
        Ok((validated.rel_path, content))
    }

    /// Atomically save a `.lua` script inside `scripts_dir` and transactionally hot-reload all
    /// affected script VMs in [`LuaSupervisor`] (`PUT /api/v1/scripts/{*path}`).
    #[allow(clippy::too_many_lines)]
    pub async fn put_and_reload_script(
        &self,
        raw_path: &str,
        content: String,
    ) -> Result<PutScriptOutcome, ScriptApiError> {
        let dir = self
            .scripts_dir()
            .ok_or(ScriptApiError::ScriptsDirNotConfigured)?;
        let validated = validate_script_rel_path(raw_path)?;

        if content.len() > crate::api::MAX_API_BODY_BYTES {
            return Err(ScriptApiError::ContentTooLarge(format!(
                "script content ({} bytes) exceeds maximum ({} bytes)",
                content.len(),
                crate::api::MAX_API_BODY_BYTES
            )));
        }
        if let Err(msg) = openplaten_lua::reject_binary_chunk(content.as_bytes()) {
            return Err(ScriptApiError::BinaryBytecodeForbidden(msg));
        }
        if content.as_bytes().contains(&0) {
            return Err(ScriptApiError::InvalidContent(
                "script content cannot contain embedded NUL bytes".to_owned(),
            ));
        }

        let _reload_guard = self.lua_reload_lock.lock().await;

        let dest = prepare_script_write_target(&dir, &validated)?;
        atomic_write_bytes(&dest, content.as_bytes())
            .map_err(|e| ScriptApiError::Io(format!("failed to write script: {e}")))?;

        let canon_dest = std::fs::canonicalize(&dest).unwrap_or(dest);
        let Some(dispatch) = self.lua_dispatch_snapshot() else {
            return Ok(PutScriptOutcome {
                path: validated.rel_path,
                saved: true,
                reloaded: false,
                handlers: Vec::new(),
                timers: 0,
            });
        };

        let mut affected: BTreeSet<String> = BTreeSet::new();
        match validated.kind {
            ScriptKind::Entry => {
                affected.insert("init".to_owned());
            }
            ScriptKind::Standalone => {
                affected.insert(validated.stem.clone());
            }
            ScriptKind::Component | ScriptKind::Lib => {
                if let Ok(deps) = dispatch.supervisor.scripts_depending_on(&canon_dest).await {
                    affected.extend(deps);
                }
                for (sid, report) in &dispatch.reports {
                    if report.dependencies.iter().any(|p| p == &canon_dest) {
                        affected.insert(sid.clone());
                    }
                }
                // If `init.lua` exists on disk and previously failed (or is not yet loaded),
                // retry reloading `init` so fixing/adding a required component recovers cleanly.
                if !affected.contains("init")
                    && dir.join("init.lua").is_file()
                    && (!dispatch.reports.contains_key("init")
                        || dispatch.errors.contains_key("init.lua")
                        || dispatch.errors.contains_key(&validated.rel_path))
                {
                    affected.insert("init".to_owned());
                }
            }
        }

        // Unreferenced component/lib file: still validate Lua syntax so broken drafts surface 422!
        if affected.is_empty() {
            if let Err((line, message)) =
                openplaten_lua::check_lua_syntax(&validated.rel_path, &content)
            {
                self.record_lua_script_error(&validated.rel_path, message.clone());
                return Err(ScriptApiError::ReloadFailed {
                    message,
                    line,
                    saved: true,
                    previous_generation_kept: true,
                });
            }
            self.clear_lua_script_error(&validated.rel_path);
            return Ok(PutScriptOutcome {
                path: validated.rel_path,
                saved: true,
                reloaded: false,
                handlers: Vec::new(),
                timers: 0,
            });
        }

        let canon_root = std::fs::canonicalize(&dir)
            .map_err(|e| ScriptApiError::Io(format!("failed to access scripts_dir: {e}")))?;

        let mut next_reports = dispatch.reports.clone();
        let mut next_errors = dispatch.errors.clone();

        for script_id in &affected {
            let script_path = canon_root.join(format!("{script_id}.lua"));
            let script_src = std::fs::read_to_string(&script_path).map_err(|e| {
                ScriptApiError::Io(format!("failed to read `{script_id}.lua` for reload: {e}"))
            })?;
            match dispatch
                .supervisor
                .load_or_reload_script(script_id, script_src)
                .await
            {
                Ok(report) => {
                    next_errors.remove(&format!("{script_id}.lua"));
                    next_reports.insert(script_id.clone(), report);
                }
                Err(err) => {
                    let message = err.to_string();
                    let line = match &err {
                        LuaRuntimeError::CompileError { line, .. }
                        | LuaRuntimeError::InitError { line, .. } => *line,
                        _ => None,
                    }
                    .or_else(|| openplaten_lua::extract_lua_line(&message));
                    self.record_lua_script_error(&validated.rel_path, message.clone());
                    return Err(ScriptApiError::ReloadFailed {
                        message,
                        line,
                        saved: true,
                        previous_generation_kept: true,
                    });
                }
            }
        }

        next_errors.remove(&validated.rel_path);
        self.publish_lua_dispatch(
            Arc::clone(&dispatch.supervisor),
            next_reports.clone(),
            next_errors,
        );

        let (handlers, timers) = match validated.kind {
            ScriptKind::Entry => next_reports
                .get("init")
                .map_or_default(|r| (r.handlers.clone(), r.timer_count)),
            ScriptKind::Standalone => next_reports
                .get(&validated.stem)
                .map_or_default(|r| (r.handlers.clone(), r.timer_count)),
            ScriptKind::Component | ScriptKind::Lib => {
                let mut h_set = BTreeSet::new();
                let mut t_sum = 0usize;
                for r in next_reports.values() {
                    for (h_name, src) in &r.handler_sources {
                        if src == &validated.rel_path {
                            h_set.insert(h_name.clone());
                        }
                    }
                    t_sum = t_sum.saturating_add(
                        r.timer_sources
                            .get(&validated.rel_path)
                            .copied()
                            .unwrap_or(0),
                    );
                }
                (h_set.into_iter().collect(), t_sum)
            }
        };

        Ok(PutScriptOutcome {
            path: validated.rel_path,
            saved: true,
            reloaded: true,
            handlers,
            timers,
        })
    }

    /// Delete a component, lib, or standalone `.lua` script (refusing `init.lua`) and reload/unload
    /// affected scripts (`DELETE /api/v1/scripts/{*path}`).
    pub async fn delete_and_reload_script(
        &self,
        raw_path: &str,
    ) -> Result<DeleteScriptOutcome, ScriptApiError> {
        let dir = self
            .scripts_dir()
            .ok_or(ScriptApiError::ScriptsDirNotConfigured)?;
        let validated = validate_script_rel_path(raw_path)?;
        if validated.kind == ScriptKind::Entry {
            return Err(ScriptApiError::CannotDeleteEntry);
        }

        let _reload_guard = self.lua_reload_lock.lock().await;
        let canon_file = resolve_existing_script_file(&dir, &validated)?;
        let dispatch = self.lua_dispatch_snapshot();

        let mut dependents: BTreeSet<String> = BTreeSet::new();
        if let Some(ref disp) = dispatch
            && matches!(validated.kind, ScriptKind::Component | ScriptKind::Lib)
        {
            if let Ok(deps) = disp.supervisor.scripts_depending_on(&canon_file).await {
                dependents.extend(deps);
            }
            for (sid, report) in &disp.reports {
                if report.dependencies.iter().any(|p| p == &canon_file) {
                    dependents.insert(sid.clone());
                }
            }
        }

        std::fs::remove_file(&canon_file)
            .map_err(|e| ScriptApiError::Io(format!("failed to delete script: {e}")))?;

        let mut reloaded_scripts = Vec::new();
        let mut reload_errors = BTreeMap::new();

        if let Some(disp) = dispatch {
            let mut next_reports = disp.reports.clone();
            let mut next_errors = disp.errors.clone();
            next_errors.remove(&validated.rel_path);

            match validated.kind {
                ScriptKind::Standalone => {
                    let _ = disp.supervisor.unload_script(&validated.stem).await;
                    next_reports.remove(&validated.stem);
                }
                ScriptKind::Component | ScriptKind::Lib => {
                    let canon_root = std::fs::canonicalize(&dir).map_err(|e| {
                        ScriptApiError::Io(format!("failed to access scripts_dir: {e}"))
                    })?;
                    for script_id in dependents {
                        let script_path = canon_root.join(format!("{script_id}.lua"));
                        match std::fs::read_to_string(&script_path) {
                            Ok(src) => {
                                match disp.supervisor.load_or_reload_script(&script_id, src).await {
                                    Ok(report) => {
                                        next_errors.remove(&format!("{script_id}.lua"));
                                        next_reports.insert(script_id.clone(), report);
                                        reloaded_scripts.push(script_id);
                                    }
                                    Err(err) => {
                                        let msg = err.to_string();
                                        next_errors.insert(format!("{script_id}.lua"), msg.clone());
                                        reload_errors.insert(script_id, msg);
                                    }
                                }
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                next_errors.insert(format!("{script_id}.lua"), msg.clone());
                                reload_errors.insert(script_id, msg);
                            }
                        }
                    }
                }
                ScriptKind::Entry => unreachable!(),
            }

            self.publish_lua_dispatch(Arc::clone(&disp.supervisor), next_reports, next_errors);
        }

        Ok(DeleteScriptOutcome {
            path: validated.rel_path,
            deleted: true,
            reloaded_scripts,
            reload_errors,
        })
    }

    /// Reload all top-level scripts from `scripts_dir` into [`LuaSupervisor`] and return the
    /// refreshed scripts list (`POST /api/v1/scripts/reload`).
    pub async fn reload_all_scripts(&self) -> Result<ScriptsListResponse, ScriptApiError> {
        let dir = self
            .scripts_dir()
            .ok_or(ScriptApiError::ScriptsDirNotConfigured)?;
        let dispatch = self
            .lua_dispatch_snapshot()
            .ok_or(ScriptApiError::LuaNotConfigured)?;

        let _reload_guard = self.lua_reload_lock.lock().await;

        let entries = discover_top_level_scripts(&dir)
            .map_err(|e| ScriptApiError::Io(format!("failed to scan scripts_dir: {e}")))?;
        let current_ids: BTreeSet<String> = entries.iter().map(|(s, _)| s.clone()).collect();

        // Unload any previously loaded top-level scripts whose file no longer exists on disk.
        let mut next_reports = BTreeMap::new();
        for (old_id, old_report) in &dispatch.reports {
            if current_ids.contains(old_id) {
                next_reports.insert(old_id.clone(), old_report.clone());
            } else {
                let _ = dispatch.supervisor.unload_script(old_id).await;
            }
        }

        let mut next_errors = BTreeMap::new();
        for (stem, path) in entries {
            let rel_name = format!("{stem}.lua");
            match std::fs::read_to_string(&path) {
                Ok(source) => match dispatch
                    .supervisor
                    .load_or_reload_script(&stem, source)
                    .await
                {
                    Ok(report) => {
                        next_reports.insert(stem, report);
                    }
                    Err(err) => {
                        next_errors.insert(rel_name, err.to_string());
                    }
                },
                Err(err) => {
                    next_errors.insert(rel_name, err.to_string());
                }
            }
        }

        self.publish_lua_dispatch(Arc::clone(&dispatch.supervisor), next_reports, next_errors);
        self.list_scripts()
    }

    /// Cancel any in-flight Lua widget dispatch tasks and detach [`LuaSupervisor`] prior to
    /// clean Hub shutdown.
    pub fn detach_lua_supervisor(&self) {
        if let Ok(mut guard) = self.lua_meta_widgets.write() {
            guard.clear();
        }
        if let Ok(mut guard) = self.lua_dispatch.write()
            && let Some(prev) = guard.take()
        {
            prev.cancel.cancel();
        }
    }

    /// Return all available composable meta-widget templates in deterministic order:
    /// starter templates first (user override when present, else factory default), followed by
    /// remaining custom user templates, followed by Lua-defined templates (skipping any Lua ID
    /// shadowed by a starter or user template).
    #[must_use]
    pub fn list_meta_widgets(&self) -> Vec<MetaWidgetTemplate> {
        let user_snapshot: BTreeMap<String, MetaWidgetTemplate> =
            self.user_meta_widgets.read().map_or_default(|g| g.clone());

        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // 1. Starter templates in canonical order: user override if present, else factory default.
        for mut builtin in builtin_meta_widgets() {
            if let Some(user_override) = user_snapshot.get(&builtin.id) {
                let mut tpl = user_override.clone();
                tpl.source = MetaWidgetSource::User;
                tpl.has_builtin_default = true;
                seen.insert(tpl.id.clone());
                out.push(tpl);
            } else {
                builtin.source = MetaWidgetSource::Builtin;
                builtin.has_builtin_default = true;
                seen.insert(builtin.id.clone());
                out.push(builtin);
            }
        }

        // 2. Remaining custom user templates (non-starter IDs).
        for tpl in user_snapshot.values() {
            if seen.insert(tpl.id.clone()) {
                let mut copy = tpl.clone();
                copy.source = MetaWidgetSource::User;
                copy.has_builtin_default = false;
                out.push(copy);
            }
        }

        // 3. Lua-defined templates (skipping any shadowed by starter or user templates).
        if let Ok(lua_guard) = self.lua_meta_widgets.read() {
            for tpl in lua_guard.values() {
                if seen.insert(tpl.id.clone()) {
                    let mut copy = tpl.clone();
                    copy.has_builtin_default = is_builtin_meta_widget_id(&copy.id);
                    out.push(copy);
                }
            }
        }
        out
    }

    /// Look up a single meta-widget template by ID using the same precedence as
    /// [`Self::list_meta_widgets`]: user override -> factory starter -> Lua.
    #[must_use]
    pub fn find_meta_widget(&self, id: &str) -> Option<MetaWidgetTemplate> {
        if let Ok(user_guard) = self.user_meta_widgets.read()
            && let Some(user_tpl) = user_guard.get(id)
        {
            let mut tpl = user_tpl.clone();
            tpl.source = MetaWidgetSource::User;
            tpl.has_builtin_default = is_builtin_meta_widget_id(id);
            return Some(tpl);
        }
        if let Some(mut builtin) = builtin_meta_widgets().into_iter().find(|t| t.id == id) {
            builtin.source = MetaWidgetSource::Builtin;
            builtin.has_builtin_default = true;
            return Some(builtin);
        }
        if let Ok(lua_guard) = self.lua_meta_widgets.read()
            && let Some(lua_tpl) = lua_guard.get(id)
        {
            let mut tpl = lua_tpl.clone();
            tpl.has_builtin_default = is_builtin_meta_widget_id(id);
            return Some(tpl);
        }
        None
    }

    /// Alias for [`Self::find_meta_widget`]: returns the user override if present before falling
    /// back to factory starter templates and Lua-defined templates.
    #[must_use]
    pub fn get_meta_widget(&self, id: &str) -> Option<MetaWidgetTemplate> {
        self.find_meta_widget(id)
    }

    /// Validate, atomically persist (when [`HubStore`] is configured), and upsert a user
    /// meta-widget template (or editable starter override for `media_player`, `sys_monitor`,
    /// `volume_strip`) under `id` with auto-incrementing `revision`.
    pub async fn upsert_user_meta_widget(
        &self,
        id: &str,
        mut template: MetaWidgetTemplate,
    ) -> Result<MetaWidgetTemplate, MetaWidgetError> {
        let _mutation_guard = self.meta_widgets_mutation_lock.lock().await;

        validate_meta_widget_id(id)?;
        if !template.id.is_empty() && template.id != id {
            return Err(MetaWidgetError::Validation(format!(
                "body template id `{}` does not match path id `{id}`",
                template.id
            )));
        }
        let is_starter = is_builtin_meta_widget_id(id);
        template.id = id.to_owned();
        template.source = MetaWidgetSource::User;
        template.has_builtin_default = is_starter;
        validate_meta_widget_template(&template)?;
        // Always regenerate canonical Lua code from validated nodes; never persist arbitrary caller Lua.
        template.lua_code = Some(generate_lua_code(&template));
        // Re-validate after regeneration so an overly large generated Lua output returns 400 (Validation).
        validate_meta_widget_template(&template)?;

        let next_list: Vec<MetaWidgetTemplate> = {
            let guard = self.user_meta_widgets.read().map_err(|_| {
                MetaWidgetError::Validation("meta-widget store poisoned".to_owned())
            })?;
            let next_rev = match guard.get(id) {
                Some(prev) => prev.revision.saturating_add(1).max(1),
                // Factory starters begin at revision 1; first user override bumps to revision 2
                // so placed instances know a newer template revision is available to sync.
                None if is_starter => 2,
                None => 1,
            };
            template.revision = next_rev;
            if !guard.contains_key(id) && guard.len() >= MAX_USER_META_WIDGETS {
                return Err(MetaWidgetError::TooManyTemplates);
            }
            let mut copy = guard.clone();
            copy.insert(id.to_owned(), template.clone());
            copy.into_values().collect()
        };

        if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let to_save = next_list;
            tokio::task::spawn_blocking(move || store.save_meta_widgets(&to_save))
                .await
                .map_err(|err| {
                    MetaWidgetError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "meta-widget persistence task failed: {err}"
                    ))))
                })??;
        }

        if let Ok(mut guard) = self.user_meta_widgets.write() {
            guard.insert(id.to_owned(), template.clone());
        }
        Ok(template)
    }

    /// Atomically sync placed composite widget instances sharing `template_id == id` to the latest
    /// template definition: preserves grid position (and span when `preserve_span` is `true`),
    /// remaps surviving sub-node IDs via `template_node_ids`, reconciles `scene.actions` without
    /// orphans, updates `template_revision`, resolves icons, persists `scene.json`, and pushes the
    /// updated scene to all connected decks.
    #[allow(clippy::too_many_lines)]
    pub async fn sync_meta_widget_instances(
        &self,
        template_id: &str,
        req: SyncInstancesRequest,
    ) -> Result<SyncInstancesResponse, SyncInstancesError> {
        let _mutation_guard = self.scene_mutation_lock.lock().await;

        let tpl = self
            .find_meta_widget(template_id)
            .ok_or_else(|| SyncInstancesError::TemplateNotFound(template_id.to_owned()))?;

        let current_scene = self.scene_snapshot();
        let mut next_scene = (*current_scene).clone();

        let filter_ids: Option<HashSet<String>> = req
            .widget_ids
            .as_ref()
            .map(|ids| ids.iter().cloned().collect());

        // Identify matching widget indices (tab_idx, widget_idx).
        let mut matching: Vec<(usize, usize)> = Vec::new();
        for (ti, tab) in next_scene.tabs.iter().enumerate() {
            for (wi, widget) in tab.widgets.iter().enumerate() {
                if widget.template_id.as_deref() == Some(template_id)
                    && filter_ids
                        .as_ref()
                        .is_none_or(|allowed| allowed.contains(&widget.id))
                {
                    matching.push((ti, wi));
                }
            }
        }

        if matching.is_empty() {
            return Ok(SyncInstancesResponse {
                template_id: template_id.to_owned(),
                template_revision: tpl.revision,
                updated_widget_ids: Vec::new(),
                scene: next_scene,
            });
        }

        let matching_set: HashSet<(usize, usize)> = matching.iter().copied().collect();

        // Collect all IDs used outside the sub-nodes of widgets being synced.
        let mut global_used_ids: HashSet<String> = HashSet::new();
        for (ti, tab) in next_scene.tabs.iter().enumerate() {
            for (wi, widget) in tab.widgets.iter().enumerate() {
                global_used_ids.insert(widget.id.clone());
                if !matching_set.contains(&(ti, wi)) {
                    for node in &widget.nodes {
                        if let Some(ref nid) = node.id {
                            global_used_ids.insert(nid.clone());
                        }
                    }
                }
            }
        }

        let tpl_node_id_set: HashSet<&str> =
            tpl.nodes.iter().filter_map(|n| n.id.as_deref()).collect();

        // Pass 1: Build strict per-widget `old_map` (restricted to IDs actually present in each
        // widget's own `old_subnode_ids`) and pre-reserve every surviving `old_subnode_id` in
        // `global_used_ids` BEFORE allocating any fresh IDs for newly added template nodes.
        let mut all_old_subnode_ids: HashSet<String> = HashSet::new();
        let mut prepared_maps: Vec<BTreeMap<String, String>> = Vec::with_capacity(matching.len());

        for &(ti, wi) in &matching {
            let widget = &next_scene.tabs[ti].widgets[wi];
            let old_subnode_ids: HashSet<String> =
                widget.nodes.iter().filter_map(|n| n.id.clone()).collect();

            let mut old_map: BTreeMap<String, String> = BTreeMap::new();
            let mut claimed_placed: HashSet<String> = HashSet::new();

            // Retain only explicit `template_node_ids` entries that still exist in both the
            // new template AND this widget's own current sub-nodes.
            for (tpl_k, placed_v) in &widget.template_node_ids {
                if tpl_node_id_set.contains(tpl_k.as_str())
                    && old_subnode_ids.contains(placed_v.as_str())
                    && claimed_placed.insert(placed_v.clone())
                {
                    old_map.insert(tpl_k.clone(), placed_v.clone());
                }
            }

            // Legacy fallback when `template_node_ids` was empty or partial.
            for old_node in &widget.nodes {
                if let Some(ref oid) = old_node.id {
                    if tpl_node_id_set.contains(oid.as_str())
                        && !old_map.contains_key(oid.as_str())
                        && claimed_placed.insert(oid.clone())
                    {
                        old_map.insert(oid.clone(), oid.clone());
                    } else {
                        let base = strip_numeric_suffix(oid);
                        if tpl_node_id_set.contains(base)
                            && !old_map.contains_key(base)
                            && claimed_placed.insert(oid.clone())
                        {
                            old_map.insert(base.to_owned(), oid.clone());
                        }
                    }
                }
            }

            for placed_id in old_map.values() {
                global_used_ids.insert(placed_id.clone());
            }
            all_old_subnode_ids.extend(old_subnode_ids);
            prepared_maps.push(old_map);
        }

        // Pass 2: Remap nodes and collect surviving IDs + action assignments without deleting
        // actions across instances prematurely.
        let mut updated_widget_ids = Vec::with_capacity(matching.len());
        let mut all_surviving_ids: HashSet<String> = HashSet::new();
        let mut claimed_in_pass2: HashSet<String> = HashSet::new();
        let mut synced_node_maps: Vec<BTreeMap<String, String>> =
            Vec::with_capacity(matching.len());
        let mut affected_tabs: HashSet<usize> = HashSet::new();

        for (&(ti, wi), old_map) in matching.iter().zip(prepared_maps.iter()) {
            affected_tabs.insert(ti);
            let widget = &mut next_scene.tabs[ti].widgets[wi];

            // Preserve position; optionally update span and card defaults.
            if !req.preserve_span {
                widget.col_span = tpl.default_col_span;
                widget.row_span = tpl.default_row_span;
            }
            widget.kind = WidgetKind::Composite;
            widget.label.clone_from(&tpl.name);
            widget.bg_rgb = tpl.bg_rgb;
            widget.fg_rgb = tpl.fg_rgb;

            let mut new_nodes = Vec::with_capacity(tpl.nodes.len());
            let mut new_template_node_ids = BTreeMap::new();

            for tpl_node in &tpl.nodes {
                let mut cloned = tpl_node.clone();
                if let Some(ref tpl_nid) = tpl_node.id {
                    let chosen = if let Some(prev_placed) = old_map.get(tpl_nid)
                        && !claimed_in_pass2.contains(prev_placed)
                    {
                        prev_placed.clone()
                    } else if !global_used_ids.contains(tpl_nid) {
                        tpl_nid.clone()
                    } else {
                        allocate_unique_subnode_id(tpl_nid, &global_used_ids)
                    };
                    global_used_ids.insert(chosen.clone());
                    claimed_in_pass2.insert(chosen.clone());
                    all_surviving_ids.insert(chosen.clone());
                    cloned.id = Some(chosen.clone());
                    new_template_node_ids.insert(tpl_nid.clone(), chosen);
                }
                new_nodes.push(cloned);
            }

            widget.nodes = new_nodes;
            widget.template_revision = Some(tpl.revision);
            widget.template_node_ids = new_template_node_ids.clone();
            synced_node_maps.push(new_template_node_ids);
            updated_widget_ids.push(widget.id.clone());
        }

        // Pass 3: Reconcile `scene.actions` in a single pass after all widgets are updated so
        // no instance can ever delete another instance's surviving action.
        for old_id in &all_old_subnode_ids {
            if !all_surviving_ids.contains(old_id) {
                next_scene.actions.remove(old_id);
            }
        }
        for node_map in &synced_node_maps {
            if !req.preserve_custom_actions {
                for (tpl_nid, placed_id) in node_map {
                    if !tpl.default_actions.contains_key(tpl_nid) {
                        next_scene.actions.remove(placed_id);
                    }
                }
            }
            for (tpl_nid, default_action) in &tpl.default_actions {
                if let Some(placed_id) = node_map.get(tpl_nid)
                    && (!req.preserve_custom_actions || !next_scene.actions.contains_key(placed_id))
                {
                    next_scene
                        .actions
                        .insert(placed_id.clone(), default_action.clone());
                }
            }
        }

        // When `preserve_span == false`, verify expanding template spans never overlaps a neighbor.
        if !req.preserve_span {
            for &ti in &affected_tabs {
                let widgets = &next_scene.tabs[ti].widgets;
                for i in 0..widgets.len() {
                    let a = &widgets[i];
                    let ax0 = u16::from(a.col);
                    let ay0 = u16::from(a.row);
                    let ax1 = ax0 + u16::from(a.col_span);
                    let ay1 = ay0 + u16::from(a.row_span);
                    for b in widgets.iter().skip(i + 1) {
                        let bx0 = u16::from(b.col);
                        let by0 = u16::from(b.row);
                        let bx1 = bx0 + u16::from(b.col_span);
                        let by1 = by0 + u16::from(b.row_span);
                        if ax0 < bx1 && bx0 < ax1 && ay0 < by1 && by0 < ay1 {
                            return Err(SyncInstancesError::Invalid(SceneError::Validation(
                                "synced widget span overlaps another widget on tab",
                            )));
                        }
                    }
                }
            }
        }

        next_scene.revision = current_scene.revision.saturating_add(1).max(1);
        next_scene.validate()?;

        if scene_has_any_icons(&next_scene) {
            let permit = self.acquire_transcode_permit().await.map_err(|err| {
                SyncInstancesError::Invalid(SceneError::IconRender(format!(
                    "icon transcoder unavailable: {err}"
                )))
            })?;
            let assets = Arc::clone(&self.assets);
            let icon_cache = Arc::clone(&self.icon_cache);
            next_scene = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                resolve_scene_icons_into(&assets, &icon_cache, &mut next_scene)?;
                Ok::<SceneDocument, SceneError>(next_scene)
            })
            .await
            .map_err(|err| {
                SyncInstancesError::Invalid(SceneError::IconRender(format!(
                    "icon resolution task failed: {err}"
                )))
            })??;
        }

        let _ = encode_scene_cbor(&next_scene)?;
        let updated = Arc::new(next_scene);

        if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let scene_to_save = Arc::clone(&updated);
            tokio::task::spawn_blocking(move || store.save_scene(&scene_to_save))
                .await
                .map_err(|err| {
                    SyncInstancesError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "scene persistence task failed: {err}"
                    ))))
                })??;
        }

        if let Ok(mut guard) = self.profiles.write() {
            guard.insert(DEFAULT_PROFILE_ID.to_owned(), Arc::clone(&updated));
        }

        let _ = self.broadcast_scene_push_for_profile(DEFAULT_PROFILE_ID);

        Ok(SyncInstancesResponse {
            template_id: template_id.to_owned(),
            template_revision: tpl.revision,
            updated_widget_ids,
            scene: (*updated).clone(),
        })
    }

    /// Delete a custom user meta-widget template, or reset a starter template (`media_player`,
    /// `sys_monitor`, `volume_strip`) back to its factory default by removing any persisted user
    /// override.
    pub async fn delete_user_meta_widget(
        &self,
        id: &str,
    ) -> Result<DeleteMetaWidgetOutcome, MetaWidgetError> {
        let _mutation_guard = self.meta_widgets_mutation_lock.lock().await;

        validate_meta_widget_id(id)?;

        if is_builtin_meta_widget_id(id) {
            let next_list_opt: Option<Vec<MetaWidgetTemplate>> = {
                let guard = self.user_meta_widgets.read().map_err(|_| {
                    MetaWidgetError::Validation("meta-widget store poisoned".to_owned())
                })?;
                if guard.contains_key(id) {
                    let mut copy = guard.clone();
                    copy.remove(id);
                    Some(copy.into_values().collect())
                } else {
                    None
                }
            };

            if let Some(to_save) = next_list_opt {
                if let Some(store) = self.store.as_ref().map(Arc::clone) {
                    tokio::task::spawn_blocking(move || store.save_meta_widgets(&to_save))
                        .await
                        .map_err(|err| {
                            MetaWidgetError::Persist(StoreError::Io(std::io::Error::other(
                                format!("meta-widget persistence task failed: {err}"),
                            )))
                        })??;
                }
                if let Ok(mut guard) = self.user_meta_widgets.write() {
                    guard.remove(id);
                }
            }

            let factory_default = builtin_meta_widgets()
                .into_iter()
                .find(|t| t.id == id)
                .ok_or_else(|| {
                    MetaWidgetError::Validation(format!(
                        "missing factory starter default for `{id}`"
                    ))
                })?;
            return Ok(DeleteMetaWidgetOutcome::ResetToDefault(factory_default));
        }

        let next_list: Vec<MetaWidgetTemplate> = {
            let guard = self.user_meta_widgets.read().map_err(|_| {
                MetaWidgetError::Validation("meta-widget store poisoned".to_owned())
            })?;
            if !guard.contains_key(id) {
                return Ok(DeleteMetaWidgetOutcome::NotFound);
            }
            let mut copy = guard.clone();
            copy.remove(id);
            copy.into_values().collect()
        };

        if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let to_save = next_list;
            tokio::task::spawn_blocking(move || store.save_meta_widgets(&to_save))
                .await
                .map_err(|err| {
                    MetaWidgetError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "meta-widget persistence task failed: {err}"
                    ))))
                })??;
        }

        if let Ok(mut guard) = self.user_meta_widgets.write() {
            guard.remove(id);
        }
        Ok(DeleteMetaWidgetOutcome::Deleted)
    }

    fn lua_dispatch_snapshot(&self) -> Option<Arc<LuaDispatchTable>> {
        self.lua_dispatch.read().ok().and_then(|g| g.clone())
    }

    /// Acquire one bounded transcode concurrency permit to cap peak image/SVG decode RAM.
    pub async fn acquire_transcode_permit(
        &self,
    ) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
        Arc::clone(&self.transcode_permits).acquire_owned().await
    }

    /// Return the sorted list of currently active authenticated deck `session_id`s.
    #[must_use]
    pub fn active_session_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .sessions
            .lock()
            .map_or_default(|g| g.active.values().map(|h| h.session_id).collect());
        ids.sort_unstable();
        ids
    }

    /// Return the sorted list of `(session_id, applied_scene_rev)` for all connected decks
    /// so telemetry loops can resync volume/mute immediately when `SceneApplied` arrives.
    #[must_use]
    pub fn active_applied_sessions(&self) -> Vec<(u64, Option<u64>)> {
        let mut list: Vec<(u64, Option<u64>)> = self.sessions.lock().map_or_default(|g| {
            g.active
                .values()
                .map(|h| (h.session_id, h.applied_scene_rev))
                .collect()
        });
        list.sort_unstable_by_key(|(sid, _)| *sid);
        list
    }

    /// Return connected deck sessions grouped by their assigned `scene_profile` ID.
    #[must_use]
    pub fn active_applied_sessions_by_profile(&self) -> BTreeMap<String, Vec<(u64, Option<u64>)>> {
        let mut map: BTreeMap<String, Vec<(u64, Option<u64>)>> = BTreeMap::new();
        if let Ok(guard) = self.sessions.lock() {
            for h in guard.active.values() {
                map.entry(h.scene_profile.clone())
                    .or_default()
                    .push((h.session_id, h.applied_scene_rev));
            }
        }
        for sessions in map.values_mut() {
            sessions.sort_unstable_by_key(|(sid, _)| *sid);
        }
        map
    }

    /// Return sorted unique profile IDs that currently have at least one connected deck session.
    #[must_use]
    pub fn active_profile_ids(&self) -> Vec<String> {
        let mut ids: BTreeSet<String> = BTreeSet::new();
        if let Ok(guard) = self.sessions.lock() {
            for h in guard.active.values() {
                ids.insert(h.scene_profile.clone());
            }
        }
        ids.into_iter().collect()
    }

    fn set_session_applied_scene_rev(&self, device_id: &str, session_id: u64, rev: Option<u64>) {
        if let Ok(mut guard) = self.sessions.lock()
            && let Some(handle) = guard.active.get_mut(device_id)
            && handle.session_id == session_id
        {
            handle.applied_scene_rev = rev;
        }
    }

    /// Borrow the configured atomic disk store, if any.
    #[must_use]
    pub fn store(&self) -> Option<&Arc<HubStore>> {
        self.store.as_ref()
    }

    /// Publish public `wss://` TLS pinning metadata for `GET /api/v1/hub/pairing`.
    pub fn set_pairing_info(&self, info: HubPairingInfo) {
        if let Ok(mut guard) = self.pairing_info.write() {
            *guard = info;
        }
    }

    /// Read current public `wss://` TLS pinning metadata.
    #[must_use]
    pub fn pairing_info(&self) -> HubPairingInfo {
        self.pairing_info
            .read()
            .map_or_else(|_| HubPairingInfo::default(), |g| g.clone())
    }

    /// Snapshot the latest live host/media/clock state for `GET /api/v1/live-state`.
    #[must_use]
    pub fn live_state_snapshot(&self) -> LiveStateSnapshot {
        let mut snap = self
            .live_state
            .read()
            .map_or_else(|_| LiveStateSnapshot::default(), |g| g.clone());
        if snap.clock_time.is_empty() || snap.clock_date.is_empty() {
            let (t, d) = crate::local_wall_clock_strings();
            snap.clock_time = t;
            snap.clock_date = d;
        }
        snap.active_target = self.targets.active_target_id();
        if let Some(dispatch) = self.lua_dispatch_snapshot() {
            snap.lua_handlers = dispatch.handler_files.clone();
        }
        snap
    }

    /// Evaluates a single declarative binding string against the current live state snapshot.
    #[must_use]
    pub fn eval_binding(&self, binding: &str) -> Option<LiveLuaBindingValue> {
        let snap = self.live_state_snapshot();
        eval_binding(&snap, binding)
    }

    /// Returns all currently populated live bindings (including `audio.mic_muted`, `window.app`,
    /// `window.title`, and `lua:*` entries).
    #[must_use]
    pub fn live_bindings(&self) -> BTreeMap<String, LiveLuaBindingValue> {
        let snap = self.live_state_snapshot();
        live_bindings(&snap)
    }

    /// Update the live state snapshot under the short synchronous `RwLock` (never held across `.await`).
    pub fn update_live_state<F>(&self, f: F)
    where
        F: FnOnce(&mut LiveStateSnapshot),
    {
        if let Ok(mut guard) = self.live_state.write() {
            f(&mut guard);
        }
    }

    /// Replace the cached `(selected_source_id, sessions)` list from the latest `GetNowPlaying`.
    pub fn set_media_sessions(
        &self,
        selected_source_id: Option<String>,
        sessions: Vec<MediaSessionInfo>,
    ) {
        if let Ok(mut guard) = self.media_sessions.write() {
            *guard = (selected_source_id, sessions);
        }
    }

    /// Snapshot the cached `(selected_source_id, sessions)` list.
    #[must_use]
    pub fn media_sessions_snapshot(&self) -> (Option<String>, Vec<MediaSessionInfo>) {
        self.media_sessions
            .read()
            .map_or_else(|_| (None, Vec::new()), |g| g.clone())
    }

    /// Immediately update the cached selected media source ID and matching live state metadata.
    pub fn set_selected_media_source(&self, selected_source_id: Option<&str>) {
        let mut active_app_and_count: Option<(Option<String>, usize, Vec<MediaSessionInfo>)> = None;
        if let Ok(mut guard) = self.media_sessions.write() {
            guard.0 = selected_source_id.map(str::to_owned);
            if let Some(sel) = selected_source_id
                && let Some(matched_idx) = guard.1.iter().position(|s| s.source_id == sel)
            {
                for (idx, sess) in guard.1.iter_mut().enumerate() {
                    sess.is_selected = idx == matched_idx;
                }
                active_app_and_count = Some((
                    Some(guard.1[matched_idx].app_name.clone()),
                    guard.1.len(),
                    guard.1.clone(),
                ));
            } else {
                let current_app = guard
                    .1
                    .iter()
                    .find(|s| s.is_selected)
                    .map(|s| s.app_name.clone());
                active_app_and_count = Some((current_app, guard.1.len(), guard.1.clone()));
            }
        }
        self.update_live_state(|st| {
            st.media.selected_source_id = selected_source_id.map(str::to_owned);
            if let Some((app, count, sessions)) = active_app_and_count {
                if count > 0 {
                    st.media.source_label = Some(format_media_source_label(app.as_deref(), count));
                    st.media.source_app = app;
                }
                st.media.sessions = sessions;
            }
        });
    }

    /// Returns the shared [`Notify`] woken whenever a media source change demands an immediate poll.
    #[must_use]
    pub fn media_refresh_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.media_refresh_notify)
    }

    /// Trigger an immediate out-of-band `GetNowPlaying` poll in the telemetry loop.
    pub fn notify_media_refresh(&self) {
        self.media_refresh_notify.notify_one();
    }

    /// Record the latest UI patch values published for a userspace `lua:<key>` binding so
    /// desktop/web live preview canvases render custom Lua scripts in real time.
    pub fn update_lua_binding(
        &self,
        binding_key: &str,
        label: Option<&str>,
        sublabel: Option<&str>,
        active: Option<bool>,
        value: Option<i32>,
    ) {
        const MAX_CACHED_LUA_BINDINGS: usize = 256;
        if !binding_key.starts_with("lua:") {
            return;
        }
        self.update_live_state(|st| {
            if !st.lua_bindings.contains_key(binding_key)
                && st.lua_bindings.len() >= MAX_CACHED_LUA_BINDINGS
            {
                return;
            }
            let entry = st.lua_bindings.entry(binding_key.to_owned()).or_default();
            if let Some(lbl) = label {
                entry.label = Some(lbl.to_owned());
            }
            if let Some(sub) = sublabel {
                entry.sublabel = Some(sub.to_owned());
            }
            if let Some(act) = active {
                entry.active = Some(act);
            }
            if let Some(val) = value {
                entry.value = Some(val);
            }
        });
    }

    /// Update `live_state.active_target` and broadcast `host.active_target` patches to all
    /// connected decks grouped by their assigned scene profile.
    pub fn notify_active_target_changed(&self) {
        let active = self.targets.active_target_id();
        self.update_live_state(|st| {
            st.active_target.clone_from(&active);
        });
        let label = active.unwrap_or_else(|| "None".to_owned());
        for profile_id in self.active_profile_ids() {
            let Some(scene) = self.profile_scene_snapshot(&profile_id) else {
                continue;
            };
            let deltas: Vec<WidgetDelta> = scene
                .targets_for_binding(&DataBinding::HostActiveTarget)
                .into_iter()
                .map(|t| WidgetDelta {
                    widget_id: t.id.to_owned(),
                    label: Some(label.clone()),
                    sublabel: None,
                    bg_rgb: None,
                    fg_rgb: None,
                    value: None,
                    sparkline_push: None,
                    img_hash16: None,
                    active: None,
                    visible: None,
                    enabled: None,
                })
                .collect();
            if !deltas.is_empty() {
                let _ = self.broadcast_widget_patch_for_profile(&profile_id, &deltas);
            }
        }
    }

    /// Automatically switch connected decks (per assigned scene profile) to the
    /// `TabScope::TargetBound` tab matching `new_target_id` (or fall back to the first
    /// `TabScope::Global` tab when switching back to `"local"` in a scene containing at least
    /// one `TargetBound` tab).
    ///
    /// Returns the first switched tab ID if a tab switch was broadcast.
    pub fn sync_target_bound_tab(&self, new_target_id: &str) -> Option<String> {
        let active_profiles = self.active_profile_ids();
        let mut first_switched: Option<String> = None;

        for profile_id in active_profiles {
            let Some(scene) = self.profile_scene_snapshot(&profile_id) else {
                continue;
            };
            let matched = scene
                .tabs
                .iter()
                .find(|t| {
                    t.scope == TabScope::TargetBound
                        && t.target_id.as_deref() == Some(new_target_id)
                })
                .or_else(|| {
                    let has_target_bound =
                        scene.tabs.iter().any(|t| t.scope == TabScope::TargetBound);
                    if new_target_id == "local" && has_target_bound {
                        scene.tabs.iter().find(|t| t.scope == TabScope::Global)
                    } else {
                        None
                    }
                });

            if let Some(tab) = matched {
                let _ = self.broadcast_switch_tab_for_profile(&profile_id, &tab.id);
                if first_switched.is_none() {
                    first_switched = Some(tab.id.clone());
                }
            }
        }
        first_switched
    }

    /// Record that a user actively dragged a master volume slider on a connected deck.
    pub fn record_master_volume_drag(&self) {
        if let Ok(mut guard) = self.last_master_volume_drag.lock() {
            *guard = Some(Instant::now());
        }
    }

    /// Returns `true` if a user dragged a master volume slider within `within`.
    #[must_use]
    pub fn master_volume_recently_dragged(&self, within: Duration) -> bool {
        self.last_master_volume_drag
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|ts| ts.elapsed() < within)
    }

    fn build_paired_device_metas(&self, paired_devices: &[PairedDevice]) -> Vec<PairedDeviceMeta> {
        let prefs = self.device_prefs.read().ok();
        paired_devices
            .iter()
            .map(|dev| {
                let p = prefs
                    .as_ref()
                    .and_then(|g| g.get(&dev.device_id))
                    .cloned()
                    .unwrap_or_default();
                PairedDeviceMeta {
                    device_id: dev.device_id.clone(),
                    name: dev.name.clone(),
                    scene_profile: p.scene_profile,
                    display_power: p.display_power,
                }
            })
            .collect()
    }

    /// Build a snapshot of persisted non-secret paired device metadata including profile
    /// assignments and display power policies.
    #[must_use]
    pub fn paired_device_metas_snapshot(&self) -> Vec<PairedDeviceMeta> {
        let paired = self.paired_devices_snapshot();
        self.build_paired_device_metas(&paired)
    }

    /// Return a cheap `Arc` reference to the default (`"default"`) authoritative [`SceneDocument`].
    #[must_use]
    pub fn scene_snapshot(&self) -> Arc<SceneDocument> {
        self.profile_scene_snapshot(DEFAULT_PROFILE_ID)
            .unwrap_or_else(|| Arc::new(crate::scene::default_phase1b_scene()))
    }

    /// Return a cheap `Arc` reference to the named profile's [`SceneDocument`], if it exists.
    #[must_use]
    pub fn profile_scene_snapshot(&self, profile_id: &str) -> Option<Arc<SceneDocument>> {
        self.profiles
            .read()
            .ok()
            .and_then(|g| g.get(profile_id).cloned())
    }

    /// Return `true` if `profile_id` exists in the Hub's profile registry.
    #[must_use]
    pub fn has_profile(&self, profile_id: &str) -> bool {
        self.profiles
            .read()
            .is_ok_and(|g| g.contains_key(profile_id))
    }

    /// Return `true` if any active profile (or any profile if no devices are connected) contains `tab_id`.
    #[must_use]
    pub fn any_profile_has_tab(&self, tab_id: &str) -> bool {
        let active = self.active_profile_ids();
        let Ok(guard) = self.profiles.read() else {
            return false;
        };
        if active.is_empty() {
            guard.values().any(|scene| scene.has_tab(tab_id))
        } else {
            active
                .iter()
                .any(|pid| guard.get(pid).is_some_and(|scene| scene.has_tab(tab_id)))
        }
    }

    /// Return the resolved profile ID assigned to `device_id` (`"default"` when unassigned or
    /// referencing a missing profile).
    #[must_use]
    pub fn device_profile_id(&self, device_id: &str) -> String {
        let candidate = self
            .device_prefs
            .read()
            .ok()
            .and_then(|g| g.get(device_id).and_then(|p| p.scene_profile.clone()));
        match candidate {
            Some(pid) if self.has_profile(&pid) => pid,
            _ => DEFAULT_PROFILE_ID.to_owned(),
        }
    }

    /// Return the authoritative [`SceneDocument`] for `device_id`'s assigned profile (falling back
    /// to `"default"`).
    #[must_use]
    pub fn device_scene_snapshot(&self, device_id: &str) -> Arc<SceneDocument> {
        let pid = self.device_profile_id(device_id);
        self.profile_scene_snapshot(&pid)
            .unwrap_or_else(|| self.scene_snapshot())
    }

    /// Return the persisted display power policy for `device_id` (or defaults if unset).
    #[must_use]
    pub fn device_display_power(&self, device_id: &str) -> DeviceDisplayPowerConfig {
        self.device_prefs
            .read()
            .ok()
            .and_then(|g| g.get(device_id).map(|p| p.display_power))
            .unwrap_or_default()
    }

    /// List all scene profiles (`"default"` first, then sorted alphabetically) with their assigned
    /// device IDs.
    #[must_use]
    pub fn list_profiles(&self) -> Vec<ProfileSummary> {
        let profiles_snap: BTreeMap<String, Arc<SceneDocument>> =
            self.profiles.read().map_or_default(|g| g.clone());
        let paired_devices = self.paired_devices_snapshot();
        let prefs_snap = self.device_prefs.read().map_or_default(|g| g.clone());

        let mut assigned_map: HashMap<String, Vec<String>> = HashMap::new();
        for dev in &paired_devices {
            let pid = prefs_snap
                .get(&dev.device_id)
                .and_then(|p| p.scene_profile.as_deref())
                .filter(|p| profiles_snap.contains_key(*p))
                .unwrap_or(DEFAULT_PROFILE_ID);
            assigned_map
                .entry(pid.to_owned())
                .or_default()
                .push(dev.device_id.clone());
        }
        for list in assigned_map.values_mut() {
            list.sort();
        }

        let mut make_summary = |id: &str, scene: &SceneDocument| ProfileSummary {
            id: id.to_owned(),
            name: scene.name.clone(),
            revision: scene.revision,
            screen_w: scene.screen_w,
            screen_h: scene.screen_h,
            is_default: id == DEFAULT_PROFILE_ID,
            assigned_devices: assigned_map.remove(id).unwrap_or_default(),
        };

        let mut out = Vec::with_capacity(profiles_snap.len());
        if let Some(def) = profiles_snap.get(DEFAULT_PROFILE_ID) {
            out.push(make_summary(DEFAULT_PROFILE_ID, def));
        }
        for (id, scene) in &profiles_snap {
            if id != DEFAULT_PROFILE_ID {
                out.push(make_summary(id, scene));
            }
        }
        out
    }

    /// Create a new named scene profile cloned from `clone_from` (defaults to `"default"`),
    /// persist it atomically to `<data_dir>/scenes/<id>.json`, and return its summary.
    pub async fn create_profile(
        &self,
        id: &str,
        name: Option<&str>,
        clone_from: Option<&str>,
    ) -> Result<ProfileSummary, ProfileError> {
        let _mutation_guard = self.scene_mutation_lock.lock().await;

        validate_profile_id(id).map_err(|err| ProfileError::InvalidId(err.to_string()))?;
        if id == DEFAULT_PROFILE_ID {
            return Err(ProfileError::CannotModifyDefault(
                "cannot create or overwrite the built-in `default` profile",
            ));
        }

        let source_id = clone_from.unwrap_or(DEFAULT_PROFILE_ID);
        validate_profile_id(source_id).map_err(|err| ProfileError::InvalidId(err.to_string()))?;

        let mut cloned_scene = {
            let guard = self.profiles.read().map_err(|_| {
                ProfileError::Persist(StoreError::InvalidProfile(
                    "profile registry poisoned".to_owned(),
                ))
            })?;
            if guard.contains_key(id) {
                return Err(ProfileError::AlreadyExists(id.to_owned()));
            }
            if guard.len() >= MAX_PROFILES {
                return Err(ProfileError::TooManyProfiles);
            }
            let src = guard
                .get(source_id)
                .ok_or_else(|| ProfileError::NotFound(source_id.to_owned()))?;
            (**src).clone()
        };

        cloned_scene.revision = 1;
        if let Some(raw_name) = name.map(str::trim).filter(|s| !s.is_empty()) {
            if raw_name.len() > openplaten_protocol::MAX_LABEL_LEN {
                return Err(ProfileError::InvalidName(format!(
                    "profile name exceeds {} bytes",
                    openplaten_protocol::MAX_LABEL_LEN
                )));
            }
            if raw_name.chars().any(char::is_control) {
                return Err(ProfileError::InvalidName(
                    "profile name cannot contain control characters".to_owned(),
                ));
            }
            cloned_scene.name = raw_name.to_owned();
        }
        cloned_scene.validate()?;

        if scene_has_any_icons(&cloned_scene) {
            let permit = self.acquire_transcode_permit().await.map_err(|err| {
                ProfileError::InvalidScene(SceneError::IconRender(format!(
                    "icon transcoder unavailable: {err}"
                )))
            })?;
            let assets = Arc::clone(&self.assets);
            let icon_cache = Arc::clone(&self.icon_cache);
            cloned_scene = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                resolve_scene_icons_into(&assets, &icon_cache, &mut cloned_scene)?;
                Ok::<SceneDocument, SceneError>(cloned_scene)
            })
            .await
            .map_err(|err| {
                ProfileError::InvalidScene(SceneError::IconRender(format!(
                    "icon resolution task failed: {err}"
                )))
            })??;
        }

        let _ = encode_scene_cbor(&cloned_scene)?;
        let saved_arc = Arc::new(cloned_scene);

        if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let pid = id.to_owned();
            let to_save = Arc::clone(&saved_arc);
            tokio::task::spawn_blocking(move || store.save_profile_scene(&pid, &to_save))
                .await
                .map_err(|err| {
                    ProfileError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "profile persistence task failed: {err}"
                    ))))
                })??;
        }

        if let Ok(mut guard) = self.profiles.write() {
            guard.insert(id.to_owned(), Arc::clone(&saved_arc));
        }

        Ok(ProfileSummary {
            id: id.to_owned(),
            name: saved_arc.name.clone(),
            revision: saved_arc.revision,
            screen_w: saved_arc.screen_w,
            screen_h: saved_arc.screen_h,
            is_default: false,
            assigned_devices: Vec::new(),
        })
    }

    /// Delete a named scene profile, remove `<data_dir>/scenes/<id>.json`, reassign any devices
    /// using it back to `"default"`, persist `devices.json`, and push `"default"` scene to those
    /// connected devices. Returns the sorted list of reassigned `device_id`s.
    pub async fn delete_profile(&self, id: &str) -> Result<Vec<String>, ProfileError> {
        let _mutation_guard = self.scene_mutation_lock.lock().await;

        validate_profile_id(id).map_err(|err| ProfileError::InvalidId(err.to_string()))?;
        if id == DEFAULT_PROFILE_ID {
            return Err(ProfileError::CannotModifyDefault(
                "cannot delete the built-in `default` profile",
            ));
        }
        if !self.has_profile(id) {
            return Err(ProfileError::NotFound(id.to_owned()));
        }

        if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let pid = id.to_owned();
            tokio::task::spawn_blocking(move || store.delete_profile_scene(&pid))
                .await
                .map_err(|err| {
                    ProfileError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "profile delete task failed: {err}"
                    ))))
                })??;
        }

        if let Ok(mut guard) = self.profiles.write() {
            guard.remove(id);
        }

        let mut reassigned = Vec::new();
        if let Ok(mut prefs) = self.device_prefs.write() {
            for (dev_id, pref) in prefs.iter_mut() {
                if pref.scene_profile.as_deref() == Some(id) {
                    pref.scene_profile = None;
                    reassigned.push(dev_id.clone());
                }
            }
        }
        reassigned.sort();

        if !reassigned.is_empty()
            && let Some(store) = self.store.as_ref().map(Arc::clone)
        {
            let metas = self.paired_device_metas_snapshot();
            tokio::task::spawn_blocking(move || store.save_paired_devices(&metas))
                .await
                .map_err(|err| {
                    ProfileError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "device metadata persist task failed: {err}"
                    ))))
                })??;
        }

        // Update any connected sessions previously assigned to the deleted profile.
        let switch_senders: Vec<mpsc::Sender<SessionControl>> =
            self.sessions.lock().map_or_default(|mut g| {
                let mut txs = Vec::new();
                for handle in g.active.values_mut() {
                    if handle.scene_profile == id {
                        DEFAULT_PROFILE_ID.clone_into(&mut handle.scene_profile);
                        handle.applied_scene_rev = None;
                        txs.push(handle.ctrl_tx.clone());
                    }
                }
                txs
            });
        for tx in &switch_senders {
            let _ = tx.try_send(SessionControl::SetProfile {
                profile_id: DEFAULT_PROFILE_ID.to_owned(),
            });
        }

        Ok(reassigned)
    }

    /// Assign a paired device to `profile` (`None` or `Some("default")` resets to shared
    /// `"default"`), persist `devices.json`, and immediately trigger a scene sync + live state
    /// refresh if that device is connected. Returns the resolved profile ID.
    pub fn set_device_profile(
        &self,
        device_id: &str,
        profile: Option<&str>,
    ) -> Result<String, DeviceConfigError> {
        let paired_devices = self.paired_devices_snapshot();
        if !paired_devices.iter().any(|d| d.device_id == device_id) {
            return Err(DeviceConfigError::DeviceNotFound(device_id.to_owned()));
        }

        let stored_opt = normalize_opt_profile_id(profile)
            .map_err(|err| DeviceConfigError::InvalidProfileId(err.to_string()))?;
        let resolved = stored_opt
            .clone()
            .unwrap_or_else(|| DEFAULT_PROFILE_ID.to_owned());
        if !self.has_profile(&resolved) {
            return Err(DeviceConfigError::ProfileNotFound(resolved));
        }

        let prev_opt = self
            .device_prefs
            .read()
            .ok()
            .and_then(|g| g.get(device_id).and_then(|p| p.scene_profile.clone()));
        if let Ok(mut prefs) = self.device_prefs.write() {
            prefs.entry(device_id.to_owned()).or_default().scene_profile = stored_opt;
        }

        if let Some(ref store) = self.store {
            let metas = self.build_paired_device_metas(&paired_devices);
            if let Err(err) = store.save_paired_devices(&metas) {
                if let Ok(mut prefs) = self.device_prefs.write() {
                    prefs.entry(device_id.to_owned()).or_default().scene_profile = prev_opt;
                }
                return Err(DeviceConfigError::Persist(err));
            }
        }

        if let Some(ctrl_tx) = self.sessions.lock().ok().and_then(|mut g| {
            g.active.get_mut(device_id).map(|h| {
                h.scene_profile.clone_from(&resolved);
                h.applied_scene_rev = None;
                h.ctrl_tx.clone()
            })
        }) {
            let _ = ctrl_tx.try_send(SessionControl::SetProfile {
                profile_id: resolved.clone(),
            });
        }

        Ok(resolved)
    }

    /// Validate, persist, and immediately push per-device display power settings to `device_id`.
    /// Returns `true` if a targeted `WidgetPatch` was queued on an active applied session.
    pub fn set_device_display_power(
        &self,
        device_id: &str,
        power: DeviceDisplayPowerConfig,
    ) -> Result<bool, DeviceConfigError> {
        power
            .validate()
            .map_err(DeviceConfigError::InvalidDisplayPower)?;

        let paired_devices = self.paired_devices_snapshot();
        if !paired_devices.iter().any(|d| d.device_id == device_id) {
            return Err(DeviceConfigError::DeviceNotFound(device_id.to_owned()));
        }

        let prev_power = self.device_display_power(device_id);
        if let Ok(mut prefs) = self.device_prefs.write() {
            prefs.entry(device_id.to_owned()).or_default().display_power = power;
        }

        if let Some(ref store) = self.store {
            let metas = self.build_paired_device_metas(&paired_devices);
            if let Err(err) = store.save_paired_devices(&metas) {
                if let Ok(mut prefs) = self.device_prefs.write() {
                    prefs.entry(device_id.to_owned()).or_default().display_power = prev_power;
                }
                return Err(DeviceConfigError::Persist(err));
            }
        }

        let pushed = if let Some((ctrl_tx, base_rev)) = self.sessions.lock().ok().and_then(|g| {
            g.active
                .get(device_id)
                .and_then(|h| h.applied_scene_rev.map(|rev| (h.ctrl_tx.clone(), rev)))
        }) {
            let patch = WidgetPatch {
                base_rev,
                patch_seq: self.next_patch_seq.fetch_add(1, Ordering::AcqRel),
                deltas: power.to_widget_deltas(),
                active_tab_id: None,
            };
            ctrl_tx
                .try_send(SessionControl::SendWidgetPatch(patch))
                .is_ok()
        } else {
            false
        };

        Ok(pushed)
    }

    /// Replace the default (`"default"`) authoritative [`SceneDocument`] after validating it.
    pub fn set_scene(&self, scene: SceneDocument) -> Result<(), SceneError> {
        scene.validate()?;
        let _ = encode_scene_cbor(&scene)?;
        if let Ok(mut guard) = self.profiles.write() {
            guard.insert(DEFAULT_PROFILE_ID.to_owned(), Arc::new(scene));
        }
        Ok(())
    }

    /// Validate a candidate scene for `profile_id` (including `<= 16 KiB` wire CBOR size),
    /// atomically increment `revision`, persist to disk if configured, publish in-memory, and
    /// broadcast scene update ONLY to connected decks assigned to `profile_id`.
    pub async fn update_profile_scene_and_broadcast(
        &self,
        profile_id: &str,
        mut incoming: SceneDocument,
    ) -> Result<Arc<SceneDocument>, ProfileError> {
        let _mutation_guard = self.scene_mutation_lock.lock().await;
        validate_profile_id(profile_id).map_err(|err| ProfileError::InvalidId(err.to_string()))?;

        let current_rev = self
            .profile_scene_snapshot(profile_id)
            .ok_or_else(|| ProfileError::NotFound(profile_id.to_owned()))?
            .revision;
        incoming.revision = current_rev.saturating_add(1).max(1);

        // Validate all semantic, grid, icon name, and img_hash16 bounds BEFORE transcoding/persisting.
        incoming.validate()?;

        // Gate Lucide icon transcoding with `transcode_permits` inside `spawn_blocking`.
        if scene_has_any_icons(&incoming) {
            let permit = self.acquire_transcode_permit().await.map_err(|err| {
                ProfileError::InvalidScene(SceneError::IconRender(format!(
                    "icon transcoder unavailable: {err}"
                )))
            })?;
            let assets = Arc::clone(&self.assets);
            let icon_cache = Arc::clone(&self.icon_cache);
            incoming = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                resolve_scene_icons_into(&assets, &icon_cache, &mut incoming)?;
                Ok::<SceneDocument, SceneError>(incoming)
            })
            .await
            .map_err(|err| {
                ProfileError::InvalidScene(SceneError::IconRender(format!(
                    "icon resolution task failed: {err}"
                )))
            })??;
        }

        // Validate <= 16 KiB wire CBOR bounds AFTER icon resolution so resolved img_hash16 bytes are included.
        let _ = encode_scene_cbor(&incoming)?;

        let updated = Arc::new(incoming);

        if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let pid = profile_id.to_owned();
            let scene_to_save = Arc::clone(&updated);
            tokio::task::spawn_blocking(move || store.save_profile_scene(&pid, &scene_to_save))
                .await
                .map_err(|err| {
                    ProfileError::Persist(StoreError::Io(std::io::Error::other(format!(
                        "scene persistence task failed: {err}"
                    ))))
                })??;
        }

        if let Ok(mut guard) = self.profiles.write() {
            guard.insert(profile_id.to_owned(), Arc::clone(&updated));
        }

        let _ = self.broadcast_scene_push_for_profile(profile_id);
        Ok(updated)
    }

    /// Validate a candidate scene for the built-in `"default"` profile (including `<= 16 KiB` wire
    /// CBOR size), atomically increment `revision`, persist to `scene.json` if configured, publish
    /// in-memory, and push ONLY to decks assigned to `"default"`.
    pub async fn update_scene_and_broadcast(
        &self,
        incoming: SceneDocument,
    ) -> Result<Arc<SceneDocument>, SceneUpdateError> {
        self.update_profile_scene_and_broadcast(DEFAULT_PROFILE_ID, incoming)
            .await
            .map_err(|err| match err {
                ProfileError::InvalidScene(s) => SceneUpdateError::Invalid(s),
                ProfileError::Persist(st) => SceneUpdateError::Persist(st),
                other => SceneUpdateError::Persist(StoreError::InvalidProfile(other.to_string())),
            })
    }

    /// Push the current scene revision (preserving per-session `known_assets` LRU) ONLY to
    /// connected decks assigned to `profile_id`.
    #[must_use]
    pub fn broadcast_scene_push_for_profile(&self, profile_id: &str) -> usize {
        let senders: Vec<mpsc::Sender<SessionControl>> = self.sessions.lock().map_or_default(|g| {
            g.active
                .values()
                .filter(|h| h.scene_profile == profile_id)
                .map(|h| h.ctrl_tx.clone())
                .collect()
        });
        let mut count = 0usize;
        for tx in &senders {
            if tx.try_send(SessionControl::PushScene).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Push each connected deck's current assigned profile scene revision (preserving per-session
    /// `known_assets` LRU).
    #[must_use]
    pub fn broadcast_scene_push(&self) -> usize {
        let senders: Vec<mpsc::Sender<SessionControl>> = self
            .sessions
            .lock()
            .map_or_default(|g| g.active.values().map(|h| h.ctrl_tx.clone()).collect());
        let mut count = 0usize;
        for tx in &senders {
            if tx.try_send(SessionControl::PushScene).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Queue a full scene resync (clearing per-session `known_assets` LRU so evicted assets are
    /// re-probed) to every connected deck.
    #[must_use]
    pub fn broadcast_scene_resync(&self) -> usize {
        let senders: Vec<mpsc::Sender<SessionControl>> = self
            .sessions
            .lock()
            .map_or_default(|g| g.active.values().map(|h| h.ctrl_tx.clone()).collect());
        let mut count = 0usize;
        for tx in &senders {
            if tx.try_send(SessionControl::ResyncScene).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Send a transient [`Toast`] notification to one specific connected device.
    pub fn send_toast_to_device(
        &self,
        device_id: &str,
        message: impl Into<String>,
        duration_ms: u32,
    ) -> Result<(), SessionControlError> {
        let msg =
            crate::scene::sanitize_lvgl_text(&message.into(), openplaten_protocol::MAX_MESSAGE_LEN);
        if msg.trim().is_empty() {
            return Ok(());
        }
        let toast = Toast {
            message: msg,
            duration_ms: duration_ms.clamp(MIN_TOAST_DURATION_MS, MAX_TOAST_DURATION_MS),
        };
        let ctrl_tx = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| g.active.get(device_id).map(|h| h.ctrl_tx.clone()))
            .ok_or_else(|| SessionControlError::DeviceOffline(device_id.to_owned()))?;

        ctrl_tx
            .try_send(SessionControl::SendToast(toast))
            .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))
    }

    /// Validate an optional overlay ID for `OverlayDismiss` (non-empty, `<= 64 B`, no control chars).
    pub fn validate_overlay_dismiss_id(
        overlay_id: Option<String>,
    ) -> Result<Option<String>, &'static str> {
        match overlay_id {
            None => Ok(None),
            Some(id) => {
                if id.is_empty() {
                    return Err("overlay_id cannot be empty");
                }
                if id.len() > MAX_OVERLAY_ID_LEN {
                    return Err("overlay_id exceeds maximum length of 64 bytes");
                }
                if id.chars().any(char::is_control) {
                    return Err("overlay_id cannot contain control characters");
                }
                Ok(Some(id))
            }
        }
    }

    /// Sanitize and validate an [`OverlayShow`] modal against LVGL text and protocol wire limits.
    pub fn sanitize_overlay_show(mut ov: OverlayShow) -> Result<OverlayShow, &'static str> {
        if ov.overlay_id.is_empty() {
            return Err("overlay_id cannot be empty");
        }
        if ov.overlay_id.len() > MAX_OVERLAY_ID_LEN {
            return Err("overlay_id exceeds maximum length of 64 bytes");
        }
        if ov.overlay_id.chars().any(char::is_control) {
            return Err("overlay_id cannot contain control characters");
        }

        ov.title = crate::scene::sanitize_lvgl_text(&ov.title, MAX_OVERLAY_TITLE_LEN);
        if ov.title.trim().is_empty() {
            return Err("overlay title cannot be empty");
        }

        ov.subtitle = ov.subtitle.and_then(|s| {
            let cleaned = crate::scene::sanitize_lvgl_text(&s, MAX_OVERLAY_SUBTITLE_LEN);
            if cleaned.trim().is_empty() {
                None
            } else {
                Some(cleaned)
            }
        });

        if ov.items.is_empty() || ov.items.len() > MAX_OVERLAY_ITEMS {
            return Err("overlay items must contain 1..=12 entries");
        }

        for item in &mut ov.items {
            if item.id.is_empty() {
                return Err("overlay item id cannot be empty");
            }
            if item.id.len() > MAX_OVERLAY_ID_LEN {
                return Err("overlay item id exceeds maximum length of 64 bytes");
            }
            if item.id.chars().any(char::is_control) {
                return Err("overlay item id cannot contain control characters");
            }

            item.label = crate::scene::sanitize_lvgl_text(&item.label, MAX_OVERLAY_TITLE_LEN);
            if item.label.trim().is_empty() {
                return Err("overlay item label cannot be empty");
            }

            item.sublabel = item.sublabel.take().and_then(|s| {
                let cleaned = crate::scene::sanitize_lvgl_text(&s, MAX_OVERLAY_SUBTITLE_LEN);
                if cleaned.trim().is_empty() {
                    None
                } else {
                    Some(cleaned)
                }
            });

            item.badge = item.badge.take().and_then(|b| {
                let cleaned = crate::scene::sanitize_lvgl_text(&b, MAX_OVERLAY_BADGE_LEN);
                if cleaned.trim().is_empty() {
                    None
                } else {
                    Some(cleaned)
                }
            });

            if let Some(rgb) = item.accent_rgb
                && rgb > MAX_RGB_COLOR
            {
                return Err("overlay item accent_rgb must be <= 0x00FFFFFF");
            }
        }

        ov.timeout_ms = ov.timeout_ms.map(|t| t.min(MAX_OVERLAY_TIMEOUT_MS));
        Ok(ov)
    }

    fn check_overlay_rate_limit(&self, device_id: &str) -> bool {
        let Ok(mut guard) = self.overlay_rate_limits.lock() else {
            return false;
        };
        let now = Instant::now();
        let queue = guard.entry(device_id.to_owned()).or_default();
        while let Some(&front) = queue.front() {
            if now.duration_since(front) >= OVERLAY_RATE_WINDOW {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= MAX_OVERLAY_SHOWS_PER_WINDOW {
            return false;
        }
        queue.push_back(now);
        true
    }

    /// Broadcast a sanitized [`OverlayShow`] modal to all connected authenticated deck sessions
    /// that negotiated [`CAP_OVERLAY_MODAL`] and pass the per-device rate limit.
    pub fn broadcast_overlay_show(&self, overlay: OverlayShow) -> Result<usize, &'static str> {
        let sanitized = Self::sanitize_overlay_show(overlay)?;
        let targets: Vec<(String, mpsc::Sender<SessionControl>, bool)> =
            self.sessions.lock().map_or_default(|g| {
                g.active
                    .iter()
                    .map(|(id, h)| (id.clone(), h.ctrl_tx.clone(), h.has_overlay_modal_cap()))
                    .collect()
            });
        let mut count = 0usize;
        for (dev_id, tx, capable) in targets {
            if !capable {
                tracing::debug!(
                    device_id = %dev_id,
                    "skipping OverlayShow for device without CAP_OVERLAY_MODAL"
                );
                continue;
            }
            if !self.check_overlay_rate_limit(&dev_id) {
                tracing::warn!(
                    device_id = %dev_id,
                    "skipping OverlayShow due to per-device rate limit"
                );
                continue;
            }
            if tx
                .try_send(SessionControl::SendOverlayShow(sanitized.clone()))
                .is_ok()
            {
                count += 1;
            } else {
                tracing::warn!(
                    device_id = %dev_id,
                    "failed to queue OverlayShow on session control channel"
                );
            }
        }
        Ok(count)
    }

    /// Send a sanitized [`OverlayShow`] modal to one specific connected device.
    pub fn send_overlay_show_to_device(
        &self,
        device_id: &str,
        overlay: OverlayShow,
    ) -> Result<(), SessionControlError> {
        let sanitized = Self::sanitize_overlay_show(overlay)
            .map_err(|msg| SessionControlError::InvalidOverlay(msg.to_owned()))?;
        let (ctrl_tx, capable) = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| {
                g.active
                    .get(device_id)
                    .map(|h| (h.ctrl_tx.clone(), h.has_overlay_modal_cap()))
            })
            .ok_or_else(|| SessionControlError::DeviceOffline(device_id.to_owned()))?;

        if !capable {
            return Err(SessionControlError::Unsupported(device_id.to_owned()));
        }
        if !self.check_overlay_rate_limit(device_id) {
            return Err(SessionControlError::RateLimited(device_id.to_owned()));
        }

        ctrl_tx
            .try_send(SessionControl::SendOverlayShow(sanitized))
            .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))
    }

    /// Send an [`OverlayDismiss`] command to one specific connected capable device.
    pub fn send_overlay_dismiss_to_device(
        &self,
        device_id: &str,
        overlay_id: Option<String>,
    ) -> Result<(), SessionControlError> {
        let validated_id = Self::validate_overlay_dismiss_id(overlay_id)
            .map_err(|msg| SessionControlError::InvalidOverlay(msg.to_owned()))?;
        let (ctrl_tx, capable) = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| {
                g.active
                    .get(device_id)
                    .map(|h| (h.ctrl_tx.clone(), h.has_overlay_modal_cap()))
            })
            .ok_or_else(|| SessionControlError::DeviceOffline(device_id.to_owned()))?;

        if !capable {
            return Err(SessionControlError::Unsupported(device_id.to_owned()));
        }

        ctrl_tx
            .try_send(SessionControl::SendOverlayDismiss(OverlayDismiss {
                overlay_id: validated_id,
            }))
            .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))
    }

    /// Broadcast an [`OverlayDismiss`] command to all connected authenticated deck sessions
    /// that negotiated [`CAP_OVERLAY_MODAL`].
    pub fn broadcast_overlay_dismiss(&self, overlay_id: Option<String>) -> usize {
        let validated_id = match Self::validate_overlay_dismiss_id(overlay_id) {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(error = err, "ignoring invalid overlay dismiss id");
                return 0;
            }
        };
        let dismiss = OverlayDismiss {
            overlay_id: validated_id,
        };
        let targets: Vec<(String, mpsc::Sender<SessionControl>, bool)> =
            self.sessions.lock().map_or_default(|g| {
                g.active
                    .iter()
                    .map(|(id, h)| (id.clone(), h.ctrl_tx.clone(), h.has_overlay_modal_cap()))
                    .collect()
            });
        let mut count = 0usize;
        for (dev_id, tx, capable) in targets {
            if !capable {
                continue;
            }
            if tx
                .try_send(SessionControl::SendOverlayDismiss(dismiss.clone()))
                .is_ok()
            {
                count += 1;
            } else {
                tracing::warn!(
                    device_id = %dev_id,
                    "failed to queue OverlayDismiss on session control channel"
                );
            }
        }
        count
    }

    /// Dispatch a device `OverlaySelect` event to registered Lua `deck:on_modal(...)` handlers
    /// without blocking the caller or device receive loop.
    pub fn dispatch_lua_overlay_select(
        &self,
        device_id: &str,
        overlay_id: String,
        item_id: String,
        index: u16,
    ) {
        let Some(dispatch) = self.lua_dispatch_snapshot() else {
            return;
        };
        let scene_rev = self.device_scene_snapshot(device_id).revision;
        let deadline = Some(SystemTime::now() + DEFAULT_ACTION_DEADLINE);
        let (active_target_id, target_session) = self
            .targets
            .resolve_action_context(device_id, scene_rev, None, deadline)
            .map_or_else(
                |_| (String::new(), 0),
                |ctx| (ctx.target_id, ctx.target_session),
            );
        let deadline_unix_ms =
            Some(utc_now_ms().saturating_add(
                u64::try_from(DEFAULT_ACTION_DEADLINE.as_millis()).unwrap_or(5_000),
            ));
        let meta = InteractionMeta {
            deck_id: device_id.to_owned(),
            interaction_id: Uuid::new_v4(),
            scene_revision: scene_rev,
            active_target_id,
            target_session,
            widget_id: None,
            event_kind: Some("overlay_select".to_owned()),
            deadline_unix_ms,
        };
        let sup = Arc::clone(&dispatch.supervisor);
        let lua_cancel = dispatch.cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = lua_cancel.cancelled() => {}
                res = sup.dispatch_overlay_select_with_meta(
                    meta,
                    overlay_id.clone(),
                    item_id.clone(),
                    index,
                ) => {
                    if let Err(err) = res {
                        tracing::debug!(
                            overlay_id = %overlay_id,
                            item_id = %item_id,
                            index,
                            error = %err,
                            "Lua overlay_select dispatch failed"
                        );
                    }
                }
            }
        });
    }

    /// Allocate the next monotonic Hub session identifier (`>= 1`).
    fn allocate_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::AcqRel)
    }

    /// Register a newly authenticated session as the single authoritative owner for `device_id`,
    /// enforcing strict per-device monotonicity so slower older handshakes can never regress
    /// a newer authoritative session.
    fn register_active_session(
        &self,
        device_id: &str,
        handle: ActiveSessionHandle,
    ) -> RegisterSessionResult {
        if let Ok(mut guard) = self.sessions.lock() {
            if let Some(&highest) = guard.highest_session_id.get(device_id)
                && handle.session_id <= highest
            {
                return RegisterSessionResult::AlreadySuperseded {
                    authoritative_session_id: highest,
                };
            }
            guard
                .highest_session_id
                .insert(device_id.to_owned(), handle.session_id);
            let displaced = guard.active.insert(device_id.to_owned(), handle);
            RegisterSessionResult::Registered { displaced }
        } else {
            RegisterSessionResult::Registered { displaced: None }
        }
    }

    /// Unregister a session ONLY if it is still the active session for `device_id`.
    fn unregister_active_session(&self, device_id: &str, session_id: u64) {
        if let Ok(mut guard) = self.sessions.lock()
            && guard
                .active
                .get(device_id)
                .is_some_and(|h| h.session_id == session_id)
        {
            guard.active.remove(device_id);
            if let Ok(mut rl) = self.overlay_rate_limits.lock() {
                rl.remove(device_id);
            }
        }
    }

    /// Return `true` if `session_id` is still the authoritative active session for `device_id`.
    ///
    /// Used as an ownership fence right before dispatching new holds/actions so a displaced
    /// session can never inject actions after a replacement session has been registered.
    #[must_use]
    pub fn is_session_current(&self, device_id: &str, session_id: u64) -> bool {
        self.sessions.lock().is_ok_and(|g| {
            g.active
                .get(device_id)
                .is_some_and(|h| h.session_id == session_id)
        })
    }

    /// Return the count of currently connected authenticated devices.
    #[must_use]
    pub fn active_device_count(&self) -> usize {
        self.sessions.lock().map_or(0, |g| g.active.len())
    }

    /// Resolve declarative active-state icon/label/bg/fg overrides on `delta` whenever
    /// `delta.active` is `Some(is_active)` and the target widget or composite node defines
    /// matching `active_*` fields in `scene` (without overriding fields explicitly set on `delta`).
    pub fn apply_declarative_active_styles(&self, scene: &SceneDocument, delta: &mut WidgetDelta) {
        let Some(is_active) = delta.active else {
            return;
        };
        let Some(target) = find_active_style_target(scene, &delta.widget_id) else {
            return;
        };

        if delta.img_hash16.is_none() && target.active_icon.is_some() {
            if is_active {
                if let Some(spec) = target.active_icon {
                    let color = spec
                        .color_rgb
                        .or(target.active_fg_rgb)
                        .or(target.default_fg_rgb)
                        .unwrap_or(DEFAULT_ICON_FG_RGB)
                        & MAX_RGB_COLOR;
                    let size = spec
                        .size_px
                        .or_else(|| target.default_icon.and_then(|i| i.size_px))
                        .unwrap_or(target.default_icon_size);
                    let stroke = spec
                        .stroke_width_x10
                        .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                    if let Ok(hash16) = self.resolve_icon_sync(&spec.name, color, size, stroke) {
                        delta.img_hash16 = Some(hash16);
                    }
                }
            } else if let Some(spec) = target.default_icon {
                let color = spec
                    .color_rgb
                    .or(target.default_fg_rgb)
                    .unwrap_or(DEFAULT_ICON_FG_RGB)
                    & MAX_RGB_COLOR;
                let size = spec.size_px.unwrap_or(target.default_icon_size);
                let stroke = spec
                    .stroke_width_x10
                    .unwrap_or(DEFAULT_ICON_STROKE_WIDTH_X10);
                if let Ok(hash16) = self.resolve_icon_sync(&spec.name, color, size, stroke) {
                    delta.img_hash16 = Some(hash16);
                }
            } else if let Some(hex_str) = target.default_img_hash16
                && let Ok(hash16) = parse_hash16_hex(hex_str)
            {
                delta.img_hash16 = Some(hash16);
            } else {
                // Iconless widget with `active_icon`: emit clear sentinel so inactive state does
                // not stay stuck displaying the active icon.
                delta.img_hash16 = Some([0u8; 16]);
            }
        }

        if delta.label.is_none() && target.active_label.is_some() {
            delta.label = if is_active {
                target.active_label.map(str::to_owned)
            } else {
                Some(target.default_label.to_owned())
            };
        }

        if delta.bg_rgb.is_none() && target.active_bg_rgb.is_some() {
            delta.bg_rgb = if is_active {
                target.active_bg_rgb
            } else {
                target.default_bg_rgb.or(Some(0x001E_293B))
            };
        }

        if delta.fg_rgb.is_none() && target.active_fg_rgb.is_some() {
            delta.fg_rgb = if is_active {
                target.active_fg_rgb
            } else {
                target.default_fg_rgb.or(Some(0x00F8_FAFC))
            };
        }
    }

    /// Broadcast a coalesced [`WidgetPatch`] (split into chunks of at most
    /// [`MAX_PATCHES_PER_FRAME`]) tagged with `profile_id`'s `scene_revision` ONLY to connected
    /// decks assigned to `profile_id`. Automatically applies declarative `active_*` styles against
    /// `profile_id`'s scene. Returns the count of deck sessions queued.
    pub fn broadcast_widget_patch_for_profile(
        &self,
        profile_id: &str,
        deltas: &[WidgetDelta],
    ) -> usize {
        if deltas.is_empty() {
            return 0;
        }
        let Some(scene) = self.profile_scene_snapshot(profile_id) else {
            return 0;
        };
        let senders: Vec<mpsc::Sender<SessionControl>> = self.sessions.lock().map_or_default(|g| {
            g.active
                .values()
                .filter(|h| h.scene_profile == profile_id)
                .map(|h| h.ctrl_tx.clone())
                .collect()
        });
        if senders.is_empty() {
            return 0;
        }
        self.send_patch_to_group(&scene, &senders, deltas)
    }

    fn send_patch_to_group(
        &self,
        scene: &SceneDocument,
        senders: &[mpsc::Sender<SessionControl>],
        deltas: &[WidgetDelta],
    ) -> usize {
        let base_rev = scene.revision;
        let mut resolved_deltas = deltas.to_vec();
        for delta in &mut resolved_deltas {
            if delta.active.is_some() {
                self.apply_declarative_active_styles(scene, delta);
            }
        }
        let mut delivered_sessions = 0usize;
        for chunk in split_widget_deltas_by_frame_budget(base_rev, resolved_deltas) {
            let patch_seq = self.next_patch_seq.fetch_add(1, Ordering::AcqRel);
            let patch = WidgetPatch {
                base_rev,
                patch_seq,
                deltas: chunk,
                active_tab_id: None,
            };
            let mut chunk_sent = 0usize;
            for tx in senders {
                if tx
                    .try_send(SessionControl::SendWidgetPatch(patch.clone()))
                    .is_ok()
                {
                    chunk_sent += 1;
                }
            }
            delivered_sessions = delivered_sessions.max(chunk_sent);
        }
        delivered_sessions
    }

    /// Broadcast a coalesced [`WidgetPatch`] (split into chunks of at most
    /// [`MAX_PATCHES_PER_FRAME`]) grouped by each connected deck's assigned profile ID so every
    /// deck receives its own `scene_revision` and declarative `active_*` styles without redundant
    /// work when multiple decks share a profile. Returns the count of deck sessions queued.
    pub fn broadcast_widget_patch(&self, deltas: &[WidgetDelta]) -> usize {
        if deltas.is_empty() {
            return 0;
        }
        let mut by_profile: BTreeMap<String, Vec<mpsc::Sender<SessionControl>>> = BTreeMap::new();
        if let Ok(guard) = self.sessions.lock() {
            for h in guard.active.values() {
                by_profile
                    .entry(h.scene_profile.clone())
                    .or_default()
                    .push(h.ctrl_tx.clone());
            }
        }
        if by_profile.is_empty() {
            return 0;
        }

        let mut total_delivered = 0usize;
        for (profile_id, senders) in by_profile {
            let scene = self
                .profile_scene_snapshot(&profile_id)
                .unwrap_or_else(|| self.scene_snapshot());
            total_delivered += self.send_patch_to_group(&scene, &senders, deltas);
        }
        total_delivered
    }

    /// Broadcast a [`WidgetPatch`] carrying `active_tab_id` to switch active layers across all
    /// connected authenticated deck sessions whose assigned profile contains `tab_id`.
    #[must_use]
    pub fn broadcast_active_tab(&self, tab_id: &str) -> usize {
        self.broadcast_switch_tab(tab_id)
    }

    /// Broadcast a [`WidgetPatch`] carrying `active_tab_id` ONLY to connected decks assigned to
    /// `profile_id` when that profile contains `tab_id`.
    #[must_use]
    pub fn broadcast_switch_tab_for_profile(&self, profile_id: &str, tab_id: &str) -> usize {
        let Some(scene) = self.profile_scene_snapshot(profile_id) else {
            return 0;
        };
        if !scene.has_tab(tab_id) {
            return 0;
        }
        let base_rev = scene.revision;
        let senders: Vec<mpsc::Sender<SessionControl>> = self.sessions.lock().map_or_default(|g| {
            g.active
                .values()
                .filter(|h| h.scene_profile == profile_id)
                .map(|h| h.ctrl_tx.clone())
                .collect()
        });
        if senders.is_empty() {
            return 0;
        }
        let patch_seq = self.next_patch_seq.fetch_add(1, Ordering::AcqRel);
        let patch = WidgetPatch {
            base_rev,
            patch_seq,
            deltas: Vec::new(),
            active_tab_id: Some(tab_id.to_owned()),
        };
        let mut count = 0usize;
        for tx in &senders {
            if tx
                .try_send(SessionControl::SendWidgetPatch(patch.clone()))
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Broadcast a [`WidgetPatch`] carrying `active_tab_id` grouped by assigned scene profile,
    /// skipping any profile that does not define `tab_id`.
    #[must_use]
    pub fn broadcast_switch_tab(&self, tab_id: &str) -> usize {
        let active_profiles = self.active_profile_ids();
        let mut total = 0usize;
        for profile_id in active_profiles {
            total += self.broadcast_switch_tab_for_profile(&profile_id, tab_id);
        }
        if total == 0 && !self.any_profile_has_tab(tab_id) {
            tracing::warn!(tab_id, "ignoring broadcast_switch_tab for unknown tab_id");
        }
        total
    }

    /// Build initial live state deltas (clock, active target, CPU/RAM, volume/mute, mic/window,
    /// media now-playing, and cached `lua:*` bindings) resolved against `scene`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn build_initial_live_deltas_for_scene(&self, scene: &SceneDocument) -> Vec<WidgetDelta> {
        let snap = self.live_state_snapshot();
        let mut deltas = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();

        let slot = |deltas: &mut Vec<WidgetDelta>,
                    index: &mut HashMap<String, usize>,
                    id: &str|
         -> usize {
            if let Some(&pos) = index.get(id) {
                return pos;
            }
            let pos = deltas.len();
            index.insert(id.to_owned(), pos);
            deltas.push(WidgetDelta {
                widget_id: id.to_owned(),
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
            });
            pos
        };

        let target_label = snap.active_target.as_deref().unwrap_or("None").to_owned();
        for t in scene.targets_for_binding(&DataBinding::HostActiveTarget) {
            let p = slot(&mut deltas, &mut index, t.id);
            deltas[p].label = Some(target_label.clone());
        }

        if !snap.clock_time.is_empty() {
            let mut emitted_chrome = false;
            for t in scene.targets_for_binding(&DataBinding::ClockTime) {
                if t.id == "clock_time" {
                    emitted_chrome = true;
                }
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(snap.clock_time.clone());
            }
            if !emitted_chrome {
                let p = slot(&mut deltas, &mut index, "clock_time");
                deltas[p].label = Some(snap.clock_time.clone());
            }
        }
        if !snap.clock_date.is_empty() {
            for t in scene.targets_for_binding(&DataBinding::ClockDate) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(snap.clock_date.clone());
            }
        }

        if let Some(cpu_pct) = snap.cpu_pct {
            let cpu_val = ((cpu_pct.clamp(0.0, 100.0) * 10.0).round() as i32).clamp(0, 1000);
            let cpu_str = format!("{cpu_pct:.0}%");
            for t in scene.targets_for_binding(&DataBinding::SysCpuPct) {
                let p = slot(&mut deltas, &mut index, t.id);
                if t.node.is_none() && t.widget.kind == WidgetKind::Gauge {
                    deltas[p].sublabel = Some(cpu_str.clone());
                    deltas[p].value.get_or_insert(cpu_val);
                } else {
                    deltas[p].label = Some(cpu_str.clone());
                }
            }
            for t in scene.targets_for_binding(&DataBinding::SysCpuBar) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].value = Some(cpu_val);
                if t.node.is_none()
                    && t.widget.kind == WidgetKind::Gauge
                    && deltas[p].sublabel.is_none()
                {
                    deltas[p].sublabel = Some(cpu_str.clone());
                }
            }
        }

        if let Some(ram_pct) = snap.ram_pct {
            let ram_val = i32::from(ram_pct.min(100)) * 10;
            let ram_str = format!("{}%", ram_pct.min(100));
            for t in scene.targets_for_binding(&DataBinding::SysRamPct) {
                let p = slot(&mut deltas, &mut index, t.id);
                if t.node.is_none() && t.widget.kind == WidgetKind::Gauge {
                    deltas[p].sublabel = Some(ram_str.clone());
                    deltas[p].value.get_or_insert(ram_val);
                } else {
                    deltas[p].label = Some(ram_str.clone());
                }
            }
            for t in scene.targets_for_binding(&DataBinding::SysRamBar) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].value = Some(ram_val);
                if t.node.is_none()
                    && t.widget.kind == WidgetKind::Gauge
                    && deltas[p].sublabel.is_none()
                {
                    deltas[p].sublabel = Some(ram_str.clone());
                }
            }
        }
        if let Some(gb) = snap.ram_used_gb {
            let gb_str = format!("{gb:.1} GB");
            for t in scene.targets_for_binding(&DataBinding::SysRamUsedGb) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(gb_str.clone());
            }
        }

        if let Some(vol_pct) = snap.volume_pct {
            let val = i32::from(vol_pct.min(100)) * 10;
            let lbl = format!("{}%", vol_pct.min(100));
            for t in scene.targets_for_binding(&DataBinding::AudioVolumeLevel) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].sublabel = Some(lbl.clone());
                deltas[p].value = Some(val);
            }
            for t in scene.targets_for_binding(&DataBinding::AudioVolumePct) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(lbl.clone());
            }
        }
        if let Some(muted) = snap.muted {
            for t in scene.targets_for_binding(&DataBinding::AudioMuted) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].active = Some(muted);
            }
        }
        if let Some(mic_muted) = snap.mic_muted {
            let mic_lbl = if mic_muted { "Muted" } else { "Live" }.to_owned();
            for t in scene.targets_for_binding(&DataBinding::LuaState("audio.mic_muted".to_owned()))
            {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].active = Some(mic_muted);
                deltas[p].label = Some(mic_lbl.clone());
            }
        }
        if let Some(ref app) = snap.foreground_app {
            for t in scene.targets_for_binding(&DataBinding::LuaState("window.app".to_owned())) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(app.clone());
            }
        }
        if let Some(ref title) = snap.foreground_title {
            for t in scene.targets_for_binding(&DataBinding::LuaState("window.title".to_owned())) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(title.clone());
            }
        }

        let media_source_label = snap.media.source_label.clone().unwrap_or_else(|| {
            let count = if snap.media.sessions.is_empty() {
                usize::from(snap.media.source_app.is_some() || !snap.media.title.is_empty())
            } else {
                snap.media.sessions.len()
            };
            format_media_source_label(snap.media.source_app.as_deref(), count)
        });
        for t in scene.media_source_targets() {
            let p = slot(&mut deltas, &mut index, t.id);
            deltas[p].label = Some(media_source_label.clone());
        }

        if !snap.media.title.is_empty() {
            let art_hash = snap
                .media
                .art_hash16_hex
                .as_deref()
                .and_then(|s| parse_hash16_hex(s).ok())
                .filter(|h| self.assets.get_by_hash16(h).is_some());
            for t in scene.targets_for_binding(&DataBinding::MediaCard) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(snap.media.title.clone());
                deltas[p].sublabel = Some(snap.media.artist.clone());
                deltas[p].active = Some(snap.media.is_playing);
                if art_hash.is_some() {
                    deltas[p].img_hash16 = art_hash;
                }
            }
            for t in scene.targets_for_binding(&DataBinding::MediaTitle) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(snap.media.title.clone());
            }
            for t in scene.targets_for_binding(&DataBinding::MediaArtist) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(snap.media.artist.clone());
            }
            for t in scene.targets_for_binding(&DataBinding::MediaAlbum) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].label = Some(snap.media.album.clone());
            }
            if let Some(h) = art_hash {
                for t in scene.targets_for_binding(&DataBinding::MediaArt) {
                    let p = slot(&mut deltas, &mut index, t.id);
                    deltas[p].img_hash16 = Some(h);
                }
            }
            for t in scene.targets_for_binding(&DataBinding::MediaProgress) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].value = Some(snap.media.progress_permille.clamp(0, 1000));
                deltas[p].active = Some(snap.media.is_playing);
            }
            for t in scene.targets_for_binding(&DataBinding::MediaIsPlaying) {
                let p = slot(&mut deltas, &mut index, t.id);
                deltas[p].active = Some(snap.media.is_playing);
            }
        }

        for (binding_key, val) in &snap.lua_bindings {
            if let Ok(binding) = DataBinding::parse_str(binding_key) {
                for t in scene.targets_for_binding(&binding) {
                    let p = slot(&mut deltas, &mut index, t.id);
                    if val.label.is_some() {
                        deltas[p].label.clone_from(&val.label);
                    }
                    if val.sublabel.is_some() {
                        deltas[p].sublabel.clone_from(&val.sublabel);
                    }
                    if val.active.is_some() {
                        deltas[p].active = val.active;
                    }
                    if val.value.is_some() {
                        deltas[p].value = val.value;
                    }
                }
            }
        }

        deltas
    }

    /// Broadcast a transient [`Toast`] notification to every connected authenticated deck session.
    /// Sanitizes control characters, clamps duration to `250..=10_000 ms`, and truncates `message`
    /// safely at a UTF-8 char boundary to `MAX_MESSAGE_LEN`.
    pub fn broadcast_toast(&self, message: impl Into<String>, duration_ms: u32) -> usize {
        let msg =
            crate::scene::sanitize_lvgl_text(&message.into(), openplaten_protocol::MAX_MESSAGE_LEN);
        if msg.trim().is_empty() {
            return 0;
        }
        let toast = Toast {
            message: msg,
            duration_ms: duration_ms.clamp(MIN_TOAST_DURATION_MS, MAX_TOAST_DURATION_MS),
        };
        let senders: Vec<mpsc::Sender<SessionControl>> = self
            .sessions
            .lock()
            .map_or_default(|g| g.active.values().map(|h| h.ctrl_tx.clone()).collect());
        let mut count = 0usize;
        for tx in &senders {
            if tx
                .try_send(SessionControl::SendToast(toast.clone()))
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Trigger a full transactional `SceneBegin/Chunk/Commit` resync for a connected device.
    pub fn trigger_scene_resync(&self, device_id: &str) -> Result<u64, SessionControlError> {
        let ctrl_tx = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| g.active.get(device_id).map(|h| h.ctrl_tx.clone()))
            .ok_or_else(|| SessionControlError::DeviceOffline(device_id.to_owned()))?;

        ctrl_tx
            .try_send(SessionControl::ResyncScene)
            .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))?;

        Ok(self.device_scene_snapshot(device_id).revision)
    }

    /// Execute (or safely simulate) a [`ButtonAction`] from the Control API (`POST /api/v1/actions/test`).
    ///
    /// Converts press-and-hold key actions into single key taps during testing so a test press
    /// can never leave a physical modifier or key stuck down.
    pub async fn test_action(&self, action: &ButtonAction) -> Result<TestActionOutcome, String> {
        let scene = self.scene_snapshot();
        match action {
            ButtonAction::HoldKey { keys, mods, .. }
            | ButtonAction::Agent(AgentCommand::KeyHold { keys, mods, .. }) => {
                let target_id = self
                    .dispatch_test_key_tap(scene.revision, keys, mods)
                    .await?;
                Ok(TestActionOutcome {
                    ok: true,
                    simulated: false,
                    message: format!("Sent test hold+release tap to target '{target_id}'"),
                })
            }
            ButtonAction::Agent(cmd) => {
                let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
                let ctx = self
                    .targets
                    .resolve_action_context("platen-test", scene.revision, None, Some(deadline))
                    .map_err(|err| err.to_string())?;
                self.targets
                    .dispatch(&ctx, cmd.clone())
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(TestActionOutcome {
                    ok: true,
                    simulated: false,
                    message: format!("Executed action on target '{}'", ctx.target_id),
                })
            }
            ButtonAction::SwitchTarget { target_id } => {
                let active_id = self
                    .targets
                    .set_active_target(target_id)
                    .map_err(|err| err.to_string())?;
                self.notify_active_target_changed();
                let _ = self.sync_target_bound_tab(&active_id);
                Ok(TestActionOutcome {
                    ok: true,
                    simulated: false,
                    message: format!("Switched active target to '{active_id}'"),
                })
            }
            ButtonAction::CycleTarget => match self.targets.cycle_active_target() {
                Some(active_id) => {
                    self.notify_active_target_changed();
                    let _ = self.sync_target_bound_tab(&active_id);
                    Ok(TestActionOutcome {
                        ok: true,
                        simulated: false,
                        message: format!("Cycled active target to '{active_id}'"),
                    })
                }
                None => Err("no targets configured to cycle".to_string()),
            },
            ButtonAction::SelectMediaSource => {
                let (selected, sessions) = self.media_sessions_snapshot();
                let active_label = selected.as_deref().unwrap_or("Auto");
                Ok(TestActionOutcome {
                    ok: true,
                    simulated: true,
                    message: format!(
                        "Media source picker ({} active session(s), current: {active_label})",
                        sessions.len()
                    ),
                })
            }
            ButtonAction::SwitchTab { tab_id } => {
                if !scene.has_tab(tab_id) {
                    return Err(format!(
                        "tab '{tab_id}' does not exist in the current scene"
                    ));
                }
                let sent = self.broadcast_active_tab(tab_id);
                if sent > 0 {
                    Ok(TestActionOutcome {
                        ok: true,
                        simulated: false,
                        message: format!("Switched {sent} connected deck(s) to tab '{tab_id}'"),
                    })
                } else {
                    Ok(TestActionOutcome {
                        ok: true,
                        simulated: true,
                        message: format!(
                            "Validated tab switch to '{tab_id}' (no deck currently connected)"
                        ),
                    })
                }
            }
            ButtonAction::VolumeSlider { .. } => Ok(TestActionOutcome {
                ok: true,
                simulated: true,
                message: "Volume slider is continuous (drag on deck to adjust)".to_string(),
            }),
        }
    }

    async fn dispatch_test_key_tap(
        &self,
        scene_revision: u64,
        keys: &[openplaten_agent::KeyCode],
        mods: &[openplaten_agent::Modifier],
    ) -> Result<String, String> {
        let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
        let ctx = self
            .targets
            .resolve_action_context("platen-test", scene_revision, None, Some(deadline))
            .map_err(|err| err.to_string())?;
        let lease_id = Uuid::new_v4();
        let cmd = AgentCommand::KeyHold {
            lease_id,
            keys: keys.to_vec(),
            mods: mods.to_vec(),
            ttl_ms: Some(250),
        };
        self.targets
            .dispatch(&ctx, cmd)
            .await
            .map_err(|err| err.to_string())?;
        let _ = self
            .targets
            .dispatch(&ctx, AgentCommand::KeyRelease { lease_id })
            .await;
        Ok(ctx.target_id)
    }

    /// Send an authenticated USB-only [`ProvisionNet`] request to `device_id` and await its
    /// sequence-correlated [`ProvisionNetAck`] (bounded by [`PROVISION_NET_TIMEOUT`]).
    ///
    /// Strictly refuses non-USB sessions (`ActiveTransport::Wifi`) with
    /// [`SessionControlError::UsbRequired`]. Never logs `wifi_pass` or `psk`.
    pub async fn provision_device_net(
        &self,
        device_id: &str,
        req: ProvisionNet,
    ) -> Result<ProvisionNetAck, SessionControlError> {
        let ctrl_tx = {
            let guard = self
                .sessions
                .lock()
                .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))?;
            let Some(handle) = guard.active.get(device_id) else {
                return Err(SessionControlError::DeviceOffline(device_id.to_owned()));
            };
            if handle.transport != ActiveTransport::Usb {
                return Err(SessionControlError::UsbRequired(device_id.to_owned()));
            }
            handle.ctrl_tx.clone()
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        ctrl_tx
            .try_send(SessionControl::ProvisionNet {
                req: Box::new(req),
                reply: reply_tx,
            })
            .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))?;

        let outer_timeout = PROVISION_NET_TIMEOUT * 2 + Duration::from_millis(500);
        match tokio::time::timeout(outer_timeout, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(SessionControlError::ProvisionCancelled(
                device_id.to_owned(),
            )),
            Err(_) => Err(SessionControlError::ProvisionTimeout(device_id.to_owned())),
        }
    }

    /// Release USB serial ownership for flashing, cancelling matching active USB sessions
    /// and awaiting OS handle close completion (bounded 2s timeout).
    pub async fn release_serial_and_wait(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        self.serial_leases
            .release_serial_and_wait(device_id_or_all, ttl)
            .await
    }

    /// Synchronous serial release helper (does not await handle close).
    pub fn release_serial(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        self.serial_leases.release_serial(device_id_or_all, ttl)
    }

    /// Reclaim USB serial ownership early.
    #[must_use]
    pub fn reclaim_serial(&self, device_id_or_all: &str) -> bool {
        self.serial_leases.reclaim_serial(device_id_or_all)
    }

    /// Snapshot all paired devices along with live session, telemetry, and latency stats.
    #[must_use]
    pub fn device_snapshots(&self) -> Vec<DeviceSnapshot> {
        let active_map: HashMap<String, ActiveSessionHandle> =
            self.sessions.lock().map_or_default(|g| g.active.clone());

        let paired_devices = self.paired_devices_snapshot();
        let mut snapshots = Vec::with_capacity(paired_devices.len());
        for paired in &paired_devices {
            let active = active_map.get(&paired.device_id);
            let (
                latest_telemetry,
                applied_scene_rev,
                latency,
                framing_errors,
                protocol_errors,
                events_processed,
                events_deduplicated,
            ) = self
                .device_status
                .lock()
                .ok()
                .and_then(|g| {
                    g.get(&paired.device_id).map(|st| {
                        (
                            st.latest_telemetry.clone(),
                            st.applied_scene_rev,
                            st.latency.snapshot(),
                            st.framing_errors,
                            st.protocol_errors,
                            st.events_processed,
                            st.events_deduplicated,
                        )
                    })
                })
                .unwrap_or_default();

            let port_name = active
                .and_then(|a| a.port_name.clone())
                .or_else(|| self.serial_leases.last_known_port(&paired.device_id));
            let serial_released = self
                .serial_leases
                .is_released(Some(&paired.device_id), port_name.as_deref());

            let scene_profile = active.map_or_else(
                || self.device_profile_id(&paired.device_id),
                |a| a.scene_profile.clone(),
            );
            let display_power = self.device_display_power(&paired.device_id);

            snapshots.push(DeviceSnapshot {
                device_id: paired.device_id.clone(),
                name: paired.name.clone(),
                connected: active.is_some(),
                session_id: active.map(|a| a.session_id),
                transport: active.map(|a| a.transport),
                port_name,
                fw_version: active.map(|a| a.fw_version.clone()),
                screen_w: active.map(|a| a.screen_w),
                screen_h: active.map(|a| a.screen_h),
                applied_scene_rev,
                scene_profile,
                display_power,
                serial_released,
                latest_telemetry,
                latency,
                framing_errors,
                protocol_errors,
                events_processed,
                events_deduplicated,
            });
        }
        snapshots
    }

    fn update_device_status<F>(&self, device_id: &str, f: F)
    where
        F: FnOnce(&mut DeviceRuntimeState),
    {
        if let Ok(mut guard) = self.device_status.lock() {
            let entry = guard.entry(device_id.to_owned()).or_default();
            f(entry);
        }
    }
}

#[derive(Debug)]
enum WriterCommand {
    Enqueue(Payload),
    QueueAsset(Arc<EncodedAsset>),
    QueueScene(Vec<Payload>),
    ProvisionNet {
        device_id: String,
        req: Box<ProvisionNet>,
        reply: oneshot::Sender<Result<ProvisionNetAck, SessionControlError>>,
    },
    SendImmediateAndClose(Payload),
    Shutdown,
}

/// Lossless high-priority inbound feedback forwarded to the writer via a dedicated channel
/// so `CreditGrant`, correlated `AssetAck`, and correlated `ProvisionNetAck` are NEVER dropped.
#[derive(Debug)]
enum WriterPriorityCommand {
    PeerCreditGrant(CreditGrant),
    SendExempt(Payload),
    AssetAck {
        ack_seq: Option<u64>,
        ack: AssetAck,
    },
    ProvisionNetAck {
        ack_seq: Option<u64>,
        ack: ProvisionNetAck,
    },
}

#[derive(Debug, Clone)]
struct ActiveInteraction {
    ctx: ActionContext,
    lease_id: Option<Uuid>,
    last_activity: Instant,
}

/// Boxed future type returned by [`FrameReader::next_frame`].
pub(crate) type FrameReadFuture<'a> =
    Pin<Box<dyn Future<Output = Option<Result<Bytes, FrameError>>> + Send + 'a>>;

/// Transport-agnostic inbound CBOR frame reader implemented by USB COBS and Wi-Fi WebSocket.
pub(crate) trait FrameReader: Send + 'static {
    fn next_frame(&mut self) -> FrameReadFuture<'_>;
}

/// Transport-agnostic outbound CBOR frame writer implemented by USB COBS and Wi-Fi WebSocket.
pub(crate) trait FrameWriter: Send + 'static {
    fn send_frame(
        &mut self,
        cbor: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), FrameError>> + Send + '_>>;

    fn flush_writer(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Run a complete per-deck COBS+CBOR session over any `AsyncRead + AsyncWrite` stream
/// (real `tokio_serial::SerialStream` or in-memory `tokio::io::duplex` for tests).
pub async fn run_deck_session<S>(
    stream: S,
    transport_kind: ActiveTransport,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_deck_session_with_port(stream, transport_kind, None, hub_state, cancel).await
}

/// Same as [`run_deck_session`], additionally binding an OS serial port path so
/// `release-serial` can match by either `device_id` or `port_name` and await handle close.
pub async fn run_deck_session_with_port<S>(
    stream: S,
    transport_kind: ActiveTransport,
    port_name: Option<String>,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let framed_read = CobsFrameReader::new(read_half);
    let framed_write = CobsFrameWriter(FramedWrite::new(write_half, UsbCobsCodec::new()));
    run_deck_session_transport(
        framed_read,
        framed_write,
        transport_kind,
        port_name,
        hub_state,
        cancel,
    )
    .await
}

/// Transport-agnostic per-deck session runner shared verbatim between USB COBS and Wi-Fi `wss://`.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run_deck_session_transport<R, W>(
    mut framed_read: R,
    framed_write: W,
    transport_kind: ActiveTransport,
    port_name: Option<String>,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    R: FrameReader,
    W: FrameWriter,
{
    let session_id = hub_state.allocate_session_id();
    let session_cancel = cancel.child_token();
    let writer_cancel = CancellationToken::new();

    // Keep `_usb_guard` alive until AFTER both `ReadHalf` and `WriteHalf` are dropped so
    // `release_serial_and_wait` observes close completion only once the OS handle is closed.
    let usb_guard: Option<UsbSessionGuard> = if transport_kind == ActiveTransport::Usb {
        Some(hub_state.serial_leases.register_usb_session(
            session_id,
            None,
            port_name.as_deref(),
            &session_cancel,
        ))
    } else {
        None
    };

    let flow_config = FlowConfig::default();
    let last_rx_seq = Arc::new(AtomicU64::new(0));
    let known_assets: Arc<Mutex<KnownAssetsLru>> = Arc::new(Mutex::new(KnownAssetsLru::default()));
    let (writer_tx, writer_rx) = mpsc::channel::<WriterCommand>(WRITER_CHANNEL_CAPACITY);
    let (ack_credit_tx, ack_credit_rx) =
        mpsc::channel::<WriterPriorityCommand>(WRITER_ACK_CREDIT_CHANNEL_CAPACITY);

    // Single dedicated outbound writer task: `send_frame` is NEVER cancelled mid-frame
    // during normal operation, and wire `seq` is assigned at actual transmit time.
    let mut writer_handle = tokio::spawn(run_writer_loop(
        framed_write,
        writer_rx,
        ack_credit_rx,
        flow_config,
        Arc::clone(&last_rx_seq),
        Arc::clone(&known_assets),
        writer_cancel.clone(),
    ));

    // Phase 1: 2-round mutual HMAC-SHA256 transcript handshake (Hello -> AuthChallenge -> AuthResponse).
    let authenticated = match perform_two_round_handshake(
        &hub_state,
        session_id,
        &mut framed_read,
        &writer_tx,
        &writer_cancel,
        &session_cancel,
        &last_rx_seq,
    )
    .await
    {
        Ok(auth) => auth,
        Err(err) => {
            drop(framed_read);
            drop(writer_tx);
            await_writer_drain(writer_handle, &writer_cancel).await;
            drop(usb_guard);
            return Err(err);
        }
    };

    let device_id = authenticated.hello.device_id.clone();

    // Attach verified device_id to USB lease manager; abort immediately if currently released.
    if transport_kind == ActiveTransport::Usb
        && hub_state
            .serial_leases
            .attach_device_id(session_id, &device_id)
    {
        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
        drop(framed_read);
        drop(writer_tx);
        await_writer_drain(writer_handle, &writer_cancel).await;
        drop(usb_guard);
        return Ok(SessionOutcome::Cancelled {
            device_id,
            session_id,
            released_keys: 0,
        });
    }

    // Phase 2: Authoritative monotonic single-owner session registration.
    let mut active_profile_id = hub_state.device_profile_id(&device_id);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<SessionControl>(SESSION_CTRL_CHANNEL_CAPACITY);
    let handle = ActiveSessionHandle {
        session_id,
        transport: transport_kind,
        port_name: port_name.clone(),
        fw_version: authenticated.hello.fw_version.clone(),
        screen_w: authenticated.hello.screen_w,
        screen_h: authenticated.hello.screen_h,
        negotiated_caps: authenticated.negotiated_caps,
        scene_profile: active_profile_id.clone(),
        applied_scene_rev: None,
        ctrl_tx,
        cancel: session_cancel.clone(),
    };

    match hub_state.register_active_session(&device_id, handle) {
        RegisterSessionResult::Registered { displaced } => {
            if let Some(previous) = displaced {
                tracing::info!(
                    device_id = %device_id,
                    old_session_id = previous.session_id,
                    new_session_id = session_id,
                    "superseding previous authenticated deck session"
                );
                if previous
                    .ctrl_tx
                    .try_send(SessionControl::Supersede {
                        new_session_id: session_id,
                        reason: Some("superseded by new authenticated session".to_owned()),
                    })
                    .is_err()
                {
                    previous.cancel.cancel();
                }
            }
        }
        RegisterSessionResult::AlreadySuperseded {
            authoritative_session_id,
        } => {
            tracing::info!(
                device_id = %device_id,
                session_id,
                authoritative_session_id,
                "aborting slower handshake superseded by newer session"
            );
            signal_writer_nonblocking(
                &writer_tx,
                &writer_cancel,
                WriterCommand::SendImmediateAndClose(Payload::Superseded(Superseded {
                    new_session_id: authoritative_session_id,
                    reason: Some("superseded during handshake".to_owned()),
                })),
            );
            drop(framed_read);
            drop(writer_tx);
            await_writer_drain(writer_handle, &writer_cancel).await;
            drop(usb_guard);
            return Ok(SessionOutcome::Superseded {
                device_id,
                session_id,
                new_session_id: authoritative_session_id,
                released_keys: 0,
            });
        }
    }

    // Send authenticated HelloAck (hub proof was already verified in AuthChallenge).
    let hello_ack = Payload::HelloAck(HelloAck {
        protocol_version: PROTOCOL_VERSION,
        session_id,
        negotiated_caps: authenticated.negotiated_caps,
        authenticated: true,
        initial_control_credits: flow_config.initial_control_credits,
        initial_bulk_credits: flow_config.initial_bulk_credits,
        utc_epoch_secs: utc_now_secs(),
        posix_tz: hub_state.config.posix_tz.clone(),
        auth_mac: None,
        reject_reason: None,
    });
    let _ = writer_tx.try_send(WriterCommand::Enqueue(hello_ack));

    // Push initial transactional scene if device revision/hash differs from this device's assigned
    // profile scene. Track `applied_scene_rev` separately so Control-lane `WidgetPatch` frames are
    // gated until the device confirms `SceneApplied { rev, ok: true }` (or already matched hash in `Hello`).
    let scene_doc = hub_state
        .profile_scene_snapshot(&active_profile_id)
        .unwrap_or_else(|| hub_state.scene_snapshot());
    let mut active_scene_rev = scene_doc.revision;
    let mut applied_scene_rev: Option<u64> = None;
    match build_scene_transfer(&scene_doc) {
        Ok((sha256, payloads)) => {
            if authenticated.hello.scene_revision == scene_doc.revision
                && authenticated.hello.scene_hash == Some(sha256)
            {
                applied_scene_rev = Some(scene_doc.revision);
                hub_state.set_session_applied_scene_rev(&device_id, session_id, applied_scene_rev);
                hub_state.update_device_status(&device_id, |st| {
                    st.applied_scene_rev = applied_scene_rev;
                });
                let power_deltas = hub_state
                    .device_display_power(&device_id)
                    .to_widget_deltas();
                send_direct_session_deltas(
                    &hub_state,
                    &scene_doc,
                    scene_doc.revision,
                    power_deltas,
                    &writer_tx,
                );
                let mut live_deltas = hub_state.build_initial_live_deltas_for_scene(&scene_doc);
                if !live_deltas.is_empty() {
                    for d in &mut live_deltas {
                        if d.active.is_some() {
                            hub_state.apply_declarative_active_styles(&scene_doc, d);
                        }
                    }
                    for chunk in
                        split_widget_deltas_by_frame_budget(scene_doc.revision, live_deltas)
                    {
                        let patch_seq = hub_state.next_patch_seq.fetch_add(1, Ordering::AcqRel);
                        let mut patch = WidgetPatch {
                            base_rev: scene_doc.revision,
                            patch_seq,
                            deltas: chunk,
                            active_tab_id: None,
                        };
                        queue_missing_patch_assets(
                            &hub_state,
                            &mut patch,
                            &known_assets,
                            &writer_tx,
                        )
                        .await;
                        let _ =
                            writer_tx.try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)));
                    }
                }
            } else {
                queue_missing_scene_assets(&hub_state, &scene_doc, &known_assets, &writer_tx);
                enqueue_scene_reliable(&writer_tx, payloads).await;
            }
        }
        Err(err) => {
            tracing::error!(device_id = %device_id, error = %err, "failed to encode initial scene");
        }
    }

    // Phase 3: Authenticated session event loop with periodic keepalive Ping and idle read deadline.
    let mut inbound_credits = CreditWindow::new(flow_config)
        .unwrap_or_else(|_| unreachable!("default FlowConfig is valid"));
    let mut dedup = EventDeduplicator::new(DEDUP_RING_CAPACITY);
    let mut active_interactions: HashMap<String, ActiveInteraction> = HashMap::new();
    let mut writer_already_exited = false;

    let ping_dur = hub_state
        .config
        .deck_ping_interval
        .max(Duration::from_millis(20));
    let idle_dur = hub_state
        .config
        .deck_idle_read_timeout
        .max(Duration::from_millis(50));
    let mut ping_interval = tokio::time::interval(ping_dur);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await; // consume immediate tick

    let idle_read_deadline = tokio::time::sleep(idle_dur);
    tokio::pin!(idle_read_deadline);

    let termination = loop {
        tokio::select! {
            biased;

            // Prioritize Hub-to-session control commands (Supersede / Scene Resync).
            ctrl = ctrl_rx.recv() => {
                match ctrl {
                    Some(SessionControl::Supersede { new_session_id, reason }) => {
                        let msg = Payload::Superseded(Superseded {
                            new_session_id,
                            reason,
                        });
                        signal_writer_nonblocking(
                            &writer_tx,
                            &writer_cancel,
                            WriterCommand::SendImmediateAndClose(msg),
                        );
                        break SessionTermination::Superseded(new_session_id);
                    }
                    Some(SessionControl::PushScene) => {
                        let doc = hub_state
                            .profile_scene_snapshot(&active_profile_id)
                            .unwrap_or_else(|| hub_state.scene_snapshot());
                        match build_scene_transfer(&doc) {
                            Ok((_hash, payloads)) => {
                                active_scene_rev = doc.revision;
                                if applied_scene_rev != Some(active_scene_rev) {
                                    applied_scene_rev = None;
                                    hub_state.set_session_applied_scene_rev(
                                        &device_id,
                                        session_id,
                                        None,
                                    );
                                }
                                queue_missing_scene_assets(
                                    &hub_state,
                                    &doc,
                                    &known_assets,
                                    &writer_tx,
                                );
                                enqueue_scene_reliable(&writer_tx, payloads).await;
                            }
                            Err(err) => {
                                tracing::error!(device_id = %device_id, error = %err, "scene push encode failed");
                            }
                        }
                    }
                    Some(SessionControl::SetProfile { profile_id }) => {
                        active_profile_id = if hub_state.has_profile(&profile_id) {
                            profile_id
                        } else {
                            DEFAULT_PROFILE_ID.to_owned()
                        };
                        let doc = hub_state
                            .profile_scene_snapshot(&active_profile_id)
                            .unwrap_or_else(|| hub_state.scene_snapshot());
                        match build_scene_transfer(&doc) {
                            Ok((_hash, payloads)) => {
                                active_scene_rev = doc.revision;
                                applied_scene_rev = None;
                                hub_state.set_session_applied_scene_rev(
                                    &device_id,
                                    session_id,
                                    None,
                                );
                                queue_missing_scene_assets(
                                    &hub_state,
                                    &doc,
                                    &known_assets,
                                    &writer_tx,
                                );
                                enqueue_scene_reliable(&writer_tx, payloads).await;
                            }
                            Err(err) => {
                                tracing::error!(
                                    device_id = %device_id,
                                    profile_id = %active_profile_id,
                                    error = %err,
                                    "profile switch scene encode failed"
                                );
                            }
                        }
                    }
                    Some(SessionControl::ResyncScene) => {
                        if let Ok(mut guard) = known_assets.lock() {
                            guard.clear();
                        }
                        let doc = hub_state
                            .profile_scene_snapshot(&active_profile_id)
                            .unwrap_or_else(|| hub_state.scene_snapshot());
                        match build_scene_transfer(&doc) {
                            Ok((_hash, payloads)) => {
                                active_scene_rev = doc.revision;
                                applied_scene_rev = None;
                                hub_state.set_session_applied_scene_rev(
                                    &device_id,
                                    session_id,
                                    None,
                                );
                                queue_missing_scene_assets(
                                    &hub_state,
                                    &doc,
                                    &known_assets,
                                    &writer_tx,
                                );
                                enqueue_scene_reliable(&writer_tx, payloads).await;
                            }
                            Err(err) => {
                                tracing::error!(device_id = %device_id, error = %err, "scene resync encode failed");
                            }
                        }
                    }
                    Some(SessionControl::SendWidgetPatch(mut patch)) => {
                        // Gate WidgetPatch on confirmed `SceneApplied` for `base_rev` so Control
                        // patches can never overtake Bulk scene chunks and trigger ResyncRequired loops.
                        if patch.base_rev == active_scene_rev
                            && applied_scene_rev == Some(patch.base_rev)
                        {
                            queue_missing_patch_assets(
                                &hub_state,
                                &mut patch,
                                &known_assets,
                                &writer_tx,
                            )
                            .await;
                            let _ = writer_tx
                                .try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)));
                        }
                    }
                    Some(SessionControl::SendToast(toast)) => {
                        let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::Toast(toast)));
                    }
                    Some(SessionControl::SendOverlayShow(overlay)) => {
                        if let Err(err) = writer_tx
                            .try_send(WriterCommand::Enqueue(Payload::OverlayShow(overlay)))
                        {
                            tracing::warn!(
                                device_id = %device_id,
                                error = %err,
                                "dropped outbound OverlayShow frame"
                            );
                        }
                    }
                    Some(SessionControl::SendOverlayDismiss(dismiss)) => {
                        if let Err(err) = writer_tx
                            .try_send(WriterCommand::Enqueue(Payload::OverlayDismiss(dismiss)))
                        {
                            tracing::warn!(
                                device_id = %device_id,
                                error = %err,
                                "dropped outbound OverlayDismiss frame"
                            );
                        }
                    }
                    Some(SessionControl::ProvisionNet { req, reply }) => {
                        if transport_kind != ActiveTransport::Usb {
                            let _ = reply.send(Err(SessionControlError::UsbRequired(
                                device_id.clone(),
                            )));
                            continue;
                        }
                        if let Err(err) = writer_tx.try_send(WriterCommand::ProvisionNet {
                            device_id: device_id.clone(),
                            req,
                            reply,
                        }) {
                            let failed_reply = match err {
                                mpsc::error::TrySendError::Full(WriterCommand::ProvisionNet {
                                    reply,
                                    ..
                                })
                                | mpsc::error::TrySendError::Closed(WriterCommand::ProvisionNet {
                                    reply,
                                    ..
                                }) => Some(reply),
                                _ => None,
                            };
                            if let Some(reply) = failed_reply {
                                let _ = reply.send(Err(SessionControlError::ChannelUnavailable(
                                    device_id.clone(),
                                )));
                            }
                        }
                    }
                    None => {
                        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                        break SessionTermination::Cancelled;
                    }
                }
            }

            // Explicitly terminate authenticated session on `release-serial` / cancel so firmware
            // leaves Connected mode immediately before the OS COM handle drops!
            () = session_cancel.cancelled() => {
                let reason = if transport_kind == ActiveTransport::Usb {
                    "serial_released"
                } else {
                    "session_cancelled"
                };
                signal_writer_nonblocking(
                    &writer_tx,
                    &writer_cancel,
                    WriterCommand::SendImmediateAndClose(Payload::Superseded(Superseded {
                        new_session_id: 0,
                        reason: Some(reason.to_owned()),
                    })),
                );
                break SessionTermination::Cancelled;
            }

            // Detect wedged/closed outbound writer immediately so held keys never stick.
            _ = &mut writer_handle => {
                writer_already_exited = true;
                tracing::info!(
                    device_id = %device_id,
                    session_id,
                    "outbound writer task exited; closing deck session"
                );
                break SessionTermination::TransportClosed;
            }

            // Tear down silent/zombie Wi-Fi or hung USB sessions promptly and release held keys.
            () = &mut idle_read_deadline => {
                tracing::warn!(
                    device_id = %device_id,
                    session_id,
                    ?transport_kind,
                    "deck session idle read deadline expired; closing zombie session"
                );
                signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                break SessionTermination::TransportClosed;
            }

            _ = ping_interval.tick() => {
                // Flush any partial inbound credit remainders losslessly so peer credit
                // windows can never stall below threshold.
                let mut writer_closed = false;
                for lane in [Lane::Control, Lane::Bulk] {
                    if let Some(grant) = inbound_credits.flush_inbound_grant(lane)
                        && ack_credit_tx
                            .send(WriterPriorityCommand::SendExempt(Payload::CreditGrant(grant)))
                            .await
                            .is_err()
                    {
                        writer_closed = true;
                        break;
                    }
                }
                if writer_closed
                    || ack_credit_tx
                        .send(WriterPriorityCommand::SendExempt(Payload::Ping(PingPong {
                            ts_ms: utc_now_ms(),
                        })))
                        .await
                        .is_err()
                {
                    break SessionTermination::TransportClosed;
                }
            }

            frame = framed_read.next_frame() => {
                match frame {
                    Some(Ok(cbor_bytes)) => {
                        match decode_envelope(&cbor_bytes) {
                            Ok(env) => {
                                // If the deck dropped back to Discovery ("Waiting for Hub...") or
                                // rebooted and is probing with `Hello`, NEVER keep a zombie session
                                // alive by resetting idle_read_deadline — tear down immediately so
                                // the transport supervisor re-handshakes cleanly in <1 s!
                                if let Payload::Hello(ref hello) = env.payload {
                                    tracing::warn!(
                                        device_id = %device_id,
                                        session_id,
                                        hello_device_id = %hello.device_id,
                                        hello_boot_id = hello.boot_id,
                                        "received mid-session Hello (device returned to Discovery); closing stale session for immediate reconnect"
                                    );
                                    signal_writer_nonblocking(
                                        &writer_tx,
                                        &writer_cancel,
                                        WriterCommand::Shutdown,
                                    );
                                    break SessionTermination::TransportClosed;
                                }
                                idle_read_deadline
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + idle_dur);
                                last_rx_seq.store(env.seq, Ordering::Release);
                                if let Some(grant) = inbound_credits.on_inbound_msg(env.msg_type()) {
                                    let _ = ack_credit_tx
                                        .send(WriterPriorityCommand::SendExempt(Payload::CreditGrant(grant)))
                                        .await;
                                }
                                handle_inbound_envelope(
                                    &hub_state,
                                    &device_id,
                                    session_id,
                                    &active_profile_id,
                                    env,
                                    &writer_tx,
                                    &ack_credit_tx,
                                    &known_assets,
                                    &mut active_scene_rev,
                                    &mut applied_scene_rev,
                                    &mut dedup,
                                    &mut active_interactions,
                                ).await;
                            }
                            Err(err) => {
                                hub_state.update_device_status(&device_id, |st| {
                                    st.protocol_errors = st.protocol_errors.saturating_add(1);
                                });
                                tracing::warn!(
                                    device_id = %device_id,
                                    session_id,
                                    error = %err,
                                    "malformed CBOR envelope dropped"
                                );
                                let proto_err = Payload::Error(ProtoError {
                                    code: ProtoErrorCode::BadFrame,
                                    ref_seq: None,
                                    message: Some("invalid CBOR envelope".to_owned()),
                                });
                                let _ = writer_tx.try_send(WriterCommand::Enqueue(proto_err));
                            }
                        }
                    }
                    Some(Err(FrameError::Io(io_err))) => {
                        tracing::info!(
                            device_id = %device_id,
                            session_id,
                            error = %io_err,
                            "deck transport I/O closed"
                        );
                        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                        break SessionTermination::TransportClosed;
                    }
                    Some(Err(frame_err)) => {
                        hub_state.update_device_status(&device_id, |st| {
                            st.framing_errors = st.framing_errors.saturating_add(1);
                        });
                        tracing::warn!(
                            device_id = %device_id,
                            session_id,
                            error = %frame_err,
                            "USB COBS/CRC framing error; resyncing"
                        );
                    }
                    None => {
                        tracing::info!(
                            device_id = %device_id,
                            session_id,
                            "deck transport EOF (cable disconnected)"
                        );
                        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                        break SessionTermination::TransportClosed;
                    }
                }
            }
        }
    };

    // Phase 4: Unconditional stuck-key release BEFORE waiting for writer drain!
    let held_leases: Vec<(ActionContext, Uuid)> = active_interactions
        .drain()
        .filter_map(|(_, interaction)| interaction.lease_id.map(|id| (interaction.ctx, id)))
        .collect();
    let released_keys = hub_state
        .targets
        .release_leases_concurrently(held_leases)
        .await;

    hub_state.unregister_active_session(&device_id, session_id);

    // Drop ReadHalf and channel senders, drain/abort writer so WriteHalf drops, THEN drop usb_guard.
    drop(framed_read);
    drop(writer_tx);
    drop(ack_credit_tx);
    if !writer_already_exited {
        let drain_timeout = match termination {
            SessionTermination::Cancelled => CANCEL_WRITER_DRAIN_TIMEOUT,
            _ => WRITER_DRAIN_TIMEOUT,
        };
        await_writer_drain_timeout(writer_handle, &writer_cancel, drain_timeout).await;
    }
    drop(usb_guard);

    Ok(match termination {
        SessionTermination::TransportClosed => SessionOutcome::TransportClosed {
            device_id,
            session_id,
            released_keys,
        },
        SessionTermination::Superseded(new_session_id) => SessionOutcome::Superseded {
            device_id,
            session_id,
            new_session_id,
            released_keys,
        },
        SessionTermination::Cancelled => SessionOutcome::Cancelled {
            device_id,
            session_id,
            released_keys,
        },
    })
}

enum SessionTermination {
    TransportClosed,
    Superseded(u64),
    Cancelled,
}

struct AuthenticatedHandshake {
    hello: Hello,
    negotiated_caps: u64,
}

/// Perform the replay-resistant 2-round mutual HMAC-SHA256 transcript handshake:
/// `Hello -> AuthChallenge -> AuthResponse`.
#[allow(clippy::too_many_lines)]
async fn perform_two_round_handshake<R>(
    hub_state: &HubState,
    session_id: u64,
    framed_read: &mut R,
    writer_tx: &mpsc::Sender<WriterCommand>,
    writer_cancel: &CancellationToken,
    cancel: &CancellationToken,
    last_rx_seq: &AtomicU64,
) -> Result<AuthenticatedHandshake, SessionError>
where
    R: FrameReader,
{
    let deadline = tokio::time::Instant::now() + DEFAULT_HANDSHAKE_TIMEOUT;

    // Round 1: Read `Hello`.
    let hello = match read_handshake_envelope(framed_read, deadline, cancel, last_rx_seq).await? {
        Payload::Hello(h) => h,
        other => {
            return Err(SessionError::HandshakeFailed(format!(
                "expected Hello as first frame, got {:?}",
                other.msg_type()
            )));
        }
    };

    if hello.protocol_version != PROTOCOL_VERSION {
        tracing::warn!(
            device_id = %hello.device_id,
            version = hello.protocol_version,
            "rejecting Hello: unsupported protocol version"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    }

    let Some(device_nonce) = hello.auth_nonce.filter(|n| *n != [0u8; 32]) else {
        tracing::warn!(
            device_id = %hello.device_id,
            "rejecting Hello: missing or all-zero device auth_nonce"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    };

    let Some(paired) = hub_state.find_paired_device(&hello.device_id) else {
        tracing::warn!(
            device_id = %hello.device_id,
            "rejecting Hello: unknown or unpaired device"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    };

    // Round 2: Send Hub `AuthChallenge` with fresh OsRng `hub_nonce` and transcript MAC.
    let hub_nonce = generate_nonzero_nonce();
    let negotiated_caps = hello.capabilities & HUB_SUPPORTED_CAPS;
    let transcript = HandshakeTranscript {
        protocol_version: PROTOCOL_VERSION,
        device_id: &hello.device_id,
        hub_id: &hub_state.config.hub_id,
        boot_id: hello.boot_id,
        session_id,
        device_caps: hello.capabilities as u32,
        negotiated_caps: negotiated_caps as u32,
        device_nonce: &device_nonce,
        hub_nonce: &hub_nonce,
    };

    let Ok(hub_mac) = compute_transcript_mac(&paired.psk, DOMAIN_HUB_TRANSCRIPT, &transcript)
    else {
        tracing::error!(device_id = %hello.device_id, "failed to compute hub transcript MAC");
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    };

    let challenge = Payload::AuthChallenge(AuthChallenge {
        protocol_version: PROTOCOL_VERSION,
        hub_id: hub_state.config.hub_id.clone(),
        session_id,
        negotiated_caps,
        hub_nonce,
        hub_mac,
    });
    if writer_tx
        .try_send(WriterCommand::Enqueue(challenge))
        .is_err()
    {
        return Err(SessionError::HandshakeFailed(
            "outbound writer closed during AuthChallenge".to_owned(),
        ));
    }

    // Round 3: Wait for `AuthResponse` and verify `session_id` + device transcript MAC.
    let response = match read_handshake_envelope(framed_read, deadline, cancel, last_rx_seq).await?
    {
        Payload::AuthResponse(resp) => resp,
        other => {
            tracing::warn!(
                device_id = %hello.device_id,
                got = ?other.msg_type(),
                "rejecting handshake: expected AuthResponse"
            );
            send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
            return Err(SessionError::AuthRejected(
                UNIFORM_AUTH_REJECT_REASON.to_owned(),
            ));
        }
    };

    if let Err(reason) = verify_auth_response(&paired.psk, session_id, &transcript, &response) {
        tracing::warn!(
            device_id = %hello.device_id,
            session_id,
            reason,
            "rejecting AuthResponse"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    }

    Ok(AuthenticatedHandshake {
        hello,
        negotiated_caps,
    })
}

fn verify_auth_response(
    psk: &openplaten_protocol::Psk,
    expected_session_id: u64,
    transcript: &HandshakeTranscript<'_>,
    response: &AuthResponse,
) -> Result<(), &'static str> {
    if response.session_id != expected_session_id {
        return Err("AuthResponse session_id mismatch");
    }
    verify_transcript_mac(
        psk,
        DOMAIN_DEVICE_TRANSCRIPT,
        transcript,
        &response.device_mac,
    )
    .map_err(|_| "AuthResponse transcript MAC mismatch")
}

fn send_uniform_auth_reject(
    hub_state: &HubState,
    writer_tx: &mpsc::Sender<WriterCommand>,
    writer_cancel: &CancellationToken,
) {
    let reject_ack = Payload::HelloAck(HelloAck {
        protocol_version: PROTOCOL_VERSION,
        session_id: 0,
        negotiated_caps: 0,
        authenticated: false,
        initial_control_credits: 0,
        initial_bulk_credits: 0,
        utc_epoch_secs: utc_now_secs(),
        posix_tz: hub_state.config.posix_tz.clone(),
        auth_mac: None,
        reject_reason: Some(UNIFORM_AUTH_REJECT_REASON.to_owned()),
    });
    signal_writer_nonblocking(
        writer_tx,
        writer_cancel,
        WriterCommand::SendImmediateAndClose(reject_ack),
    );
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

/// Recoverable COBS+CRC16 stream reader wrapping [`UsbCobsCodec`].
///
/// Unlike `tokio_util::codec::FramedRead`, which permanently fuses to `None` after the first
/// `Decoder::decode` error, [`CobsFrameReader`] returns framing/CRC errors to the caller and
/// continues decoding subsequent valid frames after the `0x00` delimiter (essential for
/// tolerating ESP32 ROM boot text and transient serial noise).
struct CobsFrameReader<R> {
    reader: R,
    buf: BytesMut,
    codec: UsbCobsCodec,
    eof: bool,
}

impl<R: AsyncRead + Unpin> CobsFrameReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: BytesMut::with_capacity(MAX_WIRE_USB_FRAME),
            codec: UsbCobsCodec::new(),
            eof: false,
        }
    }

    async fn next_frame(&mut self) -> Option<Result<Bytes, FrameError>> {
        loop {
            if self.eof {
                return None;
            }

            match self.codec.decode(&mut self.buf) {
                Ok(Some(frame)) => return Some(Ok(frame)),
                Ok(None) => {}
                Err(err) => return Some(Err(err)),
            }

            match self.reader.read_buf(&mut self.buf).await {
                Ok(0) => {
                    self.eof = true;
                    match self.codec.decode_eof(&mut self.buf) {
                        Ok(Some(frame)) => return Some(Ok(frame)),
                        Ok(None) => return None,
                        Err(err) => return Some(Err(err)),
                    }
                }
                Ok(_) => {}
                Err(io_err) => {
                    self.eof = true;
                    return Some(Err(FrameError::Io(io_err)));
                }
            }
        }
    }
}

impl<R: AsyncRead + Unpin + Send + 'static> FrameReader for CobsFrameReader<R> {
    fn next_frame(&mut self) -> FrameReadFuture<'_> {
        Box::pin(Self::next_frame(self))
    }
}

struct CobsFrameWriter<W>(FramedWrite<W, UsbCobsCodec>);

impl<W: AsyncWrite + Unpin + Send + 'static> FrameWriter for CobsFrameWriter<W> {
    fn send_frame(
        &mut self,
        cbor: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), FrameError>> + Send + '_>> {
        Box::pin(async move { self.0.send(cbor).await })
    }

    fn flush_writer(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = <FramedWrite<W, UsbCobsCodec> as SinkExt<Bytes>>::flush(&mut self.0).await;
        })
    }
}

async fn read_handshake_envelope<R>(
    framed_read: &mut R,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    last_rx_seq: &AtomicU64,
) -> Result<Payload, SessionError>
where
    R: FrameReader,
{
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(SessionError::HandshakeFailed("session cancelled during handshake".to_owned()));
            }
            () = &mut sleep => {
                return Err(SessionError::HandshakeFailed("timed out during handshake".to_owned()));
            }
            frame = framed_read.next_frame() => {
                match frame {
                    Some(Ok(bytes)) => {
                        match decode_envelope(&bytes) {
                            Ok(env) => {
                                last_rx_seq.store(env.seq, Ordering::Release);
                                return Ok(env.payload);
                            }
                            Err(err) => {
                                tracing::debug!(error = %err, "ignoring malformed CBOR during handshake");
                            }
                        }
                    }
                    Some(Err(FrameError::Io(io_err))) => {
                        return Err(SessionError::Io(io_err));
                    }
                    Some(Err(frame_err)) => {
                        tracing::debug!(error = %frame_err, "ignoring handshake framing noise");
                    }
                    None => {
                        return Err(SessionError::HandshakeFailed("EOF during handshake".to_owned()));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn handle_inbound_envelope(
    hub_state: &Arc<HubState>,
    device_id: &str,
    session_id: u64,
    active_profile_id: &str,
    env: Envelope,
    writer_tx: &mpsc::Sender<WriterCommand>,
    ack_credit_tx: &mpsc::Sender<WriterPriorityCommand>,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
    active_scene_rev: &mut u64,
    applied_scene_rev: &mut Option<u64>,
    dedup: &mut EventDeduplicator,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
) {
    let env_seq = env.seq;
    let env_ack = env.ack;
    match env.payload {
        Payload::Ping(ping) => {
            let _ = ack_credit_tx
                .send(WriterPriorityCommand::SendExempt(Payload::Pong(ping)))
                .await;
        }
        Payload::Pong(_) => {}
        Payload::CreditGrant(grant) => {
            let _ = ack_credit_tx
                .send(WriterPriorityCommand::PeerCreditGrant(grant))
                .await;
        }
        Payload::AssetAck(ack) => {
            let _ = ack_credit_tx
                .send(WriterPriorityCommand::AssetAck {
                    ack_seq: env_ack,
                    ack,
                })
                .await;
        }
        Payload::ProvisionNetAck(ack) => {
            let _ = ack_credit_tx
                .send(WriterPriorityCommand::ProvisionNetAck {
                    ack_seq: env_ack,
                    ack,
                })
                .await;
        }
        Payload::Telemetry(telemetry) => {
            hub_state.update_device_status(device_id, |st| {
                st.latest_telemetry = Some(telemetry.clone());
            });
            if *applied_scene_rev == Some(*active_scene_rev) {
                let scene = hub_state
                    .profile_scene_snapshot(active_profile_id)
                    .unwrap_or_else(|| hub_state.scene_snapshot());
                if scene.revision == *active_scene_rev {
                    let deltas = build_per_deck_telemetry_deltas(&scene, &telemetry);
                    if !deltas.is_empty() {
                        send_direct_session_deltas(
                            hub_state,
                            &scene,
                            *active_scene_rev,
                            deltas,
                            writer_tx,
                        );
                    }
                }
            }
        }
        Payload::SceneApplied(applied) => {
            if applied.ok {
                *applied_scene_rev = Some(applied.rev);
                hub_state.set_session_applied_scene_rev(device_id, session_id, Some(applied.rev));
                hub_state.update_device_status(device_id, |st| {
                    st.applied_scene_rev = Some(applied.rev);
                });
                let scene = hub_state
                    .profile_scene_snapshot(active_profile_id)
                    .unwrap_or_else(|| hub_state.scene_snapshot());
                if applied.rev == scene.revision {
                    let power_deltas = hub_state.device_display_power(device_id).to_widget_deltas();
                    send_direct_session_deltas(
                        hub_state,
                        &scene,
                        applied.rev,
                        power_deltas,
                        writer_tx,
                    );
                    let mut live_deltas = hub_state.build_initial_live_deltas_for_scene(&scene);
                    if !live_deltas.is_empty() {
                        for d in &mut live_deltas {
                            if d.active.is_some() {
                                hub_state.apply_declarative_active_styles(&scene, d);
                            }
                        }
                        for chunk in split_widget_deltas_by_frame_budget(applied.rev, live_deltas) {
                            let patch_seq = hub_state.next_patch_seq.fetch_add(1, Ordering::AcqRel);
                            let mut patch = WidgetPatch {
                                base_rev: applied.rev,
                                patch_seq,
                                deltas: chunk,
                                active_tab_id: None,
                            };
                            queue_missing_patch_assets(
                                hub_state,
                                &mut patch,
                                known_assets,
                                writer_tx,
                            )
                            .await;
                            let _ = writer_tx
                                .try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)));
                        }
                    }
                }
                tracing::info!(
                    device_id,
                    session_id,
                    profile = active_profile_id,
                    rev = applied.rev,
                    "device applied scene"
                );
            } else {
                tracing::warn!(
                    device_id,
                    session_id,
                    rev = applied.rev,
                    err = ?applied.err,
                    "device rejected scene commit"
                );
            }
        }
        Payload::ResyncRequired(req) => {
            tracing::info!(
                device_id,
                session_id,
                profile = active_profile_id,
                device_rev = req.cur_rev,
                "device requested scene resync"
            );
            if let Ok(mut guard) = known_assets.lock() {
                guard.clear();
            }
            let doc = hub_state
                .profile_scene_snapshot(active_profile_id)
                .unwrap_or_else(|| hub_state.scene_snapshot());
            if let Ok((_hash, payloads)) = build_scene_transfer(&doc) {
                *active_scene_rev = doc.revision;
                *applied_scene_rev = None;
                hub_state.set_session_applied_scene_rev(device_id, session_id, None);
                queue_missing_scene_assets(hub_state, &doc, known_assets, writer_tx);
                enqueue_scene_reliable(writer_tx, payloads).await;
            }
        }
        Payload::ReleaseAll(rel) => {
            let held: Vec<(ActionContext, Uuid)> = active_interactions
                .drain()
                .filter_map(|(_, interaction)| interaction.lease_id.map(|id| (interaction.ctx, id)))
                .collect();
            let count = if held.is_empty() && rel.reason == ReleaseReason::User {
                hub_state.targets.release_all_targets().await
            } else {
                hub_state.targets.release_leases_concurrently(held).await
            };
            tracing::info!(
                device_id,
                session_id,
                reason = ?rel.reason,
                released_keys = count,
                "processed ReleaseAll"
            );
        }
        Payload::InputEvent(event) => {
            handle_input_event(
                hub_state,
                device_id,
                session_id,
                active_profile_id,
                env_seq,
                event,
                *applied_scene_rev,
                writer_tx,
                dedup,
                active_interactions,
            )
            .await;
        }
        Payload::OverlaySelect(sel) => {
            if !hub_state.is_session_current(device_id, session_id) {
                tracing::debug!(
                    device_id,
                    session_id,
                    overlay_id = %sel.overlay_id,
                    "dropping overlay_select from displaced deck session"
                );
                return;
            }
            tracing::info!(
                device_id,
                session_id,
                overlay_id = %sel.overlay_id,
                item_id = %sel.item_id,
                index = sel.index,
                "received overlay selection"
            );
            if sel.overlay_id == MEDIA_SOURCE_OVERLAY_ID {
                let selected = (sel.item_id != MEDIA_SOURCE_AUTO_ITEM_ID).then_some(sel.item_id);
                let rev = applied_scene_rev.unwrap_or_else(|| {
                    hub_state
                        .profile_scene_snapshot(active_profile_id)
                        .map_or_else(|| hub_state.scene_snapshot().revision, |s| s.revision)
                });
                apply_media_source_selection(hub_state, device_id, rev, selected).await;
                return;
            }
            hub_state.dispatch_lua_overlay_select(
                device_id,
                sel.overlay_id,
                sel.item_id,
                sel.index,
            );
        }
        Payload::Error(proto_err) => {
            tracing::warn!(
                device_id,
                session_id,
                code = ?proto_err.code,
                msg = ?proto_err.message,
                "device reported protocol error"
            );
        }
        other => {
            tracing::debug!(
                device_id,
                session_id,
                msg_type = ?other.msg_type(),
                "ignoring unsupported inbound message type in Phase 1B"
            );
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn handle_input_event(
    hub_state: &Arc<HubState>,
    device_id: &str,
    session_id: u64,
    active_profile_id: &str,
    env_seq: u64,
    event: InputEvent,
    applied_scene_rev: Option<u64>,
    writer_tx: &mpsc::Sender<WriterCommand>,
    dedup: &mut EventDeduplicator,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
) {
    if dedup.is_duplicate_or_record(event.event_id, event.kind) {
        hub_state.update_device_status(device_id, |st| {
            st.events_deduplicated = st.events_deduplicated.saturating_add(1);
        });
        tracing::debug!(
            device_id,
            session_id,
            event_id = event.event_id,
            kind = ?event.kind,
            "deduplicated repeated input event"
        );
        return;
    }

    // Ownership fence: a displaced session MUST NEVER dispatch new holds or actions after
    // a newer authoritative session has registered (keep `Release` exempt for stuck-key safety).
    if event.kind != InputKind::Release && !hub_state.is_session_current(device_id, session_id) {
        tracing::debug!(
            device_id,
            session_id,
            widget_id = %event.widget_id,
            "dropping input event from displaced deck session"
        );
        return;
    }

    // Cheap Arc clone (zero allocation) of this device's assigned profile scene.
    let scene = hub_state
        .profile_scene_snapshot(active_profile_id)
        .unwrap_or_else(|| hub_state.scene_snapshot());

    // Validate scene_revision for new interactions; keep `Release` exempt so active holds
    // always release cleanly across a scene swap!
    if matches!(
        event.kind,
        InputKind::Press
            | InputKind::ShortClick
            | InputKind::LongPress
            | InputKind::SliderMove
            | InputKind::SliderEnd
            | InputKind::TargetSelect
    ) && event.scene_revision != scene.revision
    {
        tracing::warn!(
            device_id,
            session_id,
            event_rev = event.scene_revision,
            expected_rev = scene.revision,
            widget_id = %event.widget_id,
            "rejecting input event with stale scene_revision"
        );
        let msg = truncate_utf8(
            format!(
                "stale scene revision {} (expected {})",
                event.scene_revision, scene.revision
            ),
            openplaten_protocol::MAX_MESSAGE_LEN,
        );
        let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::Error(ProtoError {
            code: ProtoErrorCode::StaleRev,
            ref_seq: Some(env_seq),
            message: Some(msg),
        })));
        return;
    }

    hub_state.update_device_status(device_id, |st| {
        st.events_processed = st.events_processed.saturating_add(1);
    });

    let started = Instant::now();
    let action = scene.action_for(&event.widget_id);

    match event.kind {
        InputKind::Press => {
            if let Some(action) = action {
                handle_press_action(
                    hub_state,
                    device_id,
                    env_seq,
                    &event,
                    &scene,
                    applied_scene_rev,
                    action,
                    writer_tx,
                    active_interactions,
                    started,
                )
                .await;
            }
            dispatch_lua_widget_event(hub_state, device_id, &event);
        }
        InputKind::Release => {
            if let Some(interaction) = active_interactions.remove(&event.widget_id)
                && let Some(lease_id) = interaction.lease_id
            {
                let cmd = AgentCommand::KeyRelease { lease_id };
                match hub_state.targets.dispatch(&interaction.ctx, cmd).await {
                    Ok(_) => record_latency(hub_state, device_id, started),
                    Err(err) => report_agent_error(writer_tx, env_seq, &event, &err),
                }
            }
        }
        InputKind::SliderMove | InputKind::SliderEnd => {
            if let Some(ButtonAction::VolumeSlider { target }) = action {
                handle_slider_action(
                    hub_state,
                    device_id,
                    env_seq,
                    &event,
                    target,
                    writer_tx,
                    active_interactions,
                    started,
                )
                .await;
            }
            dispatch_lua_widget_event(hub_state, device_id, &event);
        }
        InputKind::TargetSelect => match action {
            Some(ButtonAction::SwitchTarget { target_id }) => {
                if let Ok(active_id) = hub_state.targets.set_active_target(target_id) {
                    hub_state.notify_active_target_changed();
                    let _ = hub_state.sync_target_bound_tab(&active_id);
                }
            }
            Some(ButtonAction::CycleTarget) => {
                if let Some(active_id) = hub_state.targets.cycle_active_target() {
                    hub_state.notify_active_target_changed();
                    let _ = hub_state.sync_target_bound_tab(&active_id);
                }
            }
            _ => {}
        },
        InputKind::ShortClick => {
            tracing::debug!(
                device_id,
                session_id,
                widget_id = %event.widget_id,
                "received short_click input event"
            );
            dispatch_lua_widget_event(hub_state, device_id, &event);
        }
        InputKind::LongPress => {
            tracing::debug!(
                device_id,
                session_id,
                widget_id = %event.widget_id,
                "received long_press input event"
            );
            dispatch_lua_widget_event(hub_state, device_id, &event);
        }
        InputKind::Swipe | InputKind::TabSelect => {
            tracing::debug!(
                device_id,
                session_id,
                widget_id = %event.widget_id,
                kind = ?event.kind,
                "received auxiliary input event"
            );
        }
    }
}

const fn input_kind_name(kind: InputKind) -> &'static str {
    match kind {
        InputKind::Press => "press",
        InputKind::Release => "release",
        InputKind::LongPress => "long_press",
        InputKind::ShortClick => "short_click",
        InputKind::SliderMove => "slider_move",
        InputKind::SliderEnd => "slider_end",
        InputKind::Swipe => "swipe",
        InputKind::TabSelect => "tab_select",
        InputKind::TargetSelect => "target_select",
    }
}

fn dispatch_lua_widget_event(hub_state: &HubState, device_id: &str, event: &InputEvent) {
    let Some(dispatch) = hub_state.lua_dispatch_snapshot() else {
        return;
    };
    let Some(script_ids) = dispatch.handlers.get(&event.widget_id) else {
        return;
    };
    let deadline = Some(SystemTime::now() + DEFAULT_ACTION_DEADLINE);
    let (active_target_id, target_session) = hub_state
        .targets
        .resolve_action_context(device_id, event.scene_revision, None, deadline)
        .map_or_else(
            |_| (String::new(), 0),
            |ctx| (ctx.target_id, ctx.target_session),
        );
    let deadline_unix_ms = Some(
        utc_now_ms()
            .saturating_add(u64::try_from(DEFAULT_ACTION_DEADLINE.as_millis()).unwrap_or(5_000)),
    );
    let kind_name = input_kind_name(event.kind);
    let meta = InteractionMeta {
        deck_id: device_id.to_owned(),
        interaction_id: Uuid::new_v4(),
        scene_revision: event.scene_revision,
        active_target_id,
        target_session,
        widget_id: Some(event.widget_id.clone()),
        event_kind: Some(kind_name.to_owned()),
        deadline_unix_ms,
    };
    let args = serde_json::json!({
        "widget_id": event.widget_id,
        "event_id": event.event_id,
        "kind": kind_name,
        "value": event.value,
    });
    for script_id in script_ids {
        let sup = Arc::clone(&dispatch.supervisor);
        let lua_cancel = dispatch.cancel.clone();
        let sid = script_id.clone();
        let handler = event.widget_id.clone();
        let meta_clone = meta.clone();
        let args_clone = args.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = lua_cancel.cancelled() => {}
                res = sup.invoke_widget_event(sid.clone(), handler.clone(), meta_clone, args_clone) => {
                    if let Err(err) = res {
                        tracing::debug!(
                            script_id = %sid,
                            handler = %handler,
                            error = %err,
                            "Lua widget handler invocation failed"
                        );
                    }
                }
            }
        });
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn handle_press_action(
    hub_state: &Arc<HubState>,
    device_id: &str,
    env_seq: u64,
    event: &InputEvent,
    scene: &SceneDocument,
    applied_scene_rev: Option<u64>,
    action: &ButtonAction,
    writer_tx: &mpsc::Sender<WriterCommand>,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
    started: Instant,
) {
    match action {
        ButtonAction::HoldKey { keys, mods, ttl_ms } => {
            let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
            let ctx = match hub_state.targets.resolve_action_context(
                device_id,
                event.scene_revision,
                None,
                Some(deadline),
            ) {
                Ok(c) => c,
                Err(err) => {
                    report_agent_error(writer_tx, env_seq, event, &err);
                    return;
                }
            };
            let lease_id = Uuid::new_v4();
            if let Some(old) = active_interactions.insert(
                event.widget_id.clone(),
                ActiveInteraction {
                    ctx: ctx.clone(),
                    lease_id: Some(lease_id),
                    last_activity: Instant::now(),
                },
            ) && let Some(old_lease_id) = old.lease_id
            {
                let _ = hub_state
                    .targets
                    .dispatch(
                        &old.ctx,
                        AgentCommand::KeyRelease {
                            lease_id: old_lease_id,
                        },
                    )
                    .await;
            }
            let cmd = AgentCommand::KeyHold {
                lease_id,
                keys: keys.clone(),
                mods: mods.clone(),
                ttl_ms: *ttl_ms,
            };
            match hub_state.targets.dispatch(&ctx, cmd).await {
                Ok(_) => record_latency(hub_state, device_id, started),
                Err(err) => {
                    active_interactions.remove(&event.widget_id);
                    report_agent_error(writer_tx, env_seq, event, &err);
                }
            }
        }
        ButtonAction::Agent(cmd) => {
            let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
            let ctx = match hub_state.targets.resolve_action_context(
                device_id,
                event.scene_revision,
                None,
                Some(deadline),
            ) {
                Ok(c) => c,
                Err(err) => {
                    report_agent_error(writer_tx, env_seq, event, &err);
                    return;
                }
            };
            let (prepared_cmd, lease_id) = attach_fresh_lease_if_hold(cmd.clone());
            if lease_id.is_some()
                && let Some(old) = active_interactions.insert(
                    event.widget_id.clone(),
                    ActiveInteraction {
                        ctx: ctx.clone(),
                        lease_id,
                        last_activity: Instant::now(),
                    },
                )
                && let Some(old_lease_id) = old.lease_id
            {
                let _ = hub_state
                    .targets
                    .dispatch(
                        &old.ctx,
                        AgentCommand::KeyRelease {
                            lease_id: old_lease_id,
                        },
                    )
                    .await;
            }
            match hub_state.targets.dispatch(&ctx, prepared_cmd).await {
                Ok(_) => record_latency(hub_state, device_id, started),
                Err(err) => {
                    if lease_id.is_some() {
                        active_interactions.remove(&event.widget_id);
                    }
                    report_agent_error(writer_tx, env_seq, event, &err);
                }
            }
        }
        ButtonAction::SwitchTarget { target_id } => {
            match hub_state.targets.set_active_target(target_id) {
                Ok(active_id) => {
                    hub_state.notify_active_target_changed();
                    let _ = hub_state.sync_target_bound_tab(&active_id);
                }
                Err(err) => {
                    tracing::warn!(target_id, error = %err, "switch target failed");
                }
            }
        }
        ButtonAction::CycleTarget => {
            if let Some(active_id) = hub_state.targets.cycle_active_target() {
                hub_state.notify_active_target_changed();
                let _ = hub_state.sync_target_bound_tab(&active_id);
            }
        }
        ButtonAction::SelectMediaSource => {
            let (selected, sessions) = hub_state.media_sessions_snapshot();
            let overlay = build_media_source_overlay(selected.as_deref(), &sessions);
            match hub_state.send_overlay_show_to_device(device_id, overlay) {
                Ok(()) => record_latency(hub_state, device_id, started),
                Err(SessionControlError::Unsupported(_)) => {
                    let next = next_media_source_id(selected.as_deref(), &sessions);
                    apply_media_source_selection(hub_state, device_id, event.scene_revision, next)
                        .await;
                    record_latency(hub_state, device_id, started);
                }
                Err(err) => {
                    tracing::debug!(
                        device_id,
                        error = %err,
                        "failed presenting media source picker overlay"
                    );
                }
            }
        }
        ButtonAction::SwitchTab { tab_id } => {
            if !scene.has_tab(tab_id) {
                tracing::warn!(
                    device_id,
                    tab_id,
                    "ignoring SwitchTab action for unknown tab_id"
                );
                return;
            }
            let base_rev = applied_scene_rev.unwrap_or(event.scene_revision);
            let patch_seq = hub_state.next_patch_seq.fetch_add(1, Ordering::AcqRel);
            let patch = WidgetPatch {
                base_rev,
                patch_seq,
                deltas: Vec::new(),
                active_tab_id: Some(tab_id.clone()),
            };
            let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)));
            record_latency(hub_state, device_id, started);
        }
        ButtonAction::VolumeSlider { .. } => {}
    }
}

async fn apply_media_source_selection(
    hub_state: &Arc<HubState>,
    device_id: &str,
    scene_revision: u64,
    source_id: Option<String>,
) {
    let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
    let ctx = match hub_state.targets.resolve_action_context(
        device_id,
        scene_revision,
        None,
        Some(deadline),
    ) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(device_id, error = %err, "failed resolving target for media source switch");
            let _ = hub_state.send_toast_to_device(device_id, "Media switch failed", 1800);
            return;
        }
    };

    let cmd = AgentCommand::SelectMediaSource {
        source_id: source_id.clone(),
    };
    match hub_state.targets.dispatch(&ctx, cmd).await {
        Ok(_) => {
            let (_, sessions) = hub_state.media_sessions_snapshot();
            let toast_label = match source_id.as_deref() {
                None => "Auto".to_owned(),
                Some(sel) => sessions
                    .iter()
                    .find(|s| s.source_id == sel)
                    .map_or_else(|| sel.to_owned(), |s| s.app_name.clone()),
            };
            hub_state.set_selected_media_source(source_id.as_deref());
            hub_state.notify_media_refresh();
            let _ =
                hub_state.send_toast_to_device(device_id, format!("Media: {toast_label}"), 1800);
        }
        Err(err) => {
            tracing::warn!(device_id, error = %err, "SelectMediaSource command failed");
            let _ = hub_state.send_toast_to_device(device_id, "Media switch failed", 1800);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_slider_action(
    hub_state: &HubState,
    device_id: &str,
    env_seq: u64,
    event: &InputEvent,
    target: &openplaten_agent::VolumeTarget,
    writer_tx: &mpsc::Sender<WriterCommand>,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
    started: Instant,
) {
    let now = Instant::now();
    let fresh_deadline = Some(SystemTime::now() + DEFAULT_ACTION_DEADLINE);

    let ctx = if event.kind == InputKind::SliderEnd {
        if let Some(existing) = active_interactions.remove(&event.widget_id) {
            if existing.last_activity.elapsed() <= SLIDER_IDLE_TIMEOUT {
                refresh_ctx_deadline(&existing.ctx, fresh_deadline)
            } else {
                match hub_state.targets.resolve_action_context(
                    device_id,
                    event.scene_revision,
                    None,
                    fresh_deadline,
                ) {
                    Ok(c) => c,
                    Err(err) => {
                        report_agent_error(writer_tx, env_seq, event, &err);
                        return;
                    }
                }
            }
        } else {
            match hub_state.targets.resolve_action_context(
                device_id,
                event.scene_revision,
                None,
                fresh_deadline,
            ) {
                Ok(c) => c,
                Err(err) => {
                    report_agent_error(writer_tx, env_seq, event, &err);
                    return;
                }
            }
        }
    } else if let Some(existing) = active_interactions.get_mut(&event.widget_id)
        && existing.last_activity.elapsed() <= SLIDER_IDLE_TIMEOUT
    {
        existing.last_activity = now;
        refresh_ctx_deadline(&existing.ctx, fresh_deadline)
    } else {
        match hub_state.targets.resolve_action_context(
            device_id,
            event.scene_revision,
            None,
            fresh_deadline,
        ) {
            Ok(c) => {
                active_interactions.insert(
                    event.widget_id.clone(),
                    ActiveInteraction {
                        ctx: c.clone(),
                        lease_id: None,
                        last_activity: now,
                    },
                );
                c
            }
            Err(err) => {
                report_agent_error(writer_tx, env_seq, event, &err);
                return;
            }
        }
    };

    let raw = event.value.unwrap_or(0);
    let clamped = raw.clamp(0, i32::from(MAX_VOLUME_LEVEL)) as u16;
    if *target == openplaten_agent::VolumeTarget::Master {
        hub_state.record_master_volume_drag();
    }
    let cmd = AgentCommand::VolumeSet {
        target: target.clone(),
        level_0_to_1000: clamped,
    };
    match hub_state.targets.dispatch(&ctx, cmd).await {
        Ok(_) => record_latency(hub_state, device_id, started),
        Err(err) => report_agent_error(writer_tx, env_seq, event, &err),
    }
}

fn refresh_ctx_deadline(ctx: &ActionContext, deadline: Option<SystemTime>) -> ActionContext {
    ActionContext {
        deck_id: ctx.deck_id.clone(),
        interaction_id: ctx.interaction_id,
        scene_revision: ctx.scene_revision,
        target_id: ctx.target_id.clone(),
        target_session: ctx.target_session,
        deadline,
    }
}

fn attach_fresh_lease_if_hold(cmd: AgentCommand) -> (AgentCommand, Option<Uuid>) {
    match cmd {
        AgentCommand::KeyHold {
            keys, mods, ttl_ms, ..
        } => {
            let lease_id = Uuid::new_v4();
            (
                AgentCommand::KeyHold {
                    lease_id,
                    keys,
                    mods,
                    ttl_ms,
                },
                Some(lease_id),
            )
        }
        AgentCommand::Hotkey {
            physical_or_logical,
            mods,
            press_or_tap: HotkeyMode::Press { ttl_ms, .. },
        } => {
            let lease_id = Uuid::new_v4();
            (
                AgentCommand::Hotkey {
                    physical_or_logical,
                    mods,
                    press_or_tap: HotkeyMode::Press { lease_id, ttl_ms },
                },
                Some(lease_id),
            )
        }
        AgentCommand::NamedHotkey {
            id,
            press_or_tap: HotkeyMode::Press { ttl_ms, .. },
        } => {
            let lease_id = Uuid::new_v4();
            (
                AgentCommand::NamedHotkey {
                    id,
                    press_or_tap: HotkeyMode::Press { lease_id, ttl_ms },
                },
                Some(lease_id),
            )
        }
        other => (other, None),
    }
}

fn record_latency(hub_state: &HubState, device_id: &str, started: Instant) {
    let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    hub_state.update_device_status(device_id, |st| {
        st.latency.record_us(micros);
    });
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn report_agent_error(
    writer_tx: &mpsc::Sender<WriterCommand>,
    ref_seq: u64,
    event: &InputEvent,
    err: &AgentError,
) {
    tracing::warn!(
        widget_id = %event.widget_id,
        event_id = event.event_id,
        error = %err,
        "agent dispatch failed"
    );
    let msg = truncate_utf8(
        format!("{}: {err}", err.error_code()),
        openplaten_protocol::MAX_MESSAGE_LEN,
    );
    let proto_err = Payload::Error(ProtoError {
        code: err.to_proto_error_code(),
        ref_seq: Some(ref_seq),
        message: Some(msg),
    });
    let _ = writer_tx.try_send(WriterCommand::Enqueue(proto_err));
}

fn signal_writer_nonblocking(
    writer_tx: &mpsc::Sender<WriterCommand>,
    writer_cancel: &CancellationToken,
    cmd: WriterCommand,
) {
    if writer_tx.try_send(cmd).is_err() {
        writer_cancel.cancel();
    }
}

async fn await_writer_drain(
    handle: tokio::task::JoinHandle<()>,
    writer_cancel: &CancellationToken,
) {
    await_writer_drain_timeout(handle, writer_cancel, WRITER_DRAIN_TIMEOUT).await;
}

async fn await_writer_drain_timeout(
    mut handle: tokio::task::JoinHandle<()>,
    writer_cancel: &CancellationToken,
    timeout: Duration,
) {
    if tokio::time::timeout(timeout, &mut handle).await.is_err() {
        writer_cancel.cancel();
        handle.abort();
        let _ = handle.await;
    }
}

fn load_ack(last_rx_seq: &AtomicU64) -> Option<u64> {
    let seq = last_rx_seq.load(Ordering::Acquire);
    (seq > 0).then_some(seq)
}

fn utc_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn utc_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

async fn send_envelope<W: FrameWriter>(
    framed_write: &mut W,
    env: &Envelope,
) -> Result<(), SessionError> {
    let cbor = encode_envelope(env)?;
    framed_write
        .send_frame(Bytes::from(cbor))
        .await
        .map_err(|err| match err {
            FrameError::Io(io_err) => SessionError::Io(io_err),
            other => SessionError::HandshakeFailed(other.to_string()),
        })
}

async fn flush_writer<W: FrameWriter>(framed_write: &mut W) {
    framed_write.flush_writer().await;
}

fn enqueue_payload_to_scheduler(scheduler: &mut PriorityScheduler<Payload>, payload: Payload) {
    let msg_type = payload.msg_type();
    let res = if msg_type.is_credit_exempt() {
        scheduler.enqueue_exempt(payload)
    } else {
        scheduler.enqueue(msg_type.lane(), payload)
    };
    if let Err(err) = res {
        tracing::warn!(error = %err, "outbound scheduler full; dropping frame");
    }
}

fn allocate_unique_subnode_id(base: &str, used: &HashSet<String>) -> String {
    for n in 2u32..10_000 {
        let suffix = format!("_{n}");
        let max_prefix = openplaten_protocol::MAX_WIDGET_ID_LEN.saturating_sub(suffix.len());
        let mut end = base.len().min(max_prefix);
        while end > 0 && !base.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = format!("{}{suffix}", &base[..end]);
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    format!("n_{}", &Uuid::new_v4().simple().to_string()[..12])
}

fn build_per_deck_telemetry_deltas(
    scene: &SceneDocument,
    telemetry: &Telemetry,
) -> Vec<WidgetDelta> {
    let mut deltas = Vec::new();

    for target in scene.targets_for_binding(&DataBinding::DeckBatteryPct) {
        let is_bar_or_gauge = match target.node {
            Some(n) => matches!(n.kind, CompositeNodeKind::Bar | CompositeNodeKind::Slider),
            None => matches!(target.widget.kind, WidgetKind::Gauge | WidgetKind::Slider),
        };
        let mut d = WidgetDelta {
            widget_id: target.id.to_owned(),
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
        };
        if let Some(soc) = telemetry.power.state_of_charge {
            let pct_str = format!("{}%", soc.min(100));
            let permille = i32::from(soc.min(100)) * 10;
            if is_bar_or_gauge {
                d.value = Some(permille);
                if target.node.is_none() && target.widget.kind == WidgetKind::Gauge {
                    d.sublabel = Some(pct_str);
                }
            } else {
                d.label = Some(pct_str);
            }
        } else if !is_bar_or_gauge {
            d.label = Some("--".to_owned());
        } else {
            continue;
        }
        deltas.push(d);
    }

    for target in scene.targets_for_binding(&DataBinding::DeckWifiRssi) {
        let is_bar_or_gauge = match target.node {
            Some(n) => matches!(n.kind, CompositeNodeKind::Bar | CompositeNodeKind::Slider),
            None => matches!(target.widget.kind, WidgetKind::Gauge | WidgetKind::Slider),
        };
        let mut d = WidgetDelta {
            widget_id: target.id.to_owned(),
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
        };
        if let Some(rssi) = telemetry.wifi_rssi_dbm {
            let rssi_str = format!("{rssi} dBm");
            if is_bar_or_gauge {
                // Map -100..-30 dBm linearly to 0..1000
                let clamped = rssi.clamp(-100, -30);
                let permille = ((clamped + 100) * 1000) / 70;
                d.value = Some(permille.clamp(0, 1000));
                if target.node.is_none() && target.widget.kind == WidgetKind::Gauge {
                    d.sublabel = Some(rssi_str);
                }
            } else {
                d.label = Some(rssi_str);
            }
        } else if !is_bar_or_gauge {
            let fallback = match telemetry.active_transport {
                ActiveTransport::Usb => "USB",
                _ => "--",
            };
            d.label = Some(fallback.to_owned());
        } else {
            continue;
        }
        deltas.push(d);
    }

    deltas
}

fn send_direct_session_deltas(
    hub_state: &HubState,
    scene: &SceneDocument,
    base_rev: u64,
    mut deltas: Vec<WidgetDelta>,
    writer_tx: &mpsc::Sender<WriterCommand>,
) {
    if deltas.is_empty() {
        return;
    }
    for delta in &mut deltas {
        if delta.active.is_some() {
            hub_state.apply_declarative_active_styles(scene, delta);
        }
    }
    for chunk in split_widget_deltas_by_frame_budget(base_rev, deltas) {
        let patch_seq = hub_state.next_patch_seq.fetch_add(1, Ordering::AcqRel);
        let patch = WidgetPatch {
            base_rev,
            patch_seq,
            deltas: chunk,
            active_tab_id: None,
        };
        let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)));
    }
}

/// Splits `deltas` into `WidgetPatch` batches that respect BOTH [`MAX_PATCHES_PER_FRAME`]
/// and the strict [`MAX_CBOR_PAYLOAD`] (4,096 B) wire frame limit so active-state style
/// expansion or multi-widget bursts can never fail CBOR encoding and drop the deck session.
fn split_widget_deltas_by_frame_budget(
    base_rev: u64,
    deltas: Vec<WidgetDelta>,
) -> Vec<Vec<WidgetDelta>> {
    // Reserve headroom for variable-width CBOR seq/ack/patch_seq headers.
    const MAX_PATCH_FRAME_BYTES: usize = MAX_CBOR_PAYLOAD - 32;

    let fits_wire_budget = |candidate: &[WidgetDelta]| -> bool {
        let probe = Envelope::new(
            u64::MAX,
            Some(u64::MAX),
            Payload::WidgetPatch(WidgetPatch {
                base_rev,
                patch_seq: u64::MAX,
                deltas: candidate.to_vec(),
                active_tab_id: None,
            }),
        );
        encode_envelope(&probe).is_ok_and(|bytes| bytes.len() <= MAX_PATCH_FRAME_BYTES)
    };

    let mut batches: Vec<Vec<WidgetDelta>> = Vec::new();
    let mut current: Vec<WidgetDelta> = Vec::new();

    for mut delta in deltas {
        if let Some(ref lbl) = delta.label {
            delta.label = Some(crate::scene::sanitize_lvgl_text(
                lbl,
                openplaten_protocol::MAX_LABEL_LEN,
            ));
        }
        if let Some(ref sub) = delta.sublabel {
            delta.sublabel = Some(crate::scene::sanitize_lvgl_text(
                sub,
                openplaten_protocol::MAX_LABEL_LEN,
            ));
        }
        if current.len() >= MAX_PATCHES_PER_FRAME {
            batches.push(std::mem::take(&mut current));
        }
        current.push(delta);
        if current.len() > 1 && !fits_wire_budget(&current) {
            let overflow = current.pop();
            batches.push(std::mem::take(&mut current));
            if let Some(d) = overflow {
                current.push(d);
            }
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

const SCENE_QUEUE_TIMEOUT: Duration = Duration::from_millis(250);

async fn enqueue_scene_reliable(writer_tx: &mpsc::Sender<WriterCommand>, payloads: Vec<Payload>) {
    match tokio::time::timeout(
        SCENE_QUEUE_TIMEOUT,
        writer_tx.send(WriterCommand::QueueScene(payloads)),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            tracing::debug!("writer channel closed before QueueScene could be delivered");
        }
        Err(_) => {
            tracing::warn!("timed out waiting for writer channel headroom to queue scene");
        }
    }
}

fn queue_missing_asset_hashes(
    hub_state: &HubState,
    hashes: impl IntoIterator<Item = [u8; 16]>,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
    writer_tx: &mpsc::Sender<WriterCommand>,
) {
    let mut already_queued = HashSet::new();
    let mut queued_count = 0usize;
    for hash16 in hashes {
        if queued_count >= MAX_PENDING_ASSETS_PER_SESSION {
            tracing::debug!(
                cap = MAX_PENDING_ASSETS_PER_SESSION,
                "reached per-scene asset queue cap; leaving writer channel headroom for QueueScene"
            );
            break;
        }
        // Skip the all-zero clear-image sentinel (`[0u8; 16]`).
        if hash16 == [0u8; 16] || !already_queued.insert(hash16) {
            continue;
        }
        let is_known = known_assets
            .lock()
            .is_ok_and(|guard| guard.contains(&hash16));
        if is_known {
            continue;
        }
        if let Some(asset) = hub_state.assets.get_by_hash16(&hash16) {
            match writer_tx.try_send(WriterCommand::QueueAsset(asset)) {
                Ok(()) => queued_count += 1,
                Err(err) => {
                    tracing::warn!(
                        hash16 = %hex::encode(hash16),
                        error = %err,
                        "failed to queue scene asset upload"
                    );
                    break;
                }
            }
        }
    }
}

fn queue_missing_scene_assets(
    hub_state: &HubState,
    doc: &SceneDocument,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
    writer_tx: &mpsc::Sender<WriterCommand>,
) {
    let hashes = doc.referenced_asset_hashes();
    if hashes.is_empty() {
        return;
    }
    // Self-heal any static Lucide scene icons evicted from HubAssetStore LRU (e.g. after heavy
    // album-art churn) before queueing uploads for reconnect or resync.
    if scene_has_any_icons(doc)
        && hashes
            .iter()
            .any(|h| *h != [0u8; 16] && hub_state.assets.get_by_hash16(h).is_none())
    {
        ensure_scene_icons_cached(&hub_state.assets, &hub_state.icon_cache, doc);
    }
    queue_missing_asset_hashes(hub_state, hashes, known_assets, writer_tx);
}

/// Bounded wait when `writer_tx` is momentarily full so a `WidgetPatch` referencing a new
/// `img_hash16` never silently drops its paired `WriterCommand::QueueAsset`.
const PATCH_ASSET_QUEUE_TIMEOUT: Duration = Duration::from_millis(50);

async fn queue_missing_patch_assets(
    hub_state: &HubState,
    patch: &mut WidgetPatch,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
    writer_tx: &mpsc::Sender<WriterCommand>,
) {
    let mut queued_ok: HashSet<[u8; 16]> = HashSet::new();
    let mut failed: HashSet<[u8; 16]> = HashSet::new();

    for delta in &mut patch.deltas {
        let Some(hash16) = delta.img_hash16 else {
            continue;
        };
        // Preserve the all-zero clear-image sentinel without attempting an asset upload.
        if hash16 == [0u8; 16] {
            continue;
        }
        if queued_ok.contains(&hash16) {
            continue;
        }
        if failed.contains(&hash16) {
            delta.img_hash16 = None;
            continue;
        }
        let is_known = known_assets
            .lock()
            .is_ok_and(|guard| guard.contains(&hash16));
        if is_known {
            queued_ok.insert(hash16);
            continue;
        }
        let Some(asset) = hub_state.assets.get_by_hash16(&hash16) else {
            tracing::warn!(
                hash16 = %hex::encode(hash16),
                widget_id = %delta.widget_id,
                "WidgetPatch referenced img_hash16 absent from HubAssetStore; omitting img_hash16"
            );
            failed.insert(hash16);
            delta.img_hash16 = None;
            continue;
        };
        let send_ok = match writer_tx.try_send(WriterCommand::QueueAsset(asset)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(cmd)) => {
                tokio::time::timeout(PATCH_ASSET_QUEUE_TIMEOUT, writer_tx.send(cmd))
                    .await
                    .is_ok_and(|res| res.is_ok())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        };
        if send_ok {
            queued_ok.insert(hash16);
        } else {
            tracing::warn!(
                hash16 = %hex::encode(hash16),
                widget_id = %delta.widget_id,
                "writer channel congested; omitting unqueued img_hash16 from WidgetPatch"
            );
            failed.insert(hash16);
            delta.img_hash16 = None;
        }
    }
}

#[derive(Debug)]
enum AssetUploadPhase {
    AwaitingStartAck,
    StreamingChunks { next_offset: usize },
    AwaitingCommitAck,
}

#[derive(Debug)]
struct ActiveAssetUpload {
    asset: Arc<EncodedAsset>,
    phase: AssetUploadPhase,
    /// Exact transmitted `Envelope.seq` of `AssetPutStart` (populated at transmit time).
    start_seq: Option<u64>,
    /// Bounded ring of transmitted `AssetPutChunk` `Envelope.seq`s for strict correlation.
    chunk_seqs: VecDeque<u64>,
    /// Exact transmitted `Envelope.seq` of `AssetPutCommit` (populated at transmit time).
    commit_seq: Option<u64>,
    /// Armed strictly at actual transmit time of `AssetPutStart` / `AssetPutCommit`.
    ack_deadline: Option<tokio::time::Instant>,
}

fn enqueue_asset_if_needed(
    pending_assets: &mut VecDeque<Arc<EncodedAsset>>,
    active_asset: Option<&ActiveAssetUpload>,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
    asset: Arc<EncodedAsset>,
) {
    let hash16 = asset.hash16;
    if known_assets.lock().is_ok_and(|g| g.contains(&hash16)) {
        return;
    }
    if active_asset.is_some_and(|u| u.asset.hash16 == hash16) {
        return;
    }
    if pending_assets.iter().any(|a| a.hash16 == hash16) {
        return;
    }
    if pending_assets.len() >= MAX_PENDING_ASSETS_PER_SESSION {
        tracing::warn!("pending asset upload queue full; dropping oldest queued asset");
        let _ = pending_assets.pop_front();
    }
    pending_assets.push_back(asset);
}

fn abort_active_asset(
    active_asset: &mut Option<ActiveAssetUpload>,
    scheduler: &mut PriorityScheduler<Payload>,
) {
    *active_asset = None;
    scheduler.retain_bulk(|payload| {
        !matches!(
            payload,
            Payload::AssetPutStart(_) | Payload::AssetPutChunk(_) | Payload::AssetPutCommit(_)
        )
    });
}

/// Verify that `ack_seq` strictly correlates to the active upload's current phase.
/// Must be checked BEFORE inspecting `next_offset` or mutating transfer state so stale or
/// uncorrelated `AssetAck` frames can never abort an active upload or spoof commit completion.
fn correlate_asset_ack(
    upload: &mut ActiveAssetUpload,
    ack_seq: Option<u64>,
    ack: &AssetAck,
) -> bool {
    match &upload.phase {
        AssetUploadPhase::AwaitingStartAck => {
            if upload.start_seq.is_none() || ack_seq != upload.start_seq {
                tracing::debug!(
                    hash16 = %hex::encode(ack.hash16),
                    ?ack_seq,
                    expected_start_seq = ?upload.start_seq,
                    "ignoring uncorrelated AssetAck while awaiting AssetPutStart ACK"
                );
                return false;
            }
            true
        }
        AssetUploadPhase::StreamingChunks { .. } => {
            let Some(seq) = ack_seq.filter(|s| upload.chunk_seqs.contains(s)) else {
                tracing::debug!(
                    hash16 = %hex::encode(ack.hash16),
                    ?ack_seq,
                    "ignoring uncorrelated AssetAck during AssetPutChunk streaming"
                );
                return false;
            };
            while let Some(&front) = upload.chunk_seqs.front() {
                if front <= seq {
                    let _ = upload.chunk_seqs.pop_front();
                } else {
                    break;
                }
            }
            true
        }
        AssetUploadPhase::AwaitingCommitAck => {
            if upload.commit_seq.is_none() || ack_seq != upload.commit_seq {
                tracing::debug!(
                    hash16 = %hex::encode(ack.hash16),
                    ?ack_seq,
                    expected_commit_seq = ?upload.commit_seq,
                    "ignoring uncorrelated AssetAck while awaiting AssetPutCommit ACK"
                );
                return false;
            }
            true
        }
    }
}

fn handle_writer_asset_ack(
    ack_seq: Option<u64>,
    ack: &AssetAck,
    active_asset: &mut Option<ActiveAssetUpload>,
    scheduler: &mut PriorityScheduler<Payload>,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
) {
    let Some(upload) = active_asset.as_mut() else {
        return;
    };
    if upload.asset.hash16 != ack.hash16 || !correlate_asset_ack(upload, ack_seq, ack) {
        return;
    }

    let total_len = upload.asset.data.len();
    if (ack.next_offset as usize) > total_len {
        tracing::warn!(
            hash16 = %hex::encode(ack.hash16),
            next_offset = ack.next_offset,
            total_len,
            "rejecting correlated AssetAck with out-of-bounds next_offset; aborting upload"
        );
        abort_active_asset(active_asset, scheduler);
        return;
    }

    match &mut upload.phase {
        AssetUploadPhase::AwaitingStartAck => {
            if !ack.ok {
                tracing::warn!(
                    hash16 = %hex::encode(ack.hash16),
                    next_offset = ack.next_offset,
                    err = ?ack.err,
                    "device rejected AssetPutStart; aborting upload"
                );
                abort_active_asset(active_asset, scheduler);
                return;
            }
            upload.ack_deadline = None;
            upload.phase = AssetUploadPhase::StreamingChunks {
                next_offset: ack.next_offset as usize,
            };
        }
        AssetUploadPhase::StreamingChunks { next_offset } => {
            if !ack.ok {
                tracing::warn!(
                    hash16 = %hex::encode(ack.hash16),
                    next_offset = ack.next_offset,
                    err = ?ack.err,
                    "device rejected AssetPutChunk; aborting upload"
                );
                abort_active_asset(active_asset, scheduler);
                return;
            }
            let reported = ack.next_offset as usize;
            if reported > *next_offset {
                *next_offset = reported;
            }
        }
        AssetUploadPhase::AwaitingCommitAck => {
            if !ack.ok {
                tracing::warn!(
                    hash16 = %hex::encode(ack.hash16),
                    next_offset = ack.next_offset,
                    err = ?ack.err,
                    "device rejected AssetPutCommit; aborting upload"
                );
                abort_active_asset(active_asset, scheduler);
                return;
            }
            if ack.next_offset == 0 || (ack.next_offset as usize) == total_len {
                if let Ok(mut guard) = known_assets.lock() {
                    guard.mark_known(upload.asset.hash16, total_len);
                }
                tracing::debug!(
                    hash16 = %hex::encode(upload.asset.hash16),
                    bytes = total_len,
                    "asset upload committed and marked known in 64-entry / 768 KiB LRU"
                );
                *active_asset = None;
            } else {
                tracing::warn!(
                    hash16 = %hex::encode(ack.hash16),
                    next_offset = ack.next_offset,
                    total_len,
                    "unexpected next_offset in correlated commit AssetAck; aborting upload"
                );
                abort_active_asset(active_asset, scheduler);
            }
        }
    }
}

fn pump_bulk_transfers(
    scheduler: &mut PriorityScheduler<Payload>,
    pending_assets: &mut VecDeque<Arc<EncodedAsset>>,
    active_asset: &mut Option<ActiveAssetUpload>,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
    active_scene: &mut Option<VecDeque<Payload>>,
    queued_scene: &mut Option<Vec<Payload>>,
) {
    // Keep at most 1 Bulk frame queued inside PriorityScheduler so Control frames always
    // preempt immediately and Bulk transfers strictly follow `Lane::Bulk` credit pacing.
    if scheduler.pending_len(Lane::Bulk) > 0 {
        return;
    }

    // 1. Continue an active asset upload (`MAX_CONCURRENT_UPLOADS = 1`).
    if let Some(upload) = active_asset.as_mut() {
        match &mut upload.phase {
            AssetUploadPhase::AwaitingStartAck | AssetUploadPhase::AwaitingCommitAck => {
                // Waiting on device `AssetAck` (guarded by transmit-time `ack_deadline`).
                return;
            }
            AssetUploadPhase::StreamingChunks { next_offset } => {
                let total_len = upload.asset.data.len();
                if *next_offset < total_len {
                    let end = (*next_offset + MAX_ASSET_CHUNK).min(total_len);
                    let chunk = AssetPutChunk {
                        hash16: upload.asset.hash16,
                        offset: u32::try_from(*next_offset).unwrap_or(u32::MAX),
                        data: upload.asset.data[*next_offset..end].to_vec(),
                    };
                    *next_offset = end;
                    enqueue_payload_to_scheduler(scheduler, Payload::AssetPutChunk(chunk));
                } else {
                    let commit = AssetPutCommit {
                        hash16: upload.asset.hash16,
                    };
                    upload.phase = AssetUploadPhase::AwaitingCommitAck;
                    // `commit_seq` and `ack_deadline` are armed at actual transmit time.
                    upload.commit_seq = None;
                    upload.ack_deadline = None;
                    enqueue_payload_to_scheduler(scheduler, Payload::AssetPutCommit(commit));
                }
                return;
            }
        }
    }

    // 2. Start next pending asset upload BEFORE sending SceneBegin/Chunk/Commit.
    while let Some(asset) = pending_assets.pop_front() {
        if known_assets.lock().is_ok_and(|g| g.contains(&asset.hash16)) {
            continue;
        }
        let Ok(total_len) = u32::try_from(asset.data.len()) else {
            continue;
        };
        if total_len == 0 {
            continue;
        }
        let start = AssetPutStart {
            hash16: asset.hash16,
            fmt: asset.format,
            width: asset.width,
            height: asset.height,
            total_len,
            target: asset.target,
            sha256_full: asset.sha256_full,
        };
        *active_asset = Some(ActiveAssetUpload {
            asset,
            phase: AssetUploadPhase::AwaitingStartAck,
            // Armed strictly at actual transmit time so 0 Bulk credits never cause timeout.
            start_seq: None,
            chunk_seqs: VecDeque::with_capacity(16),
            commit_seq: None,
            ack_deadline: None,
        });
        enqueue_payload_to_scheduler(scheduler, Payload::AssetPutStart(start));
        return;
    }

    // 3. No pending or active asset uploads -> pump coalesced scene transfer on Bulk lane.
    if active_scene.as_ref().is_none_or(VecDeque::is_empty) {
        *active_scene = queued_scene.take().map(VecDeque::from);
    }
    if let Some(queue) = active_scene.as_mut()
        && let Some(next_frame) = queue.pop_front()
    {
        enqueue_payload_to_scheduler(scheduler, next_frame);
        if queue.is_empty() {
            *active_scene = None;
        }
    }
}

fn record_asset_frame_transmitted(
    payload: &Payload,
    seq: u64,
    active_asset: &mut Option<ActiveAssetUpload>,
) {
    let Some(upload) = active_asset.as_mut() else {
        return;
    };
    match payload {
        Payload::AssetPutStart(start) if start.hash16 == upload.asset.hash16 => {
            upload.start_seq = Some(seq);
            upload.ack_deadline = Some(tokio::time::Instant::now() + ASSET_ACK_TIMEOUT);
        }
        Payload::AssetPutChunk(chunk) if chunk.hash16 == upload.asset.hash16 => {
            if upload.chunk_seqs.len() >= MAX_TRACKED_CHUNK_SEQS {
                let _ = upload.chunk_seqs.pop_front();
            }
            upload.chunk_seqs.push_back(seq);
        }
        Payload::AssetPutCommit(commit) if commit.hash16 == upload.asset.hash16 => {
            upload.commit_seq = Some(seq);
            upload.ack_deadline = Some(tokio::time::Instant::now() + ASSET_ACK_TIMEOUT);
        }
        _ => {}
    }
}

#[derive(Debug)]
struct InFlightProvision {
    device_id: String,
    /// Exact transmitted `Envelope.seq` of `ProvisionNet` (populated at transmit time).
    sent_seq: Option<u64>,
    /// Deadline waiting for correlated `ProvisionNetAck` (armed on enqueue, reset at transmit time).
    deadline: tokio::time::Instant,
    reply: oneshot::Sender<Result<ProvisionNetAck, SessionControlError>>,
}

fn prune_closed_in_flight_provision(
    in_flight_provision: &mut Option<InFlightProvision>,
    scheduler: &mut PriorityScheduler<Payload>,
) {
    if in_flight_provision
        .as_ref()
        .is_some_and(|pending| pending.reply.is_closed())
        && let Some(dropped) = in_flight_provision.take()
    {
        tracing::debug!(
            device_id = %dropped.device_id,
            sent_seq = ?dropped.sent_seq,
            "clearing in-flight ProvisionNet because caller closed reply channel"
        );
        if dropped.sent_seq.is_none() {
            scheduler.retain_control(|payload| !matches!(payload, Payload::ProvisionNet(_)));
        }
    }
}

fn start_provision_net(
    device_id: String,
    req: ProvisionNet,
    reply: oneshot::Sender<Result<ProvisionNetAck, SessionControlError>>,
    in_flight_provision: &mut Option<InFlightProvision>,
    scheduler: &mut PriorityScheduler<Payload>,
) {
    prune_closed_in_flight_provision(in_flight_provision, scheduler);
    if reply.is_closed() {
        return;
    }
    if in_flight_provision.is_some() {
        let _ = reply.send(Err(SessionControlError::ProvisionBusy(device_id)));
        return;
    }
    if let Err(err) = scheduler.enqueue(Lane::Control, Payload::ProvisionNet(req)) {
        tracing::warn!(device_id = %device_id, error = %err, "control queue full; rejecting ProvisionNet");
        let _ = reply.send(Err(SessionControlError::ChannelUnavailable(device_id)));
        return;
    }
    *in_flight_provision = Some(InFlightProvision {
        device_id,
        sent_seq: None,
        deadline: tokio::time::Instant::now() + PROVISION_NET_TIMEOUT,
        reply,
    });
}

fn record_provision_frame_transmitted(
    payload: &Payload,
    seq: u64,
    in_flight_provision: &mut Option<InFlightProvision>,
) {
    if matches!(payload, Payload::ProvisionNet(_))
        && let Some(pending) = in_flight_provision.as_mut()
    {
        pending.sent_seq = Some(seq);
        pending.deadline = tokio::time::Instant::now() + PROVISION_NET_TIMEOUT;
    }
}

fn handle_writer_provision_net_ack(
    ack_seq: Option<u64>,
    ack: ProvisionNetAck,
    in_flight_provision: &mut Option<InFlightProvision>,
) {
    let Some(pending) = in_flight_provision.as_ref() else {
        tracing::debug!(?ack_seq, "ignoring unsolicited ProvisionNetAck");
        return;
    };
    if pending.sent_seq.is_none() || ack_seq != pending.sent_seq {
        tracing::debug!(
            device_id = %pending.device_id,
            ?ack_seq,
            expected_seq = ?pending.sent_seq,
            "ignoring uncorrelated ProvisionNetAck"
        );
        return;
    }
    if let Some(done) = in_flight_provision.take() {
        let _ = done.reply.send(Ok(ack));
    }
}

fn expire_in_flight_provision(
    in_flight_provision: &mut Option<InFlightProvision>,
    scheduler: &mut PriorityScheduler<Payload>,
) {
    if let Some(pending) = in_flight_provision.take() {
        tracing::warn!(
            device_id = %pending.device_id,
            sent_seq = ?pending.sent_seq,
            "timed out waiting for ProvisionNetAck"
        );
        if pending.sent_seq.is_none() {
            scheduler.retain_control(|payload| !matches!(payload, Payload::ProvisionNet(_)));
        }
        let _ = pending
            .reply
            .send(Err(SessionControlError::ProvisionTimeout(
                pending.device_id,
            )));
    }
}

fn cancel_in_flight_provision(
    in_flight_provision: &mut Option<InFlightProvision>,
    scheduler: &mut PriorityScheduler<Payload>,
) {
    if let Some(pending) = in_flight_provision.take() {
        scheduler.retain_control(|payload| !matches!(payload, Payload::ProvisionNet(_)));
        let _ = pending
            .reply
            .send(Err(SessionControlError::ProvisionCancelled(
                pending.device_id,
            )));
    }
}

fn earliest_deadline(
    a: Option<tokio::time::Instant>,
    b: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn handle_priority_cmd(
    cmd: WriterPriorityCommand,
    credits: &mut CreditWindow,
    active_asset: &mut Option<ActiveAssetUpload>,
    in_flight_provision: &mut Option<InFlightProvision>,
    scheduler: &mut PriorityScheduler<Payload>,
    known_assets: &Arc<Mutex<KnownAssetsLru>>,
) {
    match cmd {
        WriterPriorityCommand::PeerCreditGrant(grant) => {
            credits.on_credit_grant(grant);
        }
        WriterPriorityCommand::SendExempt(payload) => {
            enqueue_payload_to_scheduler(scheduler, payload);
        }
        WriterPriorityCommand::AssetAck { ack_seq, ack } => {
            handle_writer_asset_ack(ack_seq, &ack, active_asset, scheduler, known_assets);
        }
        WriterPriorityCommand::ProvisionNetAck { ack_seq, ack } => {
            handle_writer_provision_net_ack(ack_seq, ack, in_flight_provision);
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_writer_loop<W>(
    mut framed_write: W,
    mut rx: mpsc::Receiver<WriterCommand>,
    mut ack_credit_rx: mpsc::Receiver<WriterPriorityCommand>,
    flow_config: FlowConfig,
    last_rx_seq: Arc<AtomicU64>,
    known_assets: Arc<Mutex<KnownAssetsLru>>,
    writer_cancel: CancellationToken,
) where
    W: FrameWriter,
{
    let Ok(mut credits) = CreditWindow::new(flow_config) else {
        return;
    };
    let mut scheduler: PriorityScheduler<Payload> = PriorityScheduler::new(128, 256);
    let mut pending_assets: VecDeque<Arc<EncodedAsset>> = VecDeque::new();
    let mut active_asset: Option<ActiveAssetUpload> = None;
    let mut in_flight_provision: Option<InFlightProvision> = None;
    let mut active_scene: Option<VecDeque<Payload>> = None;
    let mut queued_scene: Option<Vec<Payload>> = None;
    let mut next_seq: u64 = 1;

    loop {
        if writer_cancel.is_cancelled() {
            break;
        }

        let mut shutdown_requested = false;
        let mut immediate_final: Option<Payload> = None;

        // Always drain lossless peer credit grants, AssetAcks, and ProvisionNetAcks FIRST.
        while let Ok(prio) = ack_credit_rx.try_recv() {
            handle_priority_cmd(
                prio,
                &mut credits,
                &mut active_asset,
                &mut in_flight_provision,
                &mut scheduler,
                &known_assets,
            );
        }

        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                WriterCommand::Enqueue(payload) => {
                    enqueue_payload_to_scheduler(&mut scheduler, payload);
                }
                WriterCommand::QueueAsset(asset) => {
                    enqueue_asset_if_needed(
                        &mut pending_assets,
                        active_asset.as_ref(),
                        &known_assets,
                        asset,
                    );
                }
                WriterCommand::QueueScene(payloads) => {
                    if active_scene.is_none() {
                        active_scene = Some(VecDeque::from(payloads));
                    } else {
                        // Coalesce concurrent resync requests into the latest pending transfer
                        // so Bulk queues never overflow or interleave chunks from two revisions.
                        queued_scene = Some(payloads);
                    }
                }
                WriterCommand::ProvisionNet {
                    device_id,
                    req,
                    reply,
                } => {
                    start_provision_net(
                        device_id,
                        *req,
                        reply,
                        &mut in_flight_provision,
                        &mut scheduler,
                    );
                }
                WriterCommand::SendImmediateAndClose(payload) => {
                    immediate_final = Some(payload);
                    shutdown_requested = true;
                    break;
                }
                WriterCommand::Shutdown => {
                    shutdown_requested = true;
                    break;
                }
            }
        }

        if let Some(payload) = immediate_final {
            let env = Envelope::new(next_seq, load_ack(&last_rx_seq), payload);
            let _ = send_envelope(&mut framed_write, &env).await;
            flush_writer(&mut framed_write).await;
            break;
        }

        let now = tokio::time::Instant::now();

        // Expire any hung AssetAck wait (only armed after actual transmission) and purge bulk.
        if let Some(ref upload) = active_asset
            && let Some(deadline) = upload.ack_deadline
            && now >= deadline
        {
            tracing::warn!(
                hash16 = %hex::encode(upload.asset.hash16),
                "timed out waiting for AssetAck; aborting asset upload and purging bulk queue"
            );
            abort_active_asset(&mut active_asset, &mut scheduler);
        }

        // Clear any in-flight ProvisionNet whose caller already dropped/cancelled before transmit.
        prune_closed_in_flight_provision(&mut in_flight_provision, &mut scheduler);

        // Expire any hung ProvisionNetAck wait so single-flight slot and oneshot never leak.
        if let Some(ref pending) = in_flight_provision
            && now >= pending.deadline
        {
            expire_in_flight_provision(&mut in_flight_provision, &mut scheduler);
        }

        pump_bulk_transfers(
            &mut scheduler,
            &mut pending_assets,
            &mut active_asset,
            &known_assets,
            &mut active_scene,
            &mut queued_scene,
        );

        if let Some((_lane, payload)) = scheduler.pop_next_sendable(&mut credits) {
            // Assign wire `seq` strictly at actual transmit time so reordering/drops stay monotonic.
            let seq = next_seq;
            next_seq = next_seq.saturating_add(1);
            record_asset_frame_transmitted(&payload, seq, &mut active_asset);
            record_provision_frame_transmitted(&payload, seq, &mut in_flight_provision);
            let env = Envelope::new(seq, load_ack(&last_rx_seq), payload);
            if let Err(err) = send_envelope(&mut framed_write, &env).await {
                tracing::debug!(error = %err, "outbound writer stopped on transport error");
                break;
            }
            continue;
        }

        if shutdown_requested {
            flush_writer(&mut framed_write).await;
            break;
        }

        let wake_deadline = earliest_deadline(
            active_asset.as_ref().and_then(|u| u.ack_deadline),
            in_flight_provision.as_ref().map(|p| p.deadline),
        );
        let next_event = match wake_deadline {
            Some(deadline) => {
                let sleep = tokio::time::sleep_until(deadline);
                tokio::pin!(sleep);
                tokio::select! {
                    biased;
                    () = writer_cancel.cancelled() => break,
                    Some(prio) = ack_credit_rx.recv() => {
                        handle_priority_cmd(
                            prio,
                            &mut credits,
                            &mut active_asset,
                            &mut in_flight_provision,
                            &mut scheduler,
                            &known_assets,
                        );
                        continue;
                    }
                    msg = rx.recv() => msg,
                    () = &mut sleep => {
                        let expired_now = tokio::time::Instant::now();
                        if let Some(ref upload) = active_asset
                            && let Some(asset_dl) = upload.ack_deadline
                            && expired_now >= asset_dl
                        {
                            tracing::warn!(
                                hash16 = %hex::encode(upload.asset.hash16),
                                "timed out waiting for AssetAck; aborting asset upload and purging bulk queue"
                            );
                            abort_active_asset(&mut active_asset, &mut scheduler);
                        }
                        if let Some(ref pending) = in_flight_provision
                            && expired_now >= pending.deadline
                        {
                            expire_in_flight_provision(&mut in_flight_provision, &mut scheduler);
                        }
                        continue;
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    () = writer_cancel.cancelled() => break,
                    Some(prio) = ack_credit_rx.recv() => {
                        handle_priority_cmd(
                            prio,
                            &mut credits,
                            &mut active_asset,
                            &mut in_flight_provision,
                            &mut scheduler,
                            &known_assets,
                        );
                        continue;
                    }
                    msg = rx.recv() => msg,
                }
            }
        };

        match next_event {
            Some(WriterCommand::Enqueue(payload)) => {
                enqueue_payload_to_scheduler(&mut scheduler, payload);
            }
            Some(WriterCommand::QueueAsset(asset)) => {
                enqueue_asset_if_needed(
                    &mut pending_assets,
                    active_asset.as_ref(),
                    &known_assets,
                    asset,
                );
            }
            Some(WriterCommand::QueueScene(payloads)) => {
                if active_scene.is_none() {
                    active_scene = Some(VecDeque::from(payloads));
                } else {
                    queued_scene = Some(payloads);
                }
            }
            Some(WriterCommand::ProvisionNet {
                device_id,
                req,
                reply,
            }) => {
                start_provision_net(
                    device_id,
                    *req,
                    reply,
                    &mut in_flight_provision,
                    &mut scheduler,
                );
            }
            Some(WriterCommand::SendImmediateAndClose(payload)) => {
                let env = Envelope::new(next_seq, load_ack(&last_rx_seq), payload);
                let _ = send_envelope(&mut framed_write, &env).await;
                flush_writer(&mut framed_write).await;
                break;
            }
            Some(WriterCommand::Shutdown) | None => {
                flush_writer(&mut framed_write).await;
                break;
            }
        }
    }

    cancel_in_flight_provision(&mut in_flight_provision, &mut scheduler);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_tracker_computes_percentiles_accurately() {
        let mut tracker = LatencyTracker::new(100);
        assert_eq!(tracker.snapshot(), LatencyStats::default());

        for v in 1..=100u64 {
            tracker.record_us(v * 10);
        }
        let snap = tracker.snapshot();
        assert_eq!(snap.sample_count, 100);
        assert_eq!(snap.p50_us, 500);
        assert_eq!(snap.p95_us, 950);
        assert_eq!(snap.p99_us, 990);
        assert_eq!(snap.max_us, 1000);
    }

    #[test]
    fn event_deduplicator_dedupes_discrete_events_and_allows_slider_moves() {
        let mut dedup = EventDeduplicator::new(4);
        assert!(!dedup.is_duplicate_or_record(1, InputKind::Press));
        assert!(dedup.is_duplicate_or_record(1, InputKind::Press));
        assert!(!dedup.is_duplicate_or_record(1, InputKind::Release));
        assert!(dedup.is_duplicate_or_record(1, InputKind::Release));
        assert!(!dedup.is_duplicate_or_record(99, InputKind::SliderMove));
        assert!(!dedup.is_duplicate_or_record(99, InputKind::SliderMove));
    }

    #[test]
    fn truncate_utf8_never_panics_on_multibyte_boundaries() {
        let emoji = "err: 🔥🔥🔥🔥".to_owned();
        for max in 0..=emoji.len() + 2 {
            let truncated = truncate_utf8(emoji.clone(), max);
            assert!(truncated.len() <= max);
            assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
        }
    }

    #[test]
    fn known_assets_lru_caps_at_64_entries_and_768_kib_bytes() {
        assert_eq!(MAX_DEVICE_KNOWN_ASSETS, 64);
        let mut lru = KnownAssetsLru::default();
        for i in 0..MAX_DEVICE_KNOWN_ASSETS {
            let mut h = [0u8; 16];
            h[0] = i as u8;
            lru.mark_known(h, 1024);
        }
        assert_eq!(lru.len(), MAX_DEVICE_KNOWN_ASSETS);
        assert_eq!(lru.total_bytes(), MAX_DEVICE_KNOWN_ASSETS * 1024);
        let h0 = [0u8; 16];
        let mut h1 = [0u8; 16];
        h1[0] = 1;
        // Promote h0 so h1 becomes oldest
        lru.mark_known(h0, 1024);
        let mut h_new = [0u8; 16];
        h_new[0] = 99;
        lru.mark_known(h_new, 1024);

        assert_eq!(lru.len(), MAX_DEVICE_KNOWN_ASSETS);
        assert!(lru.contains(&h0));
        assert!(lru.contains(&h_new));
        assert!(!lru.contains(&h1));

        // Now verify byte-cap eviction (<= 768 KiB): inserting two 400 KiB assets must evict the first!
        lru.clear();
        assert_eq!(lru.len(), 0);
        assert_eq!(lru.total_bytes(), 0);
        let big_a = [0xA1; 16];
        let big_b = [0xB2; 16];
        lru.mark_known(big_a, 400 * 1024);
        assert!(lru.contains(&big_a));
        lru.mark_known(big_b, 400 * 1024);
        assert!(!lru.contains(&big_a));
        assert!(lru.contains(&big_b));
        assert_eq!(lru.total_bytes(), 400 * 1024);
    }

    #[test]
    fn icon_lru_cache_caps_at_512_entries_and_evicts_lru() {
        let mut cache = IconLruCache::default();
        for i in 0..640u32 {
            let key = (format!("icon-{i}"), i, 32u16, 20u8);
            let mut h = [0u8; 16];
            h[..4].copy_from_slice(&i.to_le_bytes());
            cache.insert(key, h);
            assert!(cache.len() <= MAX_ICON_CACHE_ENTRIES);
        }
        assert_eq!(cache.len(), MAX_ICON_CACHE_ENTRIES);
        // Oldest keys (0..128) were evicted while most recent (128..640) remain
        assert_eq!(cache.get(&("icon-0".to_owned(), 0, 32, 20)), None);
        assert!(cache.get(&("icon-128".to_owned(), 128, 32, 20)).is_some());
        // Promoting icon-128 keeps it alive when one more entry is inserted, evicting icon-129
        cache.insert(("icon-extra".to_owned(), 9999, 32, 20), [0xEE; 16]);
        assert_eq!(cache.len(), MAX_ICON_CACHE_ENTRIES);
        assert!(cache.get(&("icon-128".to_owned(), 128, 32, 20)).is_some());
        assert_eq!(cache.get(&("icon-129".to_owned(), 129, 32, 20)), None);
    }

    #[test]
    fn apply_declarative_active_styles_restores_custom_img_hash16_and_clears_iconless_widgets() {
        let token = crate::config::ApiToken::new("test-active-styles-token-01234567").expect("tok");
        let cfg = HubConfig::new(token);
        let mut scene = crate::scene::default_phase1b_scene();

        // Case A: custom uploaded `img_hash16` (no default `icon`) + `active_icon`
        let custom_hash_hex = "0123456789abcdef0123456789abcdef";
        let custom_hash = parse_hash16_hex(custom_hash_hex).expect("hex");
        let btn_copy = scene.tabs[0]
            .widgets
            .iter_mut()
            .find(|w| w.id == "btn_copy")
            .expect("btn_copy");
        btn_copy.icon = None;
        btn_copy.img_hash16 = Some(custom_hash_hex.to_owned());
        btn_copy.active_icon = Some(IconSpec::with_style("pause", 0x00FF_FFFF, 36));

        // Case B: iconless widget (`icon: None`, `img_hash16: None`) + `active_icon`
        let btn_paste = scene.tabs[0]
            .widgets
            .iter_mut()
            .find(|w| w.id == "btn_paste")
            .expect("btn_paste");
        btn_paste.icon = None;
        btn_paste.img_hash16 = None;
        btn_paste.active_icon = Some(IconSpec::with_style("play", 0x00FF_FFFF, 36));

        let state = HubState::new(cfg, Arc::new(TargetRegistry::new()), scene).expect("hub state");
        let snap = state.scene_snapshot();
        let pause_hash = state
            .resolve_icon_sync("pause", 0x00FF_FFFF, 36, 20)
            .expect("pause");
        let play_hash = state
            .resolve_icon_sync("play", 0x00FF_FFFF, 36, 20)
            .expect("play");

        let make_delta = |id: &str, active: bool| WidgetDelta {
            widget_id: id.to_owned(),
            label: None,
            sublabel: None,
            bg_rgb: None,
            fg_rgb: None,
            value: None,
            sparkline_push: None,
            img_hash16: None,
            active: Some(active),
            visible: None,
            enabled: None,
        };

        // Case A: active=true -> pause_hash; active=false -> restores custom_hash
        let mut custom_on = make_delta("btn_copy", true);
        state.apply_declarative_active_styles(&snap, &mut custom_on);
        assert_eq!(custom_on.img_hash16, Some(pause_hash));

        let mut custom_off = make_delta("btn_copy", false);
        state.apply_declarative_active_styles(&snap, &mut custom_off);
        assert_eq!(custom_off.img_hash16, Some(custom_hash));

        // Case B: active=true -> play_hash; active=false -> clear sentinel [0u8; 16]
        let mut iconless_on = make_delta("btn_paste", true);
        state.apply_declarative_active_styles(&snap, &mut iconless_on);
        assert_eq!(iconless_on.img_hash16, Some(play_hash));

        let mut iconless_off = make_delta("btn_paste", false);
        state.apply_declarative_active_styles(&snap, &mut iconless_off);
        assert_eq!(iconless_off.img_hash16, Some([0u8; 16]));
    }

    #[test]
    fn ensure_scene_icons_cached_self_heals_after_asset_store_eviction() {
        // Tiny 2-entry AssetCache forces eviction of earlier icons when more icons are inserted
        let small_assets = HubAssetStore::new(openplaten_assets::AssetCache::new(2, 64 * 1024));
        let icon_cache = Mutex::new(IconLruCache::default());
        let mut scene = crate::scene::default_phase1b_scene();
        scene.tabs.truncate(1);
        scene.tabs[0].widgets.retain(|w| w.id == "btn_copy");

        resolve_scene_icons_into(&small_assets, &icon_cache, &mut scene).expect("resolve");
        let copy_hash = parse_hash16_hex(
            scene.tabs[0].widgets[0]
                .img_hash16
                .as_deref()
                .expect("hash"),
        )
        .expect("hex");
        assert!(small_assets.get_by_hash16(&copy_hash).is_some());

        // Churn 2 unrelated assets to evict `copy_hash` from small_assets
        let _ = resolve_icon_into(&small_assets, &icon_cache, "play", 0x00FF_FFFF, 24, 20);
        let _ = resolve_icon_into(&small_assets, &icon_cache, "pause", 0x00FF_FFFF, 24, 20);
        assert!(
            small_assets.get_by_hash16(&copy_hash).is_none(),
            "expected copy icon to be evicted by churn"
        );

        // Self-heal restores `copy_hash` cleanly back into HubAssetStore!
        ensure_scene_icons_cached(&small_assets, &icon_cache, &scene);
        assert!(
            small_assets.get_by_hash16(&copy_hash).is_some(),
            "expected ensure_scene_icons_cached to self-heal evicted scene icon"
        );
    }

    #[test]
    fn asset_ack_correlation_rejects_spoofed_commit_uncorrelated_oob_and_purges_bulk() {
        let asset = Arc::new(EncodedAsset {
            hash16: [0xAB; 16],
            sha256_full: [0xAB; 32],
            format: openplaten_protocol::AssetFormat::Rgb565,
            target: openplaten_protocol::AssetTarget::Flash,
            width: 4,
            height: 4,
            data: vec![0u8; 100],
        });
        let known = Arc::new(Mutex::new(KnownAssetsLru::default()));
        let mut sched: PriorityScheduler<Payload> = PriorityScheduler::new(16, 16);
        let mut active = Some(ActiveAssetUpload {
            asset: Arc::clone(&asset),
            phase: AssetUploadPhase::StreamingChunks { next_offset: 50 },
            start_seq: Some(10),
            chunk_seqs: VecDeque::from([11]),
            commit_seq: None,
            ack_deadline: None,
        });

        // Uncorrelated stale AssetAck during StreamingChunks (even with OOB next_offset & ok: false!)
        // MUST be ignored without aborting the active transfer!
        handle_writer_asset_ack(
            Some(999),
            &AssetAck {
                hash16: [0xAB; 16],
                next_offset: 9999,
                ok: false,
                err: Some("stale".to_owned()),
            },
            &mut active,
            &mut sched,
            &known,
        );
        assert!(
            active.is_some(),
            "uncorrelated OOB/error ACK during StreamingChunks must not abort upload"
        );

        // Transition to AwaitingCommitAck and enqueue an orphaned chunk + Control toast
        let mut active = Some(ActiveAssetUpload {
            asset: Arc::clone(&asset),
            phase: AssetUploadPhase::AwaitingCommitAck,
            start_seq: Some(10),
            chunk_seqs: VecDeque::new(),
            commit_seq: Some(15),
            ack_deadline: None,
        });
        sched
            .enqueue(
                Lane::Bulk,
                Payload::AssetPutChunk(AssetPutChunk {
                    hash16: [0xAB; 16],
                    offset: 0,
                    data: vec![1, 2, 3],
                }),
            )
            .expect("enqueue bulk");
        sched
            .enqueue(
                Lane::Control,
                Payload::Toast(Toast {
                    message: "keep".to_owned(),
                    duration_ms: 1000,
                }),
            )
            .expect("enqueue control");

        // Final-chunk ACK with seq=14 (!= commit_seq=15) MUST NOT spoof commit confirmation
        // even if it also carries OOB next_offset!
        handle_writer_asset_ack(
            Some(14),
            &AssetAck {
                hash16: [0xAB; 16],
                next_offset: 100,
                ok: true,
                err: None,
            },
            &mut active,
            &mut sched,
            &known,
        );
        assert!(
            active.is_some(),
            "uncorrelated chunk ACK must not complete commit"
        );
        assert!(!known.lock().unwrap().contains(&[0xAB; 16]));

        // Correlated commit ACK with OOB next_offset (101 > 100) MUST abort & purge Bulk while keeping Control!
        handle_writer_asset_ack(
            Some(15),
            &AssetAck {
                hash16: [0xAB; 16],
                next_offset: 101,
                ok: true,
                err: None,
            },
            &mut active,
            &mut sched,
            &known,
        );
        assert!(active.is_none());
        assert!(!known.lock().unwrap().contains(&[0xAB; 16]));
        assert_eq!(sched.pending_len(Lane::Bulk), 0);
        assert_eq!(sched.pending_len(Lane::Control), 1);
    }

    #[test]
    fn provision_net_ack_correlation_enforces_single_flight_and_seq_match() {
        let mut sched: PriorityScheduler<Payload> = PriorityScheduler::new(16, 16);
        let mut in_flight: Option<InFlightProvision> = None;

        let req1 = ProvisionNet {
            wifi_ssid: Some("LabNet".to_owned()),
            wifi_pass: Some("secret".to_owned()),
            hub_wss_url: None,
            hub_cert_pem: None,
            hub_cert_sha256: None,
            psk: None,
        };
        let (tx1, mut rx1) = oneshot::channel();
        start_provision_net("deck-1".to_owned(), req1, tx1, &mut in_flight, &mut sched);
        assert!(in_flight.is_some());
        assert_eq!(sched.pending_len(Lane::Control), 1);

        // Second concurrent provisioning request MUST fail with ProvisionBusy
        let req2 = ProvisionNet {
            wifi_ssid: Some("LabNet2".to_owned()),
            wifi_pass: None,
            hub_wss_url: None,
            hub_cert_pem: None,
            hub_cert_sha256: None,
            psk: None,
        };
        let (tx2, mut rx2) = oneshot::channel();
        start_provision_net("deck-1".to_owned(), req2, tx2, &mut in_flight, &mut sched);
        assert_eq!(
            rx2.try_recv().expect("busy reply"),
            Err(SessionControlError::ProvisionBusy("deck-1".to_owned()))
        );

        // Uncorrelated ACK before transmit (sent_seq is None) MUST be ignored
        handle_writer_provision_net_ack(
            Some(42),
            ProvisionNetAck {
                ok: true,
                wifi_configured: true,
                wss_configured: false,
                err: None,
                wifi_ip: None,
            },
            &mut in_flight,
        );
        assert!(in_flight.is_some());

        // Simulate transmit at seq=42
        let mut credits = CreditWindow::new(FlowConfig::default()).expect("flow cfg");
        let (_, payload) = sched.pop_next_sendable(&mut credits).expect("pop");
        record_provision_frame_transmitted(&payload, 42, &mut in_flight);

        // Stale ACK with wrong seq=41 MUST be ignored
        handle_writer_provision_net_ack(
            Some(41),
            ProvisionNetAck {
                ok: false,
                wifi_configured: false,
                wss_configured: false,
                err: Some("stale".to_owned()),
                wifi_ip: None,
            },
            &mut in_flight,
        );
        assert!(in_flight.is_some());

        // Matching ACK with seq=42 completes the request and clears in_flight
        let expected_ack = ProvisionNetAck {
            ok: true,
            wifi_configured: true,
            wss_configured: true,
            err: None,
            wifi_ip: Some("192.168.0.50".to_owned()),
        };
        handle_writer_provision_net_ack(Some(42), expected_ack.clone(), &mut in_flight);
        assert!(in_flight.is_none());
        assert_eq!(rx1.try_recv().expect("ok reply"), Ok(expected_ack));
    }

    #[test]
    fn expire_and_prune_in_flight_provision_purges_unsent_frame_preserving_other_control() {
        let mut sched: PriorityScheduler<Payload> = PriorityScheduler::new(16, 16);
        let mut in_flight: Option<InFlightProvision> = None;

        // Enqueue a regular Control Toast alongside an unsent ProvisionNet
        sched
            .enqueue(
                Lane::Control,
                Payload::Toast(Toast {
                    message: "keep-me".to_owned(),
                    duration_ms: 1000,
                }),
            )
            .expect("enqueue toast");

        let req = ProvisionNet {
            wifi_ssid: Some("UnsentNet".to_owned()),
            wifi_pass: Some("secret".to_owned()),
            hub_wss_url: None,
            hub_cert_pem: None,
            hub_cert_sha256: None,
            psk: None,
        };
        let (tx, mut rx) = oneshot::channel();
        start_provision_net("deck-1".to_owned(), req, tx, &mut in_flight, &mut sched);
        assert_eq!(sched.pending_len(Lane::Control), 2);

        // Expire before transmit (sent_seq is None) -> purges ProvisionNet, keeps Toast
        expire_in_flight_provision(&mut in_flight, &mut sched);
        assert!(in_flight.is_none());
        assert_eq!(
            rx.try_recv().expect("timeout reply"),
            Err(SessionControlError::ProvisionTimeout("deck-1".to_owned()))
        );
        assert_eq!(sched.pending_len(Lane::Control), 1);
        let mut credits = CreditWindow::new(FlowConfig::default()).expect("flow cfg");
        let (_, remaining) = sched
            .pop_next_sendable(&mut credits)
            .expect("toast preserved");
        assert!(matches!(remaining, Payload::Toast(_)));

        // Caller dropping reply_rx before transmit -> prune clears slot & purges unsent frame
        sched
            .enqueue(
                Lane::Control,
                Payload::Toast(Toast {
                    message: "keep-me-2".to_owned(),
                    duration_ms: 1000,
                }),
            )
            .expect("enqueue toast 2");
        let req2 = ProvisionNet {
            wifi_ssid: Some("DroppedCaller".to_owned()),
            wifi_pass: None,
            hub_wss_url: None,
            hub_cert_pem: None,
            hub_cert_sha256: None,
            psk: None,
        };
        let (tx2, rx2) = oneshot::channel();
        start_provision_net("deck-1".to_owned(), req2, tx2, &mut in_flight, &mut sched);
        assert_eq!(sched.pending_len(Lane::Control), 2);
        drop(rx2);

        prune_closed_in_flight_provision(&mut in_flight, &mut sched);
        assert!(in_flight.is_none());
        assert_eq!(sched.pending_len(Lane::Control), 1);
        let (_, remaining2) = sched
            .pop_next_sendable(&mut credits)
            .expect("toast 2 preserved");
        assert!(matches!(remaining2, Payload::Toast(_)));
    }

    #[test]
    fn split_widget_deltas_by_frame_budget_keeps_24_large_media_deltas_under_4096_bytes() {
        let deltas: Vec<WidgetDelta> = (0..24)
            .map(|i| WidgetDelta {
                widget_id: format!("media_card_long_widget_identifier_{i:02}"),
                label: Some("A".repeat(80)),
                sublabel: Some("B".repeat(60)),
                bg_rgb: Some(0x001E_293B),
                fg_rgb: Some(0x00F8_FAFC),
                value: Some(500),
                sparkline_push: None,
                img_hash16: Some([u8::try_from(i + 1).expect("idx"); 16]),
                active: Some(true),
                visible: Some(true),
                enabled: Some(true),
            })
            .collect();

        let batches = split_widget_deltas_by_frame_budget(7, deltas);
        assert!(
            batches.len() >= 2,
            "expected large burst to split across frames"
        );
        let total: usize = batches.iter().map(Vec::len).sum();
        assert_eq!(total, 24);

        for (idx, batch) in batches.into_iter().enumerate() {
            let env = Envelope::new(
                u64::try_from(idx + 1).expect("seq"),
                None,
                Payload::WidgetPatch(WidgetPatch {
                    base_rev: 7,
                    patch_seq: u64::try_from(idx + 1).expect("patch_seq"),
                    deltas: batch,
                    active_tab_id: None,
                }),
            );
            let encoded = encode_envelope(&env).expect("every split patch must encode cleanly");
            assert!(
                encoded.len() <= MAX_CBOR_PAYLOAD,
                "encoded length {} exceeds MAX_CBOR_PAYLOAD {}",
                encoded.len(),
                MAX_CBOR_PAYLOAD
            );
        }
    }

    #[test]
    fn queue_missing_asset_hashes_caps_at_64_leaving_headroom_for_queue_scene() {
        let token = crate::config::ApiToken::new("test-queue-scene-cap-token-012345").expect("tok");
        let cfg = HubConfig::new(token);
        let state = HubState::new(
            cfg,
            Arc::new(TargetRegistry::new()),
            crate::scene::default_phase1b_scene(),
        )
        .expect("hub state");
        let mut hashes = Vec::new();
        for i in 0..144u32 {
            let hash16 = state
                .resolve_icon_sync("play", 0x0010_0000 + i, 24, 20)
                .expect("resolve icon");
            hashes.push(hash16);
        }

        let known = Arc::new(Mutex::new(KnownAssetsLru::default()));
        let (writer_tx, mut writer_rx) = mpsc::channel(WRITER_CHANNEL_CAPACITY);
        queue_missing_asset_hashes(&state, hashes, &known, &writer_tx);

        // Writer channel still has ample headroom for QueueScene without blocking or dropping.
        writer_tx
            .try_send(WriterCommand::QueueScene(Vec::new()))
            .expect("QueueScene must never be starved by large scene icon counts");

        let mut asset_cmds = 0usize;
        let mut scene_cmds = 0usize;
        while let Ok(cmd) = writer_rx.try_recv() {
            match cmd {
                WriterCommand::QueueAsset(_) => asset_cmds += 1,
                WriterCommand::QueueScene(_) => scene_cmds += 1,
                _ => {}
            }
        }
        assert_eq!(asset_cmds, MAX_PENDING_ASSETS_PER_SESSION);
        assert_eq!(scene_cmds, 1);
    }

    fn make_test_hub_state() -> Arc<HubState> {
        let token =
            crate::config::ApiToken::new("test-overlay-token-0123456789abcdef").expect("tok");
        let cfg = HubConfig::new(token);
        Arc::new(
            HubState::new(
                cfg,
                Arc::new(TargetRegistry::new()),
                crate::scene::default_phase1b_scene(),
            )
            .expect("hub state"),
        )
    }

    fn register_mock_session_with_caps(
        state: &HubState,
        device_id: &str,
        negotiated_caps: u64,
    ) -> mpsc::Receiver<SessionControl> {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(SESSION_CTRL_CHANNEL_CAPACITY);
        let session_id = state.allocate_session_id();
        let _ = state.register_active_session(
            device_id,
            ActiveSessionHandle {
                session_id,
                transport: ActiveTransport::Usb,
                port_name: None,
                fw_version: "test".to_owned(),
                screen_w: 800,
                screen_h: 480,
                negotiated_caps,
                scene_profile: DEFAULT_PROFILE_ID.to_owned(),
                applied_scene_rev: Some(1),
                ctrl_tx,
                cancel: CancellationToken::new(),
            },
        );
        ctrl_rx
    }

    fn register_mock_session(state: &HubState, device_id: &str) -> mpsc::Receiver<SessionControl> {
        register_mock_session_with_caps(state, device_id, u64::from(CAP_OVERLAY_MODAL))
    }

    #[test]
    fn sanitize_overlay_show_normalizes_text_clamps_timeout_and_validates_bounds() {
        let raw = OverlayShow {
            overlay_id: "rex_agents_picker".to_owned(),
            title: "\u{201C}Rex\u{201D} \u{2014} Agents".to_owned(),
            subtitle: Some("   ".to_owned()),
            items: vec![openplaten_protocol::OverlayItem {
                id: "block:1".to_owned(),
                label: "Caf\u{00E9} agent".to_owned(),
                sublabel: Some("Waiting\u{2026}".to_owned()),
                badge: Some(String::new()),
                accent_rgb: Some(0x00F5_9E0B),
                disabled: Some(false),
            }],
            timeout_ms: Some(120_000),
        };
        let sanitized = HubState::sanitize_overlay_show(raw).expect("valid overlay");
        assert_eq!(sanitized.title, "\"Rex\" - Agents");
        assert_eq!(sanitized.subtitle, None);
        assert_eq!(sanitized.items[0].label, "Cafe agent");
        assert_eq!(sanitized.items[0].sublabel.as_deref(), Some("Waiting..."));
        assert_eq!(sanitized.items[0].badge, None);
        assert_eq!(sanitized.timeout_ms, Some(MAX_OVERLAY_TIMEOUT_MS));

        // Reject empty overlay_id, control chars, 0 items, 13 items, invalid accent
        let mut bad_id = sanitized.clone();
        bad_id.overlay_id = String::new();
        assert!(HubState::sanitize_overlay_show(bad_id).is_err());

        let mut ctrl_id = sanitized.clone();
        ctrl_id.overlay_id = "bad\nid".to_owned();
        assert!(HubState::sanitize_overlay_show(ctrl_id).is_err());

        let mut empty_items = sanitized.clone();
        empty_items.items.clear();
        assert!(HubState::sanitize_overlay_show(empty_items).is_err());

        let mut too_many = sanitized.clone();
        too_many.items = (0..13)
            .map(|i| openplaten_protocol::OverlayItem {
                id: format!("i{i}"),
                label: format!("Item {i}"),
                sublabel: None,
                badge: None,
                accent_rgb: None,
                disabled: None,
            })
            .collect();
        assert!(HubState::sanitize_overlay_show(too_many).is_err());

        let mut bad_rgb = sanitized;
        bad_rgb.items[0].accent_rgb = Some(0x0100_0000);
        assert!(HubState::sanitize_overlay_show(bad_rgb).is_err());
    }

    #[tokio::test]
    async fn overlay_broadcast_targeted_send_and_dismiss_reach_connected_sessions() {
        let state = make_test_hub_state();
        let mut rx_a = register_mock_session(&state, "deck-a");
        let mut rx_b = register_mock_session(&state, "deck-b");

        let ov = OverlayShow {
            overlay_id: "pick".to_owned(),
            title: "Choose".to_owned(),
            subtitle: Some("2 items".to_owned()),
            items: vec![openplaten_protocol::OverlayItem {
                id: "one".to_owned(),
                label: "One".to_owned(),
                sublabel: None,
                badge: Some("WAIT".to_owned()),
                accent_rgb: Some(0x00F5_9E0B),
                disabled: None,
            }],
            timeout_ms: Some(10_000),
        };
        assert_eq!(
            state.broadcast_overlay_show(ov.clone()).expect("broadcast"),
            2
        );
        assert!(matches!(
            rx_a.try_recv().expect("deck-a"),
            SessionControl::SendOverlayShow(_)
        ));
        assert!(matches!(
            rx_b.try_recv().expect("deck-b"),
            SessionControl::SendOverlayShow(_)
        ));

        state
            .send_overlay_show_to_device("deck-a", ov.clone())
            .expect("send deck-a");
        assert!(matches!(
            rx_a.try_recv().expect("deck-a targeted"),
            SessionControl::SendOverlayShow(_)
        ));
        assert!(rx_b.try_recv().is_err());
        assert!(matches!(
            state.send_overlay_show_to_device("deck-missing", ov),
            Err(SessionControlError::DeviceOffline(_))
        ));

        assert_eq!(state.broadcast_overlay_dismiss(Some("pick".to_owned())), 2);
        assert!(matches!(
            rx_a.try_recv().expect("dismiss a"),
            SessionControl::SendOverlayDismiss(OverlayDismiss {
                overlay_id: Some(ref id),
            }) if id == "pick"
        ));
        assert!(matches!(
            rx_b.try_recv().expect("dismiss b"),
            SessionControl::SendOverlayDismiss(OverlayDismiss {
                overlay_id: Some(ref id),
            }) if id == "pick"
        ));
    }

    #[tokio::test]
    async fn overlay_targeting_capability_gate_and_rate_limit() {
        use openplaten_lua::{LuaErrorCode, LuaHostBridge};

        let state = make_test_hub_state();
        let bridge = crate::lua_bridge::HubLuaBridge::new(Arc::clone(&state));
        let ov = OverlayShow {
            overlay_id: "pick".to_owned(),
            title: "Choose".to_owned(),
            subtitle: None,
            items: vec![openplaten_protocol::OverlayItem {
                id: "one".to_owned(),
                label: "One".to_owned(),
                sublabel: None,
                badge: None,
                accent_rgb: None,
                disabled: None,
            }],
            timeout_ms: Some(10_000),
        };

        // 0 capable decks -> bridge returns HostOffline instead of false Ok
        let empty_err = bridge
            .show_overlay(None, true, ov.clone())
            .await
            .expect_err("no capable decks");
        assert_eq!(empty_err.code, LuaErrorCode::HostOffline);

        let mut rx_a = register_mock_session(&state, "deck-a");
        let mut rx_b = register_mock_session(&state, "deck-b");
        let mut rx_old = register_mock_session_with_caps(&state, "deck-old", 0);

        // Targeted show -> ONLY deck-a receives it
        bridge
            .show_overlay(Some("deck-a"), false, ov.clone())
            .await
            .expect("targeted deck-a");
        assert!(matches!(
            rx_a.try_recv().expect("deck-a got show"),
            SessionControl::SendOverlayShow(_)
        ));
        assert!(rx_b.try_recv().is_err());
        assert!(rx_old.try_recv().is_err());

        // Broadcast -> deck-a and deck-b receive it; deck-old lacking CAP_OVERLAY_MODAL skipped
        bridge
            .show_overlay(Some("deck-a"), true, ov.clone())
            .await
            .expect("broadcast");
        assert!(matches!(
            rx_a.try_recv().expect("deck-a got broadcast"),
            SessionControl::SendOverlayShow(_)
        ));
        assert!(matches!(
            rx_b.try_recv().expect("deck-b got broadcast"),
            SessionControl::SendOverlayShow(_)
        ));
        assert!(rx_old.try_recv().is_err());

        // Targeted show to deck-old -> Unsupported
        assert!(matches!(
            state.send_overlay_show_to_device("deck-old", ov.clone()),
            Err(SessionControlError::Unsupported(_))
        ));

        // Targeted dismiss -> ONLY deck-a; broadcast dismiss -> deck-a & deck-b (skips deck-old)
        bridge
            .dismiss_overlay(Some("deck-a"), false, Some("pick".to_owned()))
            .await
            .expect("targeted dismiss");
        assert!(matches!(
            rx_a.try_recv().expect("deck-a got dismiss"),
            SessionControl::SendOverlayDismiss(_)
        ));
        assert!(rx_b.try_recv().is_err());
        assert_eq!(state.broadcast_overlay_dismiss(Some("pick".to_owned())), 2);
        assert!(rx_a.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());
        assert!(rx_old.try_recv().is_err());

        // Rate limit: deck-b already received 1 broadcast -> 4 more succeed, 6th fails RateLimited
        for _ in 0..(MAX_OVERLAY_SHOWS_PER_WINDOW - 1) {
            state
                .send_overlay_show_to_device("deck-b", ov.clone())
                .expect("within window");
        }
        assert!(matches!(
            state.send_overlay_show_to_device("deck-b", ov),
            Err(SessionControlError::RateLimited(_))
        ));
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn inbound_overlay_select_and_long_press_dispatch_to_lua() {
        let state = make_test_hub_state();
        let session_id = {
            let _rx = register_mock_session(&state, "deck-lua");
            state
                .sessions
                .lock()
                .expect("lock")
                .active
                .get("deck-lua")
                .expect("handle")
                .session_id
        };
        let bridge = Arc::new(crate::lua_bridge::HubLuaBridge::new(Arc::clone(&state)));
        let sup = Arc::new(
            LuaSupervisor::spawn(openplaten_lua::LuaRuntimeConfig::default(), bridge)
                .expect("spawn lua"),
        );
        let script = r#"
            deck:on_modal("rex_picker", function(ctx, sel)
                ctx:state():set("last_sel", sel.id .. ":" .. tostring(sel.index) .. ":" .. tostring(sel.zero_index))
                return { ok = true }
            end)
            deck:on("btn_rex_focus", { events = { "short_click", "long_press" } }, function(ctx, ev)
                local k = ev.kind or ctx:meta().event_kind or "none"
                if k == "short_click" then
                    ctx:state():set("last_short_click", k)
                else
                    ctx:state():set("last_event_kind", k)
                end
                return { ok = true }
            end)
        "#;
        let report = sup
            .load_or_reload_script("overlay_roundtrip", script)
            .await
            .expect("load script");
        state.attach_lua_supervisor(Arc::clone(&sup), &[report]);

        let (writer_tx, _writer_rx) = mpsc::channel(16);
        let (ack_tx, _ack_rx) = mpsc::channel(16);
        let known_assets = Arc::new(Mutex::new(KnownAssetsLru::default()));
        let mut active_rev = state.scene_snapshot().revision;
        let mut applied_rev = Some(active_rev);
        let mut dedup = EventDeduplicator::new(16);
        let mut active_interactions = HashMap::new();

        // Dispatch Payload::OverlaySelect through the exact inbound envelope handler
        let sel_env = Envelope::new(
            5,
            None,
            Payload::OverlaySelect(openplaten_protocol::OverlaySelect {
                overlay_id: "rex_picker".to_owned(),
                item_id: "block:abc123".to_owned(),
                index: 2,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-lua",
            session_id,
            DEFAULT_PROFILE_ID,
            sel_env,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;

        // Dispatch InputKind::LongPress through the exact inbound envelope handler
        let lp_env = Envelope::new(
            6,
            None,
            Payload::InputEvent(InputEvent {
                widget_id: "btn_rex_focus".to_owned(),
                kind: InputKind::LongPress,
                value: None,
                event_id: 101,
                scene_revision: active_rev,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-lua",
            session_id,
            DEFAULT_PROFILE_ID,
            lp_env,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;

        // Dispatch InputKind::ShortClick through the exact inbound envelope handler
        let sc_env = Envelope::new(
            7,
            None,
            Payload::InputEvent(InputEvent {
                widget_id: "btn_rex_focus".to_owned(),
                kind: InputKind::ShortClick,
                value: None,
                event_id: 102,
                scene_revision: active_rev,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-lua",
            session_id,
            DEFAULT_PROFILE_ID,
            sc_env,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;

        let mut got_sel = None;
        let mut got_kind = None;
        let mut got_sc = None;
        for _ in 0..40 {
            got_sel = sup
                .state_store()
                .get("overlay_roundtrip", "last_sel")
                .map(|(_, v)| v);
            got_kind = sup
                .state_store()
                .get("overlay_roundtrip", "last_event_kind")
                .map(|(_, v)| v);
            got_sc = sup
                .state_store()
                .get("overlay_roundtrip", "last_short_click")
                .map(|(_, v)| v);
            if got_sel.is_some() && got_kind.is_some() && got_sc.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(got_sel, Some(serde_json::json!("block:abc123:3:2")));
        assert_eq!(got_kind, Some(serde_json::json!("long_press")));
        assert_eq!(got_sc, Some(serde_json::json!("short_click")));

        if let Ok(mut guard) = state.lua_dispatch.write() {
            *guard = None;
        }
        Arc::try_unwrap(sup)
            .ok()
            .expect("unique sup arc")
            .shutdown()
            .await;
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn profiles_isolation_reassignment_display_power_and_restart_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "openplaten-hub-profiles-session-{}",
            Uuid::new_v4()
        ));
        let store = Arc::new(HubStore::new(dir.clone()).expect("store"));
        let psk_a = Psk::new(vec![0x21u8; 32]).expect("psk_a");
        let psk_b = Psk::new(vec![0x22u8; 32]).expect("psk_b");
        let psk_c = Psk::new(vec![0x23u8; 32]).expect("psk_c");
        let mut cfg = HubConfig::new(crate::config::ApiToken::generate());
        cfg.paired_devices = vec![
            PairedDevice::new("deck-a", psk_a, "Deck A").expect("a"),
            PairedDevice::new("deck-b", psk_b, "Deck B").expect("b"),
            PairedDevice::new("deck-c", psk_c, "Deck C").expect("c"),
        ];

        let state = Arc::new(
            HubState::with_store(
                cfg.clone(),
                Arc::new(TargetRegistry::new()),
                crate::scene::default_phase1b_scene(),
                Some(Arc::clone(&store)),
            )
            .expect("hub state"),
        );

        // Create profile "7b-studio" cloned from "default"
        let created = state
            .create_profile("7b-studio", Some("7B Studio"), None)
            .await
            .expect("create profile");
        assert_eq!(created.id, "7b-studio");
        assert_eq!(created.name, "7B Studio");
        assert_eq!(created.revision, 1);
        assert!(!created.is_default);
        assert!(store.scenes_dir().join("7b-studio.json").exists());

        // Assign deck-a and deck-b to "7b-studio", keep deck-c on "default"
        assert_eq!(
            state
                .set_device_profile("deck-a", Some("7b-studio"))
                .expect("assign a"),
            "7b-studio"
        );
        assert_eq!(
            state
                .set_device_profile("deck-b", Some("7b-studio"))
                .expect("assign b"),
            "7b-studio"
        );

        // Configure custom display power on deck-a
        let power_a = DeviceDisplayPowerConfig {
            mode: crate::store::DisplaySleepMode::DimOnly,
            brightness_pct: 70,
            idle_dim_pct: 15,
            dim_timeout_s: 20,
            blank_timeout_s: 180,
        };
        assert!(
            !state
                .set_device_display_power("deck-a", power_a)
                .expect("set power offline")
        );

        // Calling pair_device to rename deck-a must preserve scene_profile and display_power!
        state
            .pair_device("deck-a", Some("Studio Deck A"), None)
            .expect("rename deck-a");
        assert_eq!(state.device_profile_id("deck-a"), "7b-studio");
        assert_eq!(state.device_display_power("deck-a"), power_a);

        // Simulate reload from disk into a fresh HubState
        let reloaded = Arc::new(
            HubState::with_store(
                cfg,
                Arc::new(TargetRegistry::new()),
                crate::scene::default_phase1b_scene(),
                Some(Arc::clone(&store)),
            )
            .expect("reloaded state"),
        );
        assert!(reloaded.has_profile("7b-studio"));
        assert_eq!(reloaded.device_profile_id("deck-a"), "7b-studio");
        assert_eq!(reloaded.device_profile_id("deck-b"), "7b-studio");
        assert_eq!(reloaded.device_profile_id("deck-c"), "default");
        assert_eq!(reloaded.device_display_power("deck-a"), power_a);

        // Register mock active sessions: deck-a & deck-b share "7b-studio", deck-c on "default"
        let (tx_a, mut rx_a) = mpsc::channel(16);
        let (tx_b, mut rx_b) = mpsc::channel(16);
        let (tx_c, mut rx_c) = mpsc::channel(16);
        for (dev, sid, prof, tx) in [
            ("deck-a", 1, "7b-studio", tx_a),
            ("deck-b", 2, "7b-studio", tx_b),
            ("deck-c", 3, "default", tx_c),
        ] {
            let _ = reloaded.register_active_session(
                dev,
                ActiveSessionHandle {
                    session_id: sid,
                    transport: ActiveTransport::Wifi,
                    port_name: None,
                    fw_version: "1.0.0".to_owned(),
                    screen_w: 1024,
                    screen_h: 600,
                    negotiated_caps: HUB_SUPPORTED_CAPS,
                    scene_profile: prof.to_owned(),
                    applied_scene_rev: Some(1),
                    ctrl_tx: tx,
                    cancel: CancellationToken::new(),
                },
            );
        }

        // Grouping check: 2 decks sharing "7b-studio", 1 deck on "default"
        let by_prof = reloaded.active_applied_sessions_by_profile();
        assert_eq!(by_prof.len(), 2);
        assert_eq!(by_prof["7b-studio"].len(), 2);
        assert_eq!(by_prof["default"].len(), 1);

        // Editing "7b-studio" bumps its revision to 2 and notifies ONLY deck-a & deck-b!
        let mut studio_scene = (*reloaded
            .profile_scene_snapshot("7b-studio")
            .expect("studio scene"))
        .clone();
        studio_scene.name = "7B Studio v2".to_owned();
        let updated_studio = reloaded
            .update_profile_scene_and_broadcast("7b-studio", studio_scene)
            .await
            .expect("update studio");
        assert_eq!(updated_studio.revision, 2);
        assert_eq!(reloaded.scene_snapshot().revision, 1);
        assert!(matches!(rx_a.try_recv(), Ok(SessionControl::PushScene)));
        assert!(matches!(rx_b.try_recv(), Ok(SessionControl::PushScene)));
        assert!(
            rx_c.try_recv().is_err(),
            "deck-c on default must NOT get studio push"
        );

        // broadcast_widget_patch tags each profile group with its own scene revision!
        let sent = reloaded.broadcast_widget_patch(&[WidgetDelta {
            widget_id: "clock_time".to_owned(),
            label: Some("12:34".to_owned()),
            sublabel: None,
            bg_rgb: None,
            fg_rgb: None,
            value: None,
            sparkline_push: None,
            img_hash16: None,
            active: None,
            visible: None,
            enabled: None,
        }]);
        assert_eq!(sent, 3);
        match rx_a.try_recv() {
            Ok(SessionControl::SendWidgetPatch(p)) => assert_eq!(p.base_rev, 2),
            other => panic!("expected studio patch rev 2, got {other:?}"),
        }
        match rx_b.try_recv() {
            Ok(SessionControl::SendWidgetPatch(p)) => assert_eq!(p.base_rev, 2),
            other => panic!("expected studio patch rev 2, got {other:?}"),
        }
        match rx_c.try_recv() {
            Ok(SessionControl::SendWidgetPatch(p)) => assert_eq!(p.base_rev, 1),
            other => panic!("expected default patch rev 1, got {other:?}"),
        }

        // Updating display power on connected deck-a pushes exact 5 synthetic deltas immediately!
        let pushed = reloaded
            .set_device_display_power("deck-a", power_a)
            .expect("push power online");
        assert!(pushed);
        match rx_a.try_recv() {
            Ok(SessionControl::SendWidgetPatch(p)) => {
                let pairs: Vec<(&str, Option<i32>)> = p
                    .deltas
                    .iter()
                    .map(|d| (d.widget_id.as_str(), d.value))
                    .collect();
                assert_eq!(
                    pairs,
                    vec![
                        ("__brightness", Some(70)),
                        ("__dim_timeout_s", Some(20)),
                        ("__blank_timeout_s", Some(180)),
                        ("__idle_dim_pct", Some(15)),
                        ("__display_sleep_mode", Some(1)),
                    ]
                );
            }
            other => panic!("expected display power WidgetPatch, got {other:?}"),
        }

        // SceneApplied automatically pushes persisted display_power right after apply!
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let (ack_tx, _ack_rx) = mpsc::channel(16);
        let known_assets = Arc::new(Mutex::new(KnownAssetsLru::default()));
        let mut active_rev = 2u64;
        let mut applied_rev = None;
        let mut dedup = EventDeduplicator::new(16);
        let mut active_interactions = HashMap::new();
        handle_inbound_envelope(
            &reloaded,
            "deck-a",
            1,
            "7b-studio",
            Envelope::new(
                9,
                None,
                Payload::SceneApplied(openplaten_protocol::SceneApplied {
                    rev: 2,
                    ok: true,
                    err: None,
                }),
            ),
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;
        match writer_rx.try_recv() {
            Ok(WriterCommand::Enqueue(Payload::WidgetPatch(p))) => {
                let ids: Vec<&str> = p.deltas.iter().map(|d| d.widget_id.as_str()).collect();
                assert_eq!(
                    ids,
                    vec![
                        "__brightness",
                        "__dim_timeout_s",
                        "__blank_timeout_s",
                        "__idle_dim_pct",
                        "__display_sleep_mode",
                    ]
                );
            }
            other => panic!("expected display_power WidgetPatch after SceneApplied, got {other:?}"),
        }

        // Deleting "7b-studio" reassigns deck-a & deck-b to "default" and sends SetProfile!
        let reassigned = reloaded
            .delete_profile("7b-studio")
            .await
            .expect("delete profile");
        assert_eq!(reassigned, vec!["deck-a".to_owned(), "deck-b".to_owned()]);
        assert!(!store.scenes_dir().join("7b-studio.json").exists());
        assert!(matches!(
            rx_a.try_recv(),
            Ok(SessionControl::SetProfile { ref profile_id }) if profile_id == "default"
        ));
        assert!(matches!(
            rx_b.try_recv(),
            Ok(SessionControl::SetProfile { ref profile_id }) if profile_id == "default"
        ));
        assert!(rx_c.try_recv().is_err());
        assert_eq!(reloaded.device_profile_id("deck-a"), "default");
        assert_eq!(reloaded.device_profile_id("deck-b"), "default");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_source_label_overlay_and_cycle_helpers_handle_multi_session_cases() {
        assert_eq!(format_media_source_label(None, 0), "No Media");
        assert_eq!(format_media_source_label(Some("Spotify"), 1), "Spotify");
        assert_eq!(format_media_source_label(Some("Spotify"), 3), "Spotify (3)");
        assert_eq!(format_media_source_label(Some("  "), 2), "Media (2)");

        let sessions = vec![
            MediaSessionInfo {
                source_id: "Spotify.exe".to_owned(),
                app_name: "Spotify".to_owned(),
                title: "Midnight City".to_owned(),
                artist: "M83".to_owned(),
                is_playing: false,
                is_selected: false,
            },
            MediaSessionInfo {
                source_id: "chrome.exe#1".to_owned(),
                app_name: "Chrome".to_owned(),
                title: "Lo\u{2019}Fi Beats".to_owned(),
                artist: "Radio".to_owned(),
                is_playing: true,
                is_selected: true,
            },
            MediaSessionInfo {
                source_id: "chrome.exe#2".to_owned(),
                app_name: "Chrome".to_owned(),
                title: "Podcast".to_owned(),
                artist: String::new(),
                is_playing: false,
                is_selected: false,
            },
        ];

        // Overlay when pinned to chrome.exe#1
        let ov = build_media_source_overlay(Some("chrome.exe#1"), &sessions);
        assert_eq!(ov.overlay_id, MEDIA_SOURCE_OVERLAY_ID);
        assert_eq!(ov.items.len(), 4);
        assert_eq!(ov.items[0].id, MEDIA_SOURCE_AUTO_ITEM_ID);
        assert_eq!(ov.items[0].badge.as_deref(), Some("AUTO"));
        assert_eq!(ov.items[0].accent_rgb, None);
        assert_eq!(ov.items[1].id, "Spotify.exe");
        assert_eq!(ov.items[1].label, "Spotify");
        assert_eq!(ov.items[1].sublabel.as_deref(), Some("Midnight City - M83"));
        assert_eq!(ov.items[1].badge.as_deref(), Some("PAUSE"));
        assert_eq!(ov.items[2].id, "chrome.exe#1");
        assert_eq!(ov.items[2].label, "Chrome #1");
        assert_eq!(ov.items[2].sublabel.as_deref(), Some("Lo'Fi Beats - Radio"));
        assert_eq!(ov.items[2].badge.as_deref(), Some("PLAY*"));
        assert_eq!(ov.items[2].accent_rgb, Some(0x0038_BDF8));
        assert_eq!(ov.items[3].label, "Chrome #2");
        assert_eq!(ov.items[3].sublabel.as_deref(), Some("Podcast"));

        // Sanitizer accepts generated overlay cleanly
        HubState::sanitize_overlay_show(ov).expect("media source overlay passes sanitization");

        // Empty sessions overlay still provides Auto + helpful subtitle
        let empty_ov = build_media_source_overlay(None, &[]);
        assert_eq!(empty_ov.items.len(), 1);
        assert_eq!(empty_ov.items[0].badge.as_deref(), Some("ACTIVE"));
        assert_eq!(
            empty_ov.subtitle.as_deref(),
            Some("No active media sessions found")
        );

        // Cap at MAX_OVERLAY_ITEMS (12 = 1 Auto + 11 sessions)
        let many: Vec<MediaSessionInfo> = (0..15)
            .map(|i| MediaSessionInfo {
                source_id: format!("app{i}.exe"),
                app_name: format!("App{i}"),
                title: "T".to_owned(),
                artist: "A".to_owned(),
                is_playing: false,
                is_selected: false,
            })
            .collect();
        let capped = build_media_source_overlay(None, &many);
        assert_eq!(capped.items.len(), MAX_OVERLAY_ITEMS);

        // Cycling order: Auto -> s0 -> s1 -> s2 -> Auto
        assert_eq!(
            next_media_source_id(None, &sessions),
            Some("Spotify.exe".to_owned())
        );
        assert_eq!(
            next_media_source_id(Some("Spotify.exe"), &sessions),
            Some("chrome.exe#1".to_owned())
        );
        assert_eq!(next_media_source_id(Some("chrome.exe#2"), &sessions), None);
        assert_eq!(
            next_media_source_id(Some("gone.exe"), &sessions),
            Some("Spotify.exe".to_owned())
        );
        assert_eq!(next_media_source_id(None, &[]), None);

        // eval_binding & live_bindings expose media.source
        let snap = LiveStateSnapshot {
            media: LiveMediaState {
                source_app: Some("Chrome".to_owned()),
                source_label: Some("Chrome (3)".to_owned()),
                selected_source_id: Some("chrome.exe#1".to_owned()),
                sessions,
                ..LiveMediaState::default()
            },
            ..LiveStateSnapshot::default()
        };
        let b = eval_binding(&snap, "media.source").expect("media.source binding");
        assert_eq!(b.label.as_deref(), Some("Chrome (3)"));
        assert_eq!(b.active, Some(true));
        assert_eq!(b.value, Some(3));
        assert!(live_bindings(&snap).contains_key("media.source"));
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn select_media_source_action_and_overlay_select_dispatch_to_agent() {
        let state = make_test_hub_state();
        let policy = openplaten_agent::CapabilityPolicy {
            media_control: true,
            ..Default::default()
        };
        let mock_backend =
            openplaten_agent::MockOsBackend::new(openplaten_agent::TargetOs::Windows);
        let executor = openplaten_agent::AgentExecutor::new(mock_backend, policy);
        let target = Arc::new(crate::router::LocalAgentTarget::new("local-pc", executor));
        state
            .targets
            .register(Arc::clone(&target) as Arc<dyn crate::router::TargetAgent>);
        let _ = state.targets.set_active_target("local-pc");

        let sessions = vec![
            MediaSessionInfo {
                source_id: "Spotify.exe".to_owned(),
                app_name: "Spotify".to_owned(),
                title: "Song 1".to_owned(),
                artist: "Artist 1".to_owned(),
                is_playing: true,
                is_selected: true,
            },
            MediaSessionInfo {
                source_id: "TIDAL.exe".to_owned(),
                app_name: "Tidal".to_owned(),
                title: "Song 2".to_owned(),
                artist: "Artist 2".to_owned(),
                is_playing: false,
                is_selected: false,
            },
        ];
        state.set_media_sessions(None, sessions.clone());

        let mut rx_cap = register_mock_session(&state, "deck-cap");
        let (session_cap_id, _) = {
            let mut g = state.sessions.lock().expect("lock");
            let h = g.active.get_mut("deck-cap").expect("deck-cap");
            h.negotiated_caps |= CAP_OVERLAY_MODAL as u64;
            (h.session_id, h.negotiated_caps)
        };

        let (writer_tx, _writer_rx) = mpsc::channel(16);
        let (ack_tx, _ack_rx) = mpsc::channel(16);
        let known_assets = Arc::new(Mutex::new(KnownAssetsLru::default()));
        let rev = state.scene_snapshot().revision;
        let mut active_rev = rev;
        let mut applied_rev = Some(rev);
        let mut dedup = EventDeduplicator::new(16);
        let mut active_interactions = HashMap::new();

        // 1. Capable deck tapping btn_media_source receives OverlayShow
        let press_env = Envelope::new(
            1,
            None,
            Payload::InputEvent(InputEvent {
                widget_id: "btn_media_source".to_owned(),
                kind: InputKind::Press,
                event_id: 101,
                scene_revision: rev,
                value: None,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-cap",
            session_cap_id,
            DEFAULT_PROFILE_ID,
            press_env,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;
        match rx_cap.try_recv().expect("OverlayShow sent to deck-cap") {
            SessionControl::SendOverlayShow(ov) => {
                assert_eq!(ov.overlay_id, MEDIA_SOURCE_OVERLAY_ID);
                assert_eq!(ov.items.len(), 3);
                assert_eq!(ov.items[1].id, "Spotify.exe");
                assert_eq!(ov.items[2].id, "TIDAL.exe");
            }
            other => panic!("expected SendOverlayShow, got {other:?}"),
        }

        // 2. OverlaySelect pins TIDAL.exe, updates HubState, and emits toast
        let sel_env = Envelope::new(
            2,
            None,
            Payload::OverlaySelect(openplaten_protocol::OverlaySelect {
                overlay_id: MEDIA_SOURCE_OVERLAY_ID.to_owned(),
                item_id: "TIDAL.exe".to_owned(),
                index: 2,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-cap",
            session_cap_id,
            DEFAULT_PROFILE_ID,
            sel_env,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;
        assert_eq!(
            target.executor().backend().selected_media_source(),
            Some("TIDAL.exe".to_owned())
        );
        assert_eq!(
            state.media_sessions_snapshot().0.as_deref(),
            Some("TIDAL.exe")
        );
        match rx_cap.try_recv().expect("confirmation toast sent") {
            SessionControl::SendToast(t) => assert_eq!(t.message, "Media: Tidal"),
            other => panic!("expected SendToast, got {other:?}"),
        }

        // 3. OverlaySelect "__auto__" clears pin back to None
        let auto_env = Envelope::new(
            3,
            None,
            Payload::OverlaySelect(openplaten_protocol::OverlaySelect {
                overlay_id: MEDIA_SOURCE_OVERLAY_ID.to_owned(),
                item_id: MEDIA_SOURCE_AUTO_ITEM_ID.to_owned(),
                index: 0,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-cap",
            session_cap_id,
            DEFAULT_PROFILE_ID,
            auto_env,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;
        assert_eq!(target.executor().backend().selected_media_source(), None);
        assert_eq!(state.media_sessions_snapshot().0, None);
        match rx_cap.try_recv().expect("auto toast sent") {
            SessionControl::SendToast(t) => assert_eq!(t.message, "Media: Auto"),
            other => panic!("expected SendToast, got {other:?}"),
        }

        // 4. Deck WITHOUT CAP_OVERLAY_MODAL falls back to cycling to sessions[0]
        let mut rx_legacy = register_mock_session(&state, "deck-legacy");
        let session_legacy_id = {
            let mut g = state.sessions.lock().expect("lock");
            let h = g.active.get_mut("deck-legacy").expect("deck-legacy");
            h.negotiated_caps &= !(CAP_OVERLAY_MODAL as u64);
            h.session_id
        };
        let legacy_press = Envelope::new(
            1,
            None,
            Payload::InputEvent(InputEvent {
                widget_id: "btn_media_source".to_owned(),
                kind: InputKind::Press,
                event_id: 202,
                scene_revision: rev,
                value: None,
            }),
        );
        handle_inbound_envelope(
            &state,
            "deck-legacy",
            session_legacy_id,
            DEFAULT_PROFILE_ID,
            legacy_press,
            &writer_tx,
            &ack_tx,
            &known_assets,
            &mut active_rev,
            &mut applied_rev,
            &mut dedup,
            &mut active_interactions,
        )
        .await;
        assert_eq!(
            target.executor().backend().selected_media_source(),
            Some("Spotify.exe".to_owned())
        );
        match rx_legacy.try_recv().expect("cycle toast sent") {
            SessionControl::SendToast(t) => assert_eq!(t.message, "Media: Spotify"),
            other => panic!("expected SendToast, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn lua_ui_patch_media_art_resolves_targets_updates_live_state_and_queues_asset_first() {
        use openplaten_lua::{LuaErrorCode, LuaHostBridge, UploadImageOpts};

        let state = make_test_hub_state();
        let mut scene = crate::scene::default_phase1b_scene();
        scene.revision = 7;
        let mut art_widget = scene.tabs[0].widgets[0].clone();
        art_widget.id = "media_art_2".to_owned();
        art_widget.bind = Some(crate::scene::DataBinding::MediaArt);
        scene.tabs[0].widgets = vec![art_widget];
        state.set_scene(scene).expect("set scene");

        let mut rx = register_mock_session(&state, "deck-art");
        let bridge = crate::lua_bridge::HubLuaBridge::new(Arc::clone(&state));

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="14" fill="#f59e0b"/></svg>"##;
        let uploaded = bridge
            .upload_image(UploadImageOpts {
                url: None,
                bytes: Some(svg.to_vec()),
                width: Some(64),
                height: Some(64),
                fit: Some("cover".to_owned()),
                format: Some("rgb565a8".to_owned()),
                timeout_ms: None,
            })
            .await
            .expect("upload svg art");
        let expected_hash = crate::assets::parse_hash16_hex(&uploaded.hash16).expect("hash16");

        // Unknown hash must fail cleanly without modifying LiveMediaState or queueing patches
        let missing_err = bridge
            .ui_patch(
                "media.art",
                serde_json::json!({ "img_hash16": "ff".repeat(16) }),
            )
            .await
            .expect_err("unknown hash rejected");
        assert_eq!(missing_err.code, LuaErrorCode::ScriptError);
        assert!(rx.try_recv().is_err());

        // Valid hash updates LiveMediaState and patches media_art_2
        bridge
            .ui_patch(
                "media.art",
                serde_json::json!({ "img_hash16": uploaded.hash16 }),
            )
            .await
            .expect("patch media.art");

        assert_eq!(
            state.live_state_snapshot().media.art_hash16_hex.as_deref(),
            Some(uploaded.hash16.as_str())
        );

        let mut patch = match rx.try_recv().expect("received patch") {
            SessionControl::SendWidgetPatch(p) => p,
            other => panic!("expected SendWidgetPatch, got {other:?}"),
        };
        assert!(
            patch
                .deltas
                .iter()
                .any(|d| d.widget_id == "media_art_2" && d.img_hash16 == Some(expected_hash)),
            "expected media_art_2 delta with uploaded hash, got {:?}",
            patch.deltas
        );

        // Verify queue_missing_patch_assets queues QueueAsset strictly BEFORE WidgetPatch
        let (writer_tx, mut writer_rx) = mpsc::channel(8);
        let known_assets = Arc::new(Mutex::new(KnownAssetsLru::default()));
        queue_missing_patch_assets(&state, &mut patch, &known_assets, &writer_tx).await;
        writer_tx
            .try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)))
            .expect("enqueue patch");

        match writer_rx.try_recv().expect("first writer command") {
            WriterCommand::QueueAsset(asset) => assert_eq!(asset.hash16, expected_hash),
            other => panic!("expected QueueAsset first, got {other:?}"),
        }
        match writer_rx.try_recv().expect("second writer command") {
            WriterCommand::Enqueue(Payload::WidgetPatch(p)) => {
                assert!(
                    p.deltas.iter().any(
                        |d| d.widget_id == "media_art_2" && d.img_hash16 == Some(expected_hash)
                    )
                );
            }
            other => panic!("expected WidgetPatch second, got {other:?}"),
        }
    }
}
