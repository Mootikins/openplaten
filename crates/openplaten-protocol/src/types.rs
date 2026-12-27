//! Canonical integer-keyed CBOR wire types matching `protocol/schema.cddl` 1:1,
//! strict pre-decode CBOR structural validator, and semantic field validator.

use std::collections::HashSet;
use std::fmt;

use minicbor::decode::{Decoder, Error as DecodeError};
use minicbor::encode::{Encoder, Error as EncodeError, Write};
use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    ENTER_BOOTLOADER_MAGIC, MAX_ASSET_CHUNK, MAX_CBOR_PAYLOAD, MAX_DEVICE_ID_LEN,
    MAX_FW_VERSION_LEN, MAX_HUB_CERT_PEM_LEN, MAX_HUB_WSS_URL_LEN, MAX_LABEL_LEN, MAX_MESSAGE_LEN,
    MAX_NESTING_DEPTH, MAX_OVERLAY_BADGE_LEN, MAX_OVERLAY_ID_LEN, MAX_OVERLAY_ITEMS,
    MAX_OVERLAY_SUBTITLE_LEN, MAX_OVERLAY_TIMEOUT_MS, MAX_OVERLAY_TITLE_LEN, MAX_PATCHES_PER_FRAME,
    MAX_POSIX_TZ_LEN, MAX_PROVISION_PSK_LEN, MAX_SCENE_CHUNK, MAX_WIDGET_ID_LEN, MAX_WIFI_IP_LEN,
    MAX_WIFI_PASS_LEN, MAX_WIFI_SSID_LEN, MIN_PSK_LEN,
};

/// Errors produced while validating, encoding, or decoding CBOR protocol envelopes.
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// CBOR payload was empty.
    #[error("CBOR payload is empty")]
    EmptyPayload,

    /// CBOR payload exceeds `MAX_CBOR_PAYLOAD` (4096 bytes).
    #[error("CBOR payload length {len} exceeds maximum {max} bytes")]
    PayloadTooLarge { len: usize, max: usize },

    /// CBOR nesting depth exceeded `MAX_NESTING_DEPTH` (8).
    #[error("CBOR nesting depth exceeds maximum {max}")]
    NestingTooDeep { max: usize },

    /// Duplicate map key encountered in CBOR map.
    #[error("duplicate key in CBOR map")]
    DuplicateMapKey,

    /// Indefinite-length CBOR item encountered (disallowed by canonical CBOR).
    #[error("indefinite-length CBOR items are not permitted")]
    IndefiniteLengthNotAllowed,

    /// Trailing bytes remained after decoding a single top-level CBOR item.
    #[error("trailing {count} byte(s) after CBOR data item")]
    TrailingBytes { count: usize },

    /// Structurally invalid CBOR byte stream.
    #[error("malformed CBOR: {0}")]
    MalformedCbor(&'static str),

    /// `minicbor` decode failure.
    #[error("CBOR decode error: {0}")]
    Decode(#[from] DecodeError),

    /// `minicbor` encode failure.
    #[error("CBOR encode error: {0}")]
    Encode(String),

    /// Semantic field bound or invariant violation.
    #[error("invalid field `{field}`: {reason}")]
    Validation {
        field: &'static str,
        reason: &'static str,
    },
}

/// Flow-control priority lane (`0 = control`, `1 = bulk`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum Lane {
    /// Control, input, acks, telemetry, patches, and session management.
    #[n(0)]
    Control = 0,
    /// Bulk transfers: scene uploads, asset uploads, OTA chunks.
    #[n(1)]
    Bulk = 1,
}

/// Discriminant for [`Envelope`] payloads matching `protocol/schema.cddl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MsgType {
    Hello,
    HelloAck,
    Ping,
    Pong,
    CreditGrant,
    Superseded,
    Telemetry,
    Error,
    AuthChallenge,
    AuthResponse,
    InputEvent,
    ReleaseAll,
    SceneBegin,
    SceneChunk,
    SceneCommit,
    SceneApplied,
    ResyncRequired,
    WidgetPatch,
    LayerPush,
    LayerPop,
    OverlayShow,
    OverlayDismiss,
    Toast,
    OverlaySelect,
    AssetPutStart,
    AssetPutChunk,
    AssetPutCommit,
    AssetAck,
    SetConfig,
    OtaBegin,
    OtaChunk,
    OtaCommit,
    Reboot,
    EnterBootloader,
    ProvisionNet,
    ProvisionNetAck,
    /// Forward-compatible unknown message type discriminant.
    Unknown(u32),
}

impl MsgType {
    /// Wire integer discriminant matching `protocol/schema.cddl`.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Hello => 0,
            Self::HelloAck => 1,
            Self::Ping => 2,
            Self::Pong => 3,
            Self::CreditGrant => 4,
            Self::Superseded => 5,
            Self::Telemetry => 6,
            Self::Error => 7,
            Self::AuthChallenge => 8,
            Self::AuthResponse => 9,
            Self::InputEvent => 16,
            Self::ReleaseAll => 17,
            Self::SceneBegin => 32,
            Self::SceneChunk => 33,
            Self::SceneCommit => 34,
            Self::SceneApplied => 35,
            Self::ResyncRequired => 36,
            Self::WidgetPatch => 37,
            Self::LayerPush => 38,
            Self::LayerPop => 39,
            Self::OverlayShow => 40,
            Self::OverlayDismiss => 41,
            Self::Toast => 42,
            Self::OverlaySelect => 43,
            Self::AssetPutStart => 48,
            Self::AssetPutChunk => 49,
            Self::AssetPutCommit => 50,
            Self::AssetAck => 51,
            Self::SetConfig => 64,
            Self::OtaBegin => 65,
            Self::OtaChunk => 66,
            Self::OtaCommit => 67,
            Self::Reboot => 68,
            Self::EnterBootloader => 69,
            Self::ProvisionNet => 70,
            Self::ProvisionNetAck => 71,
            Self::Unknown(code) => code,
        }
    }

    /// Construct from wire integer discriminant.
    #[must_use]
    pub const fn from_u32(value: u32) -> Self {
        match value {
            0 => Self::Hello,
            1 => Self::HelloAck,
            2 => Self::Ping,
            3 => Self::Pong,
            4 => Self::CreditGrant,
            5 => Self::Superseded,
            6 => Self::Telemetry,
            7 => Self::Error,
            8 => Self::AuthChallenge,
            9 => Self::AuthResponse,
            16 => Self::InputEvent,
            17 => Self::ReleaseAll,
            32 => Self::SceneBegin,
            33 => Self::SceneChunk,
            34 => Self::SceneCommit,
            35 => Self::SceneApplied,
            36 => Self::ResyncRequired,
            37 => Self::WidgetPatch,
            38 => Self::LayerPush,
            39 => Self::LayerPop,
            40 => Self::OverlayShow,
            41 => Self::OverlayDismiss,
            42 => Self::Toast,
            43 => Self::OverlaySelect,
            48 => Self::AssetPutStart,
            49 => Self::AssetPutChunk,
            50 => Self::AssetPutCommit,
            51 => Self::AssetAck,
            64 => Self::SetConfig,
            65 => Self::OtaBegin,
            66 => Self::OtaChunk,
            67 => Self::OtaCommit,
            68 => Self::Reboot,
            69 => Self::EnterBootloader,
            70 => Self::ProvisionNet,
            71 => Self::ProvisionNetAck,
            other => Self::Unknown(other),
        }
    }

    /// Flow-control lane assigned to this message type.
    #[must_use]
    pub const fn lane(self) -> Lane {
        match self {
            Self::SceneBegin
            | Self::SceneChunk
            | Self::SceneCommit
            | Self::AssetPutStart
            | Self::AssetPutChunk
            | Self::AssetPutCommit
            | Self::OtaBegin
            | Self::OtaChunk
            | Self::OtaCommit => Lane::Bulk,
            _ => Lane::Control,
        }
    }

    /// Whether this message type bypasses outbound credit consumption to prevent deadlocks,
    /// keepalive credit exhaustion, and stuck-key release blocking.
    #[must_use]
    pub const fn is_credit_exempt(self) -> bool {
        matches!(
            self,
            Self::Hello
                | Self::HelloAck
                | Self::Ping
                | Self::Pong
                | Self::CreditGrant
                | Self::Superseded
                | Self::Error
                | Self::AuthChallenge
                | Self::AuthResponse
                | Self::ReleaseAll
                | Self::ProvisionNetAck
        )
    }

    /// Whether this message type has a strongly-typed [`Payload`] variant.
    #[must_use]
    pub const fn is_modeled(self) -> bool {
        matches!(
            self,
            Self::Hello
                | Self::HelloAck
                | Self::Ping
                | Self::Pong
                | Self::CreditGrant
                | Self::Superseded
                | Self::Telemetry
                | Self::Error
                | Self::AuthChallenge
                | Self::AuthResponse
                | Self::InputEvent
                | Self::ReleaseAll
                | Self::SceneBegin
                | Self::SceneChunk
                | Self::SceneCommit
                | Self::SceneApplied
                | Self::ResyncRequired
                | Self::WidgetPatch
                | Self::OverlayShow
                | Self::OverlayDismiss
                | Self::Toast
                | Self::OverlaySelect
                | Self::AssetPutStart
                | Self::AssetPutChunk
                | Self::AssetPutCommit
                | Self::AssetAck
                | Self::Reboot
                | Self::EnterBootloader
                | Self::ProvisionNet
                | Self::ProvisionNetAck
        )
    }
}

impl From<u32> for MsgType {
    fn from(value: u32) -> Self {
        Self::from_u32(value)
    }
}

impl From<MsgType> for u32 {
    fn from(value: MsgType) -> Self {
        value.as_u32()
    }
}

/// Battery measurement source reported in [`PowerTelemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum MeasurementSource {
    #[n(0)]
    None = 0,
    #[n(1)]
    AdcDivider = 1,
    #[n(2)]
    FuelGaugeI2c = 2,
}

/// Active transport reported in [`Telemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum ActiveTransport {
    #[n(0)]
    None = 0,
    #[n(1)]
    Usb = 1,
    #[n(2)]
    Wifi = 2,
}

/// Display power state reported in [`Telemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum DisplayState {
    #[n(0)]
    On = 0,
    #[n(1)]
    DimCue = 1,
    #[n(2)]
    Blanked = 2,
    #[n(3)]
    PanelStopped = 3,
}

/// Protocol error codes matching `proto_error.code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProtoErrorCode {
    BadFrame,
    Unsupported,
    Unauth,
    Busy,
    InvalidState,
    Oom,
    StaleRev,
    Unknown(u32),
}

impl ProtoErrorCode {
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::BadFrame => 1,
            Self::Unsupported => 2,
            Self::Unauth => 3,
            Self::Busy => 4,
            Self::InvalidState => 5,
            Self::Oom => 6,
            Self::StaleRev => 7,
            Self::Unknown(code) => code,
        }
    }

    #[must_use]
    pub const fn from_u32(code: u32) -> Self {
        match code {
            1 => Self::BadFrame,
            2 => Self::Unsupported,
            3 => Self::Unauth,
            4 => Self::Busy,
            5 => Self::InvalidState,
            6 => Self::Oom,
            7 => Self::StaleRev,
            other => Self::Unknown(other),
        }
    }
}

impl<C> Encode<C> for ProtoErrorCode {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        e.u32(self.as_u32())?;
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for ProtoErrorCode {
    fn decode(d: &mut Decoder<'b>, _ctx: &mut C) -> Result<Self, DecodeError> {
        let code = d.u32()?;
        Ok(Self::from_u32(code))
    }
}

/// Input event kind matching `input_event.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum InputKind {
    #[n(0)]
    Press = 0,
    #[n(1)]
    Release = 1,
    #[n(2)]
    LongPress = 2,
    #[n(3)]
    Swipe = 3,
    #[n(4)]
    SliderMove = 4,
    #[n(5)]
    SliderEnd = 5,
    #[n(6)]
    TabSelect = 6,
    #[n(7)]
    TargetSelect = 7,
    #[n(8)]
    ShortClick = 8,
}

/// Reason code for [`ReleaseAll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum ReleaseReason {
    #[n(0)]
    User = 0,
    #[n(1)]
    SessionDrop = 1,
    #[n(2)]
    SceneSwap = 2,
    #[n(3)]
    Sleep = 3,
}

/// Pixel / compression format for [`AssetPutStart`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum AssetFormat {
    #[n(0)]
    Rgb565 = 0,
    #[n(1)]
    Rgb565a8 = 1,
    #[n(2)]
    Rgb565Lz4 = 2,
    #[n(3)]
    Rgb565a8Lz4 = 3,
}

/// Cache storage target for [`AssetPutStart`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
pub enum AssetTarget {
    #[n(0)]
    Psram = 0,
    #[n(1)]
    Flash = 1,
}

// --- Session & Control (0..15) ---

/// Handshake hello message (`msg_type = 0`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct Hello {
    #[n(0)]
    pub protocol_version: u32,
    #[n(1)]
    pub device_id: String,
    #[n(2)]
    pub boot_id: u64,
    #[n(3)]
    pub fw_version: String,
    #[n(4)]
    pub capabilities: u64,
    #[n(5)]
    pub screen_w: u16,
    #[n(6)]
    pub screen_h: u16,
    #[n(7)]
    pub scene_revision: u64,
    #[n(8)]
    #[cbor(with = "minicbor::bytes")]
    pub scene_hash: Option<[u8; 32]>,
    #[n(9)]
    #[cbor(with = "minicbor::bytes")]
    pub auth_nonce: Option<[u8; 32]>,
    #[n(10)]
    #[cbor(with = "minicbor::bytes")]
    pub auth_mac: Option<[u8; 32]>,
}

/// Handshake acknowledgement message (`msg_type = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct HelloAck {
    #[n(0)]
    pub protocol_version: u32,
    #[n(1)]
    pub session_id: u64,
    #[n(2)]
    pub negotiated_caps: u64,
    #[n(3)]
    pub authenticated: bool,
    #[n(4)]
    pub initial_control_credits: u32,
    #[n(5)]
    pub initial_bulk_credits: u32,
    #[n(6)]
    pub utc_epoch_secs: u64,
    #[n(7)]
    pub posix_tz: Option<String>,
    #[n(8)]
    #[cbor(with = "minicbor::bytes")]
    pub auth_mac: Option<[u8; 32]>,
    #[n(9)]
    pub reject_reason: Option<String>,
}

/// Hub challenge in the 2-round mutual authentication handshake (`msg_type = 8`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct AuthChallenge {
    #[n(0)]
    pub protocol_version: u32,
    #[n(1)]
    pub hub_id: String,
    #[n(2)]
    pub session_id: u64,
    #[n(3)]
    pub negotiated_caps: u64,
    #[n(4)]
    #[cbor(with = "minicbor::bytes")]
    pub hub_nonce: [u8; 32],
    #[n(5)]
    #[cbor(with = "minicbor::bytes")]
    pub hub_mac: [u8; 32],
}

/// Device response in the 2-round mutual authentication handshake (`msg_type = 9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct AuthResponse {
    #[n(0)]
    pub session_id: u64,
    #[n(1)]
    #[cbor(with = "minicbor::bytes")]
    pub device_mac: [u8; 32],
}

/// Keepalive Ping (`msg_type = 2`) and Pong (`msg_type = 3`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct PingPong {
    #[n(0)]
    pub ts_ms: u64,
}

/// Credit window replenishment grant (`msg_type = 4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct CreditGrant {
    #[n(0)]
    pub lane: Lane,
    #[n(1)]
    pub credits: u32,
}

/// Notification that a newer authenticated session took over (`msg_type = 5`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct Superseded {
    #[n(0)]
    pub new_session_id: u64,
    #[n(1)]
    pub reason: Option<String>,
}

/// Honest, capability-driven power and battery telemetry (`power_telemetry`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct PowerTelemetry {
    #[n(0)]
    pub battery_present: Option<bool>,
    #[n(1)]
    pub external_power: Option<bool>,
    #[n(2)]
    pub charging: Option<bool>,
    #[n(3)]
    pub usb_bus_active: bool,
    #[n(4)]
    pub voltage_mv: Option<u16>,
    #[n(5)]
    pub current_ma: Option<i32>,
    #[n(6)]
    pub state_of_charge: Option<u8>,
    #[n(7)]
    pub measurement_source: MeasurementSource,
    #[n(8)]
    pub sample_age_ms: u32,
}

/// Device health and memory telemetry (`msg_type = 6`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct Telemetry {
    #[n(0)]
    pub power: PowerTelemetry,
    #[n(1)]
    pub wifi_rssi_dbm: Option<i32>,
    #[n(2)]
    pub free_internal_sram_bytes: u32,
    #[n(3)]
    pub largest_dma_block_bytes: u32,
    #[n(4)]
    pub free_psram_bytes: u32,
    #[n(5)]
    pub active_transport: ActiveTransport,
    #[n(6)]
    pub display_state: DisplayState,
    #[n(7)]
    pub rgb_underrun_count: u32,
    #[n(8)]
    pub uptime_ms: u64,
}

/// Protocol-level error notification (`msg_type = 7`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct ProtoError {
    #[n(0)]
    pub code: ProtoErrorCode,
    #[n(1)]
    pub ref_seq: Option<u64>,
    #[n(2)]
    pub message: Option<String>,
}

// --- Input (16..31) ---

/// Touch or widget interaction event (`msg_type = 16`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct InputEvent {
    #[n(0)]
    pub event_id: u64,
    #[n(1)]
    pub scene_revision: u64,
    #[n(2)]
    pub widget_id: String,
    #[n(3)]
    pub kind: InputKind,
    #[n(4)]
    pub value: Option<i32>,
}

/// Emergency release of all held inputs/modifiers (`msg_type = 17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct ReleaseAll {
    #[n(0)]
    pub reason: ReleaseReason,
}

// --- Transactional Scene Graph (32..47) ---

/// Start a transactional scene upload (`msg_type = 32`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct SceneBegin {
    #[n(0)]
    pub rev: u64,
    #[n(1)]
    pub total_len: u32,
    #[n(2)]
    #[cbor(with = "minicbor::bytes")]
    pub sha256: [u8; 32],
}

/// Chunk of CBOR-encoded scene document (`msg_type = 33`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct SceneChunk {
    #[n(0)]
    pub rev: u64,
    #[n(1)]
    pub offset: u32,
    #[n(2)]
    #[cbor(with = "minicbor::bytes")]
    pub data: Vec<u8>,
}

/// Commit a transactional scene upload (`msg_type = 34`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct SceneCommit {
    #[n(0)]
    pub rev: u64,
}

/// Device acknowledgement after validating and swapping scene (`msg_type = 35`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct SceneApplied {
    #[n(0)]
    pub rev: u64,
    #[n(1)]
    pub ok: bool,
    #[n(2)]
    pub err: Option<String>,
}

/// Device request for full scene resync after revision mismatch (`msg_type = 36`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct ResyncRequired {
    #[n(0)]
    pub cur_rev: u64,
}

/// Single widget property delta inside [`WidgetPatch`].
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct WidgetDelta {
    #[n(0)]
    pub widget_id: String,
    #[n(1)]
    pub label: Option<String>,
    #[n(2)]
    pub sublabel: Option<String>,
    #[n(3)]
    pub bg_rgb: Option<u32>,
    #[n(4)]
    pub fg_rgb: Option<u32>,
    #[n(5)]
    pub value: Option<i32>,
    #[n(6)]
    pub sparkline_push: Option<i32>,
    #[n(7)]
    #[cbor(with = "minicbor::bytes")]
    pub img_hash16: Option<[u8; 16]>,
    #[n(8)]
    pub active: Option<bool>,
    #[n(9)]
    pub visible: Option<bool>,
    #[n(10)]
    pub enabled: Option<bool>,
}

/// Batched widget state update (`msg_type = 37`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct WidgetPatch {
    #[n(0)]
    pub base_rev: u64,
    #[n(1)]
    pub patch_seq: u64,
    #[n(2)]
    pub deltas: Vec<WidgetDelta>,
    #[n(3)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<String>,
}

/// Single selectable row inside an [`OverlayShow`] modal.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct OverlayItem {
    #[n(0)]
    pub id: String,
    #[n(1)]
    pub label: String,
    #[n(2)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sublabel: Option<String>,
    #[n(3)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[n(4)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_rgb: Option<u32>,
    #[n(5)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

/// Show a transient selectable picker modal overlay on the device (`msg_type = 40`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct OverlayShow {
    #[n(0)]
    pub overlay_id: String,
    #[n(1)]
    pub title: String,
    #[n(2)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[n(3)]
    pub items: Vec<OverlayItem>,
    #[n(4)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
}

/// Dismiss the active overlay modal on the device (`msg_type = 41`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct OverlayDismiss {
    #[n(0)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_id: Option<String>,
}

/// Device-to-Hub selection callback emitted when a user taps a row in [`OverlayShow`] (`msg_type = 43`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct OverlaySelect {
    #[n(0)]
    pub overlay_id: String,
    #[n(1)]
    pub item_id: String,
    #[n(2)]
    pub index: u16,
}

/// Transient toast banner notification (`msg_type = 42`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct Toast {
    #[n(0)]
    pub message: String,
    #[n(1)]
    pub duration_ms: u32,
}

// --- Assets (48..63) ---

/// Start an asset upload (`msg_type = 48`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct AssetPutStart {
    #[n(0)]
    #[cbor(with = "minicbor::bytes")]
    pub hash16: [u8; 16],
    #[n(1)]
    pub fmt: AssetFormat,
    #[n(2)]
    pub width: u16,
    #[n(3)]
    pub height: u16,
    #[n(4)]
    pub total_len: u32,
    #[n(5)]
    pub target: AssetTarget,
    #[n(6)]
    #[cbor(with = "minicbor::bytes")]
    pub sha256_full: [u8; 32],
}

/// Offset-addressed chunk of an asset upload (`msg_type = 49`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct AssetPutChunk {
    #[n(0)]
    #[cbor(with = "minicbor::bytes")]
    pub hash16: [u8; 16],
    #[n(1)]
    pub offset: u32,
    #[n(2)]
    #[cbor(with = "minicbor::bytes")]
    pub data: Vec<u8>,
}

/// Finalize and verify an asset upload (`msg_type = 50`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct AssetPutCommit {
    #[n(0)]
    #[cbor(with = "minicbor::bytes")]
    pub hash16: [u8; 16],
}

/// Device acknowledgement for an asset upload step (`msg_type = 51`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct AssetAck {
    #[n(0)]
    #[cbor(with = "minicbor::bytes")]
    pub hash16: [u8; 16],
    #[n(1)]
    pub next_offset: u32,
    #[n(2)]
    pub ok: bool,
    #[n(3)]
    pub err: Option<String>,
}

// --- Admin (64..79) ---

/// Reboot device into ROM bootloader (USB-only / physically confirmed; `msg_type = 69`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct EnterBootloader {
    #[n(0)]
    pub confirm_magic: u32,
}

/// Reboot device (`msg_type = 68`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct Reboot {
    #[n(0)]
    pub delay_ms: u32,
}

/// USB-only authenticated Wi-Fi & Hub `wss://` provisioning request (`msg_type = 70`).
///
/// Redacts secret fields (`wifi_pass`, `psk`) in `Debug` output and zeroizes all
/// sensitive buffers on drop via [`ZeroizeOnDrop`].
#[derive(Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[cbor(map)]
pub struct ProvisionNet {
    #[n(0)]
    pub wifi_ssid: Option<String>,
    #[n(1)]
    pub wifi_pass: Option<String>,
    #[n(2)]
    pub hub_wss_url: Option<String>,
    #[n(3)]
    pub hub_cert_pem: Option<String>,
    #[n(4)]
    #[cbor(with = "minicbor::bytes")]
    pub hub_cert_sha256: Option<[u8; 32]>,
    #[n(5)]
    #[cbor(with = "minicbor::bytes")]
    pub psk: Option<Vec<u8>>,
}

impl fmt::Debug for ProvisionNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvisionNet")
            .field("wifi_ssid", &self.wifi_ssid)
            .field("wifi_pass", &self.wifi_pass.as_ref().map(|_| "[REDACTED]"))
            .field("hub_wss_url", &self.hub_wss_url)
            .field(
                "hub_cert_pem",
                &self
                    .hub_cert_pem
                    .as_ref()
                    .map(|pem| format!("<{} bytes>", pem.len())),
            )
            .field("hub_cert_sha256", &self.hub_cert_sha256.is_some())
            .field("psk", &self.psk.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Device -> Hub confirmation for [`ProvisionNet`] (`msg_type = 71`, credit-exempt on Control lane).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
#[cbor(map)]
pub struct ProvisionNetAck {
    #[n(0)]
    pub ok: bool,
    #[n(1)]
    pub wifi_configured: bool,
    #[n(2)]
    pub wss_configured: bool,
    #[n(3)]
    pub err: Option<String>,
    #[n(4)]
    pub wifi_ip: Option<String>,
}

/// Typed payload carried in key `3` of [`Envelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Payload {
    Hello(Hello),
    HelloAck(HelloAck),
    Ping(PingPong),
    Pong(PingPong),
    CreditGrant(CreditGrant),
    Superseded(Superseded),
    Telemetry(Telemetry),
    Error(ProtoError),
    AuthChallenge(AuthChallenge),
    AuthResponse(AuthResponse),
    InputEvent(InputEvent),
    ReleaseAll(ReleaseAll),
    SceneBegin(SceneBegin),
    SceneChunk(SceneChunk),
    SceneCommit(SceneCommit),
    SceneApplied(SceneApplied),
    ResyncRequired(ResyncRequired),
    WidgetPatch(WidgetPatch),
    OverlayShow(OverlayShow),
    OverlayDismiss(OverlayDismiss),
    Toast(Toast),
    OverlaySelect(OverlaySelect),
    AssetPutStart(AssetPutStart),
    AssetPutChunk(AssetPutChunk),
    AssetPutCommit(AssetPutCommit),
    AssetAck(AssetAck),
    Reboot(Reboot),
    EnterBootloader(EnterBootloader),
    ProvisionNet(ProvisionNet),
    ProvisionNetAck(ProvisionNetAck),
    /// Forward-compatible unknown or unimplemented message type with preserved raw CBOR bytes.
    Unknown {
        msg_type: u32,
        raw_cbor: Vec<u8>,
    },
}

impl Payload {
    /// Return the [`MsgType`] corresponding to this payload variant.
    #[must_use]
    pub const fn msg_type(&self) -> MsgType {
        match self {
            Self::Hello(_) => MsgType::Hello,
            Self::HelloAck(_) => MsgType::HelloAck,
            Self::Ping(_) => MsgType::Ping,
            Self::Pong(_) => MsgType::Pong,
            Self::CreditGrant(_) => MsgType::CreditGrant,
            Self::Superseded(_) => MsgType::Superseded,
            Self::Telemetry(_) => MsgType::Telemetry,
            Self::Error(_) => MsgType::Error,
            Self::AuthChallenge(_) => MsgType::AuthChallenge,
            Self::AuthResponse(_) => MsgType::AuthResponse,
            Self::InputEvent(_) => MsgType::InputEvent,
            Self::ReleaseAll(_) => MsgType::ReleaseAll,
            Self::SceneBegin(_) => MsgType::SceneBegin,
            Self::SceneChunk(_) => MsgType::SceneChunk,
            Self::SceneCommit(_) => MsgType::SceneCommit,
            Self::SceneApplied(_) => MsgType::SceneApplied,
            Self::ResyncRequired(_) => MsgType::ResyncRequired,
            Self::WidgetPatch(_) => MsgType::WidgetPatch,
            Self::OverlayShow(_) => MsgType::OverlayShow,
            Self::OverlayDismiss(_) => MsgType::OverlayDismiss,
            Self::Toast(_) => MsgType::Toast,
            Self::OverlaySelect(_) => MsgType::OverlaySelect,
            Self::AssetPutStart(_) => MsgType::AssetPutStart,
            Self::AssetPutChunk(_) => MsgType::AssetPutChunk,
            Self::AssetPutCommit(_) => MsgType::AssetPutCommit,
            Self::AssetAck(_) => MsgType::AssetAck,
            Self::Reboot(_) => MsgType::Reboot,
            Self::EnterBootloader(_) => MsgType::EnterBootloader,
            Self::ProvisionNet(_) => MsgType::ProvisionNet,
            Self::ProvisionNetAck(_) => MsgType::ProvisionNetAck,
            Self::Unknown { msg_type, .. } => MsgType::from_u32(*msg_type),
        }
    }
}

/// Top-level protocol envelope matching `envelope` in `protocol/schema.cddl`.
///
/// Wire map keys:
/// - `0`: `seq` (`u64`)
/// - `1` (optional): `ack` (`u64`)
/// - `2`: `msg_type` (`u32`)
/// - `3`: `payload` (canonical CBOR map for the message type)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub seq: u64,
    pub ack: Option<u64>,
    pub payload: Payload,
}

impl Envelope {
    /// Construct a new envelope.
    #[must_use]
    pub const fn new(seq: u64, ack: Option<u64>, payload: Payload) -> Self {
        Self { seq, ack, payload }
    }

    /// Return the discriminant [`MsgType`] of this envelope's payload.
    #[must_use]
    pub const fn msg_type(&self) -> MsgType {
        self.payload.msg_type()
    }

    /// Return the flow-control [`Lane`] of this envelope.
    #[must_use]
    pub const fn lane(&self) -> Lane {
        self.msg_type().lane()
    }
}

impl<C> Encode<C> for Envelope {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        let map_len = if self.ack.is_some() { 4 } else { 3 };
        e.map(map_len)?;

        // Key 0: seq
        e.u8(0)?.u64(self.seq)?;

        // Key 1 (optional): ack
        if let Some(ack) = self.ack {
            e.u8(1)?.u64(ack)?;
        }

        // Key 2: msg_type
        e.u8(2)?.u32(self.payload.msg_type().as_u32())?;

        // Key 3: payload
        e.u8(3)?;
        match &self.payload {
            Payload::Hello(v) => v.encode(e, ctx)?,
            Payload::HelloAck(v) => v.encode(e, ctx)?,
            Payload::Ping(v) | Payload::Pong(v) => v.encode(e, ctx)?,
            Payload::CreditGrant(v) => v.encode(e, ctx)?,
            Payload::Superseded(v) => v.encode(e, ctx)?,
            Payload::Telemetry(v) => v.encode(e, ctx)?,
            Payload::Error(v) => v.encode(e, ctx)?,
            Payload::AuthChallenge(v) => v.encode(e, ctx)?,
            Payload::AuthResponse(v) => v.encode(e, ctx)?,
            Payload::InputEvent(v) => v.encode(e, ctx)?,
            Payload::ReleaseAll(v) => v.encode(e, ctx)?,
            Payload::SceneBegin(v) => v.encode(e, ctx)?,
            Payload::SceneChunk(v) => v.encode(e, ctx)?,
            Payload::SceneCommit(v) => v.encode(e, ctx)?,
            Payload::SceneApplied(v) => v.encode(e, ctx)?,
            Payload::ResyncRequired(v) => v.encode(e, ctx)?,
            Payload::WidgetPatch(v) => v.encode(e, ctx)?,
            Payload::OverlayShow(v) => v.encode(e, ctx)?,
            Payload::OverlayDismiss(v) => v.encode(e, ctx)?,
            Payload::Toast(v) => v.encode(e, ctx)?,
            Payload::OverlaySelect(v) => v.encode(e, ctx)?,
            Payload::AssetPutStart(v) => v.encode(e, ctx)?,
            Payload::AssetPutChunk(v) => v.encode(e, ctx)?,
            Payload::AssetPutCommit(v) => v.encode(e, ctx)?,
            Payload::AssetAck(v) => v.encode(e, ctx)?,
            Payload::Reboot(v) => v.encode(e, ctx)?,
            Payload::EnterBootloader(v) => v.encode(e, ctx)?,
            Payload::ProvisionNet(v) => v.encode(e, ctx)?,
            Payload::ProvisionNetAck(v) => v.encode(e, ctx)?,
            Payload::Unknown { raw_cbor, .. } => {
                e.writer_mut()
                    .write_all(raw_cbor)
                    .map_err(EncodeError::write)?;
            }
        }

        Ok(())
    }
}

fn decode_payload<C>(msg_type_u32: u32, raw: &[u8], ctx: &mut C) -> Result<Payload, DecodeError> {
    let mut pd = Decoder::new(raw);
    let payload = match MsgType::from_u32(msg_type_u32) {
        MsgType::Hello => Payload::Hello(Hello::decode(&mut pd, ctx)?),
        MsgType::HelloAck => Payload::HelloAck(HelloAck::decode(&mut pd, ctx)?),
        MsgType::Ping => Payload::Ping(PingPong::decode(&mut pd, ctx)?),
        MsgType::Pong => Payload::Pong(PingPong::decode(&mut pd, ctx)?),
        MsgType::CreditGrant => Payload::CreditGrant(CreditGrant::decode(&mut pd, ctx)?),
        MsgType::Superseded => Payload::Superseded(Superseded::decode(&mut pd, ctx)?),
        MsgType::Telemetry => Payload::Telemetry(Telemetry::decode(&mut pd, ctx)?),
        MsgType::Error => Payload::Error(ProtoError::decode(&mut pd, ctx)?),
        MsgType::AuthChallenge => Payload::AuthChallenge(AuthChallenge::decode(&mut pd, ctx)?),
        MsgType::AuthResponse => Payload::AuthResponse(AuthResponse::decode(&mut pd, ctx)?),
        MsgType::InputEvent => Payload::InputEvent(InputEvent::decode(&mut pd, ctx)?),
        MsgType::ReleaseAll => Payload::ReleaseAll(ReleaseAll::decode(&mut pd, ctx)?),
        MsgType::SceneBegin => Payload::SceneBegin(SceneBegin::decode(&mut pd, ctx)?),
        MsgType::SceneChunk => Payload::SceneChunk(SceneChunk::decode(&mut pd, ctx)?),
        MsgType::SceneCommit => Payload::SceneCommit(SceneCommit::decode(&mut pd, ctx)?),
        MsgType::SceneApplied => Payload::SceneApplied(SceneApplied::decode(&mut pd, ctx)?),
        MsgType::ResyncRequired => Payload::ResyncRequired(ResyncRequired::decode(&mut pd, ctx)?),
        MsgType::WidgetPatch => Payload::WidgetPatch(WidgetPatch::decode(&mut pd, ctx)?),
        MsgType::OverlayShow => Payload::OverlayShow(OverlayShow::decode(&mut pd, ctx)?),
        MsgType::OverlayDismiss => Payload::OverlayDismiss(OverlayDismiss::decode(&mut pd, ctx)?),
        MsgType::Toast => Payload::Toast(Toast::decode(&mut pd, ctx)?),
        MsgType::OverlaySelect => Payload::OverlaySelect(OverlaySelect::decode(&mut pd, ctx)?),
        MsgType::AssetPutStart => Payload::AssetPutStart(AssetPutStart::decode(&mut pd, ctx)?),
        MsgType::AssetPutChunk => Payload::AssetPutChunk(AssetPutChunk::decode(&mut pd, ctx)?),
        MsgType::AssetPutCommit => Payload::AssetPutCommit(AssetPutCommit::decode(&mut pd, ctx)?),
        MsgType::AssetAck => Payload::AssetAck(AssetAck::decode(&mut pd, ctx)?),
        MsgType::Reboot => Payload::Reboot(Reboot::decode(&mut pd, ctx)?),
        MsgType::EnterBootloader => {
            Payload::EnterBootloader(EnterBootloader::decode(&mut pd, ctx)?)
        }
        MsgType::ProvisionNet => Payload::ProvisionNet(ProvisionNet::decode(&mut pd, ctx)?),
        MsgType::ProvisionNetAck => {
            Payload::ProvisionNetAck(ProvisionNetAck::decode(&mut pd, ctx)?)
        }
        MsgType::LayerPush
        | MsgType::LayerPop
        | MsgType::SetConfig
        | MsgType::OtaBegin
        | MsgType::OtaChunk
        | MsgType::OtaCommit
        | MsgType::Unknown(_) => Payload::Unknown {
            msg_type: msg_type_u32,
            raw_cbor: raw.to_vec(),
        },
    };
    Ok(payload)
}

impl<'b, C> Decode<'b, C> for Envelope {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, DecodeError> {
        let Some(entries) = d.map()? else {
            return Err(DecodeError::message("indefinite-length envelope map"));
        };

        let mut seq: Option<u64> = None;
        let mut ack: Option<u64> = None;
        let mut msg_type_raw: Option<u32> = None;
        let mut payload_slice: Option<&'b [u8]> = None;

        for _ in 0..entries {
            // Forward-compat: tolerate non-integer unknown keys by skipping them.
            if d.datatype()? == minicbor::data::Type::U8
                || d.datatype()? == minicbor::data::Type::U16
                || d.datatype()? == minicbor::data::Type::U32
                || d.datatype()? == minicbor::data::Type::U64
            {
                match d.u64()? {
                    0 => {
                        if seq.is_some() {
                            return Err(DecodeError::message("duplicate envelope key 0"));
                        }
                        seq = Some(d.u64()?);
                    }
                    1 => {
                        if ack.is_some() {
                            return Err(DecodeError::message("duplicate envelope key 1"));
                        }
                        ack = Some(d.u64()?);
                    }
                    2 => {
                        if msg_type_raw.is_some() {
                            return Err(DecodeError::message("duplicate envelope key 2"));
                        }
                        msg_type_raw = Some(d.u32()?);
                    }
                    3 => {
                        if payload_slice.is_some() {
                            return Err(DecodeError::message("duplicate envelope key 3"));
                        }
                        let start = d.position();
                        d.skip()?;
                        let end = d.position();
                        payload_slice = Some(&d.input()[start..end]);
                    }
                    _ => {
                        d.skip()?;
                    }
                }
            } else {
                // Unknown non-uint key: skip key and value for forward compatibility.
                d.skip()?;
                d.skip()?;
            }
        }

        let seq = seq.ok_or_else(|| DecodeError::message("missing envelope key 0 (seq)"))?;
        let msg_type_u32 = msg_type_raw
            .ok_or_else(|| DecodeError::message("missing envelope key 2 (msg_type)"))?;
        let raw = payload_slice
            .ok_or_else(|| DecodeError::message("missing envelope key 3 (payload)"))?;

        let payload = decode_payload(msg_type_u32, raw, ctx)?;
        Ok(Self { seq, ack, payload })
    }
}

// --- Strict Pre-Decode CBOR Structural Validator ---

#[derive(Debug, PartialEq, Eq, Hash)]
enum CborKey<'a> {
    Uint(u64),
    Nint(u64),
    Bytes(&'a [u8]),
    Text(&'a str),
    Raw(&'a [u8]),
}

/// Strictly validate raw wire CBOR bytes BEFORE deserialization.
///
/// Enforces:
/// - Non-empty and `<= MAX_CBOR_PAYLOAD` (4096 bytes)
/// - Exactly one complete well-formed CBOR item (no trailing bytes)
/// - No indefinite-length items (canonical CBOR)
/// - Valid UTF-8 in all text strings
/// - Maximum container/tag nesting depth `<= MAX_NESTING_DEPTH` (8)
/// - **Zero duplicate keys in any CBOR map** (normalized for integer/string keys)
pub fn validate_cbor_strict(bytes: &[u8]) -> Result<(), ProtocolError> {
    validate_cbor_with_max_depth(bytes, MAX_NESTING_DEPTH)
}

fn validate_cbor_with_max_depth(bytes: &[u8], max_depth: usize) -> Result<(), ProtocolError> {
    if bytes.is_empty() {
        return Err(ProtocolError::EmptyPayload);
    }
    if bytes.len() > MAX_CBOR_PAYLOAD {
        return Err(ProtocolError::PayloadTooLarge {
            len: bytes.len(),
            max: MAX_CBOR_PAYLOAD,
        });
    }

    let mut pos = 0usize;
    let _ = validate_cbor_item(bytes, &mut pos, 0, max_depth)?;

    if pos != bytes.len() {
        return Err(ProtocolError::TrailingBytes {
            count: bytes.len() - pos,
        });
    }

    Ok(())
}

fn read_uint_arg(bytes: &[u8], pos: &mut usize, ai: u8) -> Result<u64, ProtocolError> {
    match ai {
        0..=23 => Ok(u64::from(ai)),
        24 => {
            let b = *bytes
                .get(*pos)
                .ok_or(ProtocolError::MalformedCbor("truncated 1-byte argument"))?;
            *pos += 1;
            Ok(u64::from(b))
        }
        25 => {
            let slice = bytes
                .get(*pos..*pos + 2)
                .ok_or(ProtocolError::MalformedCbor("truncated 2-byte argument"))?;
            *pos += 2;
            Ok(u64::from(u16::from_be_bytes([slice[0], slice[1]])))
        }
        26 => {
            let slice = bytes
                .get(*pos..*pos + 4)
                .ok_or(ProtocolError::MalformedCbor("truncated 4-byte argument"))?;
            *pos += 4;
            Ok(u64::from(u32::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3],
            ])))
        }
        27 => {
            let slice = bytes
                .get(*pos..*pos + 8)
                .ok_or(ProtocolError::MalformedCbor("truncated 8-byte argument"))?;
            *pos += 8;
            Ok(u64::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]))
        }
        31 => Err(ProtocolError::IndefiniteLengthNotAllowed),
        _ => Err(ProtocolError::MalformedCbor("reserved additional info")),
    }
}

fn validate_cbor_simple(bytes: &[u8], pos: &mut usize, ai: u8) -> Result<(), ProtocolError> {
    match ai {
        0..=23 => Ok(()),
        24 => {
            let simple = *bytes
                .get(*pos)
                .ok_or(ProtocolError::MalformedCbor("truncated simple value"))?;
            if simple < 32 {
                return Err(ProtocolError::MalformedCbor(
                    "non-canonical 1-byte simple value < 32",
                ));
            }
            *pos += 1;
            Ok(())
        }
        25 => {
            if *pos + 2 > bytes.len() {
                return Err(ProtocolError::MalformedCbor("truncated float16"));
            }
            *pos += 2;
            Ok(())
        }
        26 => {
            if *pos + 4 > bytes.len() {
                return Err(ProtocolError::MalformedCbor("truncated float32"));
            }
            *pos += 4;
            Ok(())
        }
        27 => {
            if *pos + 8 > bytes.len() {
                return Err(ProtocolError::MalformedCbor("truncated float64"));
            }
            *pos += 8;
            Ok(())
        }
        31 => Err(ProtocolError::IndefiniteLengthNotAllowed),
        _ => Err(ProtocolError::MalformedCbor("reserved simple/float info")),
    }
}

fn validate_cbor_item<'a>(
    bytes: &'a [u8],
    pos: &mut usize,
    depth: usize,
    max_depth: usize,
) -> Result<CborKey<'a>, ProtocolError> {
    let item_start = *pos;
    let initial = *bytes
        .get(*pos)
        .ok_or(ProtocolError::MalformedCbor("unexpected end of CBOR input"))?;
    *pos += 1;

    let major = initial >> 5;
    let ai = initial & 0x1F;

    match major {
        0 => Ok(CborKey::Uint(read_uint_arg(bytes, pos, ai)?)),
        1 => Ok(CborKey::Nint(read_uint_arg(bytes, pos, ai)?)),
        2 => {
            let len_u64 = read_uint_arg(bytes, pos, ai)?;
            let len = usize::try_from(len_u64)
                .map_err(|_| ProtocolError::MalformedCbor("byte string length overflow"))?;
            let end = pos
                .checked_add(len)
                .filter(|&e| e <= bytes.len())
                .ok_or(ProtocolError::MalformedCbor("truncated byte string"))?;
            let data = &bytes[*pos..end];
            *pos = end;
            Ok(CborKey::Bytes(data))
        }
        3 => {
            let len_u64 = read_uint_arg(bytes, pos, ai)?;
            let len = usize::try_from(len_u64)
                .map_err(|_| ProtocolError::MalformedCbor("text string length overflow"))?;
            let end = pos
                .checked_add(len)
                .filter(|&e| e <= bytes.len())
                .ok_or(ProtocolError::MalformedCbor("truncated text string"))?;
            let text = std::str::from_utf8(&bytes[*pos..end])
                .map_err(|_| ProtocolError::MalformedCbor("invalid UTF-8 in text string"))?;
            *pos = end;
            Ok(CborKey::Text(text))
        }
        4 => {
            let next_depth = depth + 1;
            if next_depth > max_depth {
                return Err(ProtocolError::NestingTooDeep { max: max_depth });
            }
            let count_u64 = read_uint_arg(bytes, pos, ai)?;
            let count = usize::try_from(count_u64)
                .map_err(|_| ProtocolError::MalformedCbor("array length overflow"))?;
            if count > bytes.len().saturating_sub(*pos) {
                return Err(ProtocolError::MalformedCbor("truncated array"));
            }
            for _ in 0..count {
                let _ = validate_cbor_item(bytes, pos, next_depth, max_depth)?;
            }
            Ok(CborKey::Raw(&bytes[item_start..*pos]))
        }
        5 => {
            let next_depth = depth + 1;
            if next_depth > max_depth {
                return Err(ProtocolError::NestingTooDeep { max: max_depth });
            }
            let count_u64 = read_uint_arg(bytes, pos, ai)?;
            let count = usize::try_from(count_u64)
                .map_err(|_| ProtocolError::MalformedCbor("map length overflow"))?;
            if count > bytes.len().saturating_sub(*pos) / 2 {
                return Err(ProtocolError::MalformedCbor("truncated map"));
            }
            let mut seen_keys = HashSet::with_capacity(count);
            for _ in 0..count {
                let key = validate_cbor_item(bytes, pos, next_depth, max_depth)?;
                if !seen_keys.insert(key) {
                    return Err(ProtocolError::DuplicateMapKey);
                }
                let _ = validate_cbor_item(bytes, pos, next_depth, max_depth)?;
            }
            Ok(CborKey::Raw(&bytes[item_start..*pos]))
        }
        6 => {
            let next_depth = depth + 1;
            if next_depth > max_depth {
                return Err(ProtocolError::NestingTooDeep { max: max_depth });
            }
            let _tag = read_uint_arg(bytes, pos, ai)?;
            let _ = validate_cbor_item(bytes, pos, next_depth, max_depth)?;
            Ok(CborKey::Raw(&bytes[item_start..*pos]))
        }
        7 => {
            validate_cbor_simple(bytes, pos, ai)?;
            Ok(CborKey::Raw(&bytes[item_start..*pos]))
        }
        _ => Err(ProtocolError::MalformedCbor("invalid CBOR major type")),
    }
}

// --- Semantic Validation ---

fn validate_str_len(
    value: &str,
    min: usize,
    max: usize,
    field: &'static str,
) -> Result<(), ProtocolError> {
    let len = value.len();
    if len < min || len > max {
        return Err(ProtocolError::Validation {
            field,
            reason: "string byte length out of bounds",
        });
    }
    Ok(())
}

fn validate_opt_str_len(
    value: Option<&String>,
    min: usize,
    max: usize,
    field: &'static str,
) -> Result<(), ProtocolError> {
    if let Some(s) = value {
        validate_str_len(s, min, max, field)?;
    }
    Ok(())
}

/// Validate semantic invariants and field bounds on a decoded or outgoing [`Envelope`].
#[allow(clippy::too_many_lines)]
pub fn validate_envelope(env: &Envelope) -> Result<(), ProtocolError> {
    match &env.payload {
        Payload::Hello(h) => {
            if h.protocol_version == 0 {
                return Err(ProtocolError::Validation {
                    field: "hello.protocol_version",
                    reason: "must be >= 1",
                });
            }
            validate_str_len(&h.device_id, 1, MAX_DEVICE_ID_LEN, "hello.device_id")?;
            validate_str_len(&h.fw_version, 1, MAX_FW_VERSION_LEN, "hello.fw_version")?;
            match h.auth_nonce {
                None => {
                    return Err(ProtocolError::Validation {
                        field: "hello.auth_nonce",
                        reason: "must be present",
                    });
                }
                Some(nonce) if nonce == [0u8; 32] => {
                    return Err(ProtocolError::Validation {
                        field: "hello.auth_nonce",
                        reason: "must not be all-zero",
                    });
                }
                Some(_) => {}
            }
        }
        Payload::AuthChallenge(ch) => {
            if ch.protocol_version == 0 {
                return Err(ProtocolError::Validation {
                    field: "auth_challenge.protocol_version",
                    reason: "must be >= 1",
                });
            }
            validate_str_len(&ch.hub_id, 1, MAX_DEVICE_ID_LEN, "auth_challenge.hub_id")?;
            if ch.session_id == 0 {
                return Err(ProtocolError::Validation {
                    field: "auth_challenge.session_id",
                    reason: "must be >= 1",
                });
            }
            if ch.hub_nonce == [0u8; 32] {
                return Err(ProtocolError::Validation {
                    field: "auth_challenge.hub_nonce",
                    reason: "must not be all-zero",
                });
            }
        }
        Payload::AuthResponse(resp) => {
            if resp.session_id == 0 {
                return Err(ProtocolError::Validation {
                    field: "auth_response.session_id",
                    reason: "must be >= 1",
                });
            }
        }
        Payload::HelloAck(ack) => {
            if ack.protocol_version == 0 {
                return Err(ProtocolError::Validation {
                    field: "hello_ack.protocol_version",
                    reason: "must be >= 1",
                });
            }
            validate_opt_str_len(
                ack.posix_tz.as_ref(),
                1,
                MAX_POSIX_TZ_LEN,
                "hello_ack.posix_tz",
            )?;
            validate_opt_str_len(
                ack.reject_reason.as_ref(),
                1,
                MAX_MESSAGE_LEN,
                "hello_ack.reject_reason",
            )?;
        }
        Payload::Superseded(s) => {
            validate_opt_str_len(s.reason.as_ref(), 1, MAX_MESSAGE_LEN, "superseded.reason")?;
        }
        Payload::Telemetry(t) => {
            if let Some(soc) = t.power.state_of_charge
                && soc > 100
            {
                return Err(ProtocolError::Validation {
                    field: "telemetry.power.state_of_charge",
                    reason: "must be <= 100",
                });
            }
        }
        Payload::Error(err) => {
            validate_opt_str_len(
                err.message.as_ref(),
                1,
                MAX_MESSAGE_LEN,
                "proto_error.message",
            )?;
        }
        Payload::InputEvent(ev) => {
            validate_str_len(&ev.widget_id, 1, MAX_WIDGET_ID_LEN, "input_event.widget_id")?;
        }
        Payload::SceneBegin(sb) => {
            if sb.rev == 0 {
                return Err(ProtocolError::Validation {
                    field: "scene_begin.rev",
                    reason: "must be > 0",
                });
            }
            if sb.total_len == 0 {
                return Err(ProtocolError::Validation {
                    field: "scene_begin.total_len",
                    reason: "must be > 0",
                });
            }
        }
        Payload::SceneChunk(sc) => {
            if sc.rev == 0 {
                return Err(ProtocolError::Validation {
                    field: "scene_chunk.rev",
                    reason: "must be > 0",
                });
            }
            if sc.data.is_empty() || sc.data.len() > MAX_SCENE_CHUNK {
                return Err(ProtocolError::Validation {
                    field: "scene_chunk.data",
                    reason: "must be 1..=2048 bytes",
                });
            }
        }
        Payload::SceneCommit(sc) => {
            if sc.rev == 0 {
                return Err(ProtocolError::Validation {
                    field: "scene_commit.rev",
                    reason: "must be > 0",
                });
            }
        }
        Payload::SceneApplied(sa) => {
            validate_opt_str_len(sa.err.as_ref(), 1, MAX_MESSAGE_LEN, "scene_applied.err")?;
        }
        Payload::WidgetPatch(wp) => {
            if wp.deltas.len() > MAX_PATCHES_PER_FRAME {
                return Err(ProtocolError::Validation {
                    field: "widget_patch.deltas",
                    reason: "exceeds MAX_PATCHES_PER_FRAME (32)",
                });
            }
            validate_opt_str_len(
                wp.active_tab_id.as_ref(),
                1,
                MAX_WIDGET_ID_LEN,
                "widget_patch.active_tab_id",
            )?;
            for delta in &wp.deltas {
                validate_str_len(
                    &delta.widget_id,
                    1,
                    MAX_WIDGET_ID_LEN,
                    "widget_delta.widget_id",
                )?;
                validate_opt_str_len(delta.label.as_ref(), 0, MAX_LABEL_LEN, "widget_delta.label")?;
                validate_opt_str_len(
                    delta.sublabel.as_ref(),
                    0,
                    MAX_LABEL_LEN,
                    "widget_delta.sublabel",
                )?;
                if let Some(bg) = delta.bg_rgb
                    && bg > 0x00FF_FFFF
                {
                    return Err(ProtocolError::Validation {
                        field: "widget_delta.bg_rgb",
                        reason: "must be <= 0x00FFFFFF",
                    });
                }
                if let Some(fg) = delta.fg_rgb
                    && fg > 0x00FF_FFFF
                {
                    return Err(ProtocolError::Validation {
                        field: "widget_delta.fg_rgb",
                        reason: "must be <= 0x00FFFFFF",
                    });
                }
            }
        }
        Payload::OverlayShow(ov) => {
            validate_str_len(
                &ov.overlay_id,
                1,
                MAX_OVERLAY_ID_LEN,
                "overlay_show.overlay_id",
            )?;
            validate_str_len(&ov.title, 1, MAX_OVERLAY_TITLE_LEN, "overlay_show.title")?;
            validate_opt_str_len(
                ov.subtitle.as_ref(),
                0,
                MAX_OVERLAY_SUBTITLE_LEN,
                "overlay_show.subtitle",
            )?;
            if ov.items.is_empty() || ov.items.len() > MAX_OVERLAY_ITEMS {
                return Err(ProtocolError::Validation {
                    field: "overlay_show.items",
                    reason: "must contain 1..=12 items",
                });
            }
            if let Some(t) = ov.timeout_ms
                && t > MAX_OVERLAY_TIMEOUT_MS
            {
                return Err(ProtocolError::Validation {
                    field: "overlay_show.timeout_ms",
                    reason: "must be <= 60000 ms",
                });
            }
            for item in &ov.items {
                validate_str_len(&item.id, 1, MAX_OVERLAY_ID_LEN, "overlay_item.id")?;
                validate_str_len(&item.label, 1, MAX_OVERLAY_TITLE_LEN, "overlay_item.label")?;
                validate_opt_str_len(
                    item.sublabel.as_ref(),
                    0,
                    MAX_OVERLAY_SUBTITLE_LEN,
                    "overlay_item.sublabel",
                )?;
                validate_opt_str_len(
                    item.badge.as_ref(),
                    1,
                    MAX_OVERLAY_BADGE_LEN,
                    "overlay_item.badge",
                )?;
                if let Some(rgb) = item.accent_rgb
                    && rgb > 0x00FF_FFFF
                {
                    return Err(ProtocolError::Validation {
                        field: "overlay_item.accent_rgb",
                        reason: "must be <= 0x00FFFFFF",
                    });
                }
            }
        }
        Payload::OverlayDismiss(od) => {
            validate_opt_str_len(
                od.overlay_id.as_ref(),
                1,
                MAX_OVERLAY_ID_LEN,
                "overlay_dismiss.overlay_id",
            )?;
        }
        Payload::OverlaySelect(os) => {
            validate_str_len(
                &os.overlay_id,
                1,
                MAX_OVERLAY_ID_LEN,
                "overlay_select.overlay_id",
            )?;
            validate_str_len(&os.item_id, 1, MAX_OVERLAY_ID_LEN, "overlay_select.item_id")?;
            if usize::from(os.index) >= MAX_OVERLAY_ITEMS {
                return Err(ProtocolError::Validation {
                    field: "overlay_select.index",
                    reason: "must be < MAX_OVERLAY_ITEMS (12)",
                });
            }
        }
        Payload::Toast(toast) => {
            validate_str_len(&toast.message, 1, MAX_MESSAGE_LEN, "toast.message")?;
        }
        Payload::AssetPutStart(start) => {
            if start.width == 0 || start.height == 0 {
                return Err(ProtocolError::Validation {
                    field: "asset_put_start.dimensions",
                    reason: "width and height must be > 0",
                });
            }
            if start.total_len == 0 {
                return Err(ProtocolError::Validation {
                    field: "asset_put_start.total_len",
                    reason: "must be > 0",
                });
            }
            if start.hash16 != start.sha256_full[..16] {
                return Err(ProtocolError::Validation {
                    field: "asset_put_start.hash16",
                    reason: "must match first 16 bytes of sha256_full",
                });
            }
        }
        Payload::AssetPutChunk(chunk) => {
            if chunk.data.is_empty() || chunk.data.len() > MAX_ASSET_CHUNK {
                return Err(ProtocolError::Validation {
                    field: "asset_put_chunk.data",
                    reason: "must be 1..=2048 bytes",
                });
            }
        }
        Payload::AssetAck(ack) => {
            validate_opt_str_len(ack.err.as_ref(), 1, MAX_MESSAGE_LEN, "asset_ack.err")?;
        }
        Payload::EnterBootloader(eb) => {
            if eb.confirm_magic != ENTER_BOOTLOADER_MAGIC {
                return Err(ProtocolError::Validation {
                    field: "enter_bootloader.confirm_magic",
                    reason: "must equal 0xB00710AD",
                });
            }
        }
        Payload::ProvisionNet(p) => {
            if let Some(ref ssid) = p.wifi_ssid {
                validate_str_len(ssid, 1, MAX_WIFI_SSID_LEN, "provision_net.wifi_ssid")?;
                if ssid.as_bytes().contains(&0) {
                    return Err(ProtocolError::Validation {
                        field: "provision_net.wifi_ssid",
                        reason: "must not contain NUL bytes",
                    });
                }
            }
            if let Some(ref pass) = p.wifi_pass {
                validate_str_len(pass, 0, MAX_WIFI_PASS_LEN, "provision_net.wifi_pass")?;
                if pass.as_bytes().contains(&0) {
                    return Err(ProtocolError::Validation {
                        field: "provision_net.wifi_pass",
                        reason: "must not contain NUL bytes",
                    });
                }
            }
            if let Some(ref url) = p.hub_wss_url {
                validate_str_len(url, 1, MAX_HUB_WSS_URL_LEN, "provision_net.hub_wss_url")?;
                let Some(rest) = url.strip_prefix("wss://") else {
                    return Err(ProtocolError::Validation {
                        field: "provision_net.hub_wss_url",
                        reason: "must start with wss://",
                    });
                };
                if url
                    .bytes()
                    .any(|b| b <= 0x20 || b >= 0x7F || matches!(b, b'#' | b'@'))
                {
                    return Err(ProtocolError::Validation {
                        field: "provision_net.hub_wss_url",
                        reason: "must be printable ASCII without whitespace, #, or @",
                    });
                }
                let authority = rest.split(['/', '?']).next().unwrap_or("");
                if authority.is_empty() || authority.starts_with(':') {
                    return Err(ProtocolError::Validation {
                        field: "provision_net.hub_wss_url",
                        reason: "must contain a non-empty host",
                    });
                }
            }
            if let Some(ref pem) = p.hub_cert_pem {
                validate_str_len(pem, 1, MAX_HUB_CERT_PEM_LEN, "provision_net.hub_cert_pem")?;
                if pem.as_bytes().contains(&0) {
                    return Err(ProtocolError::Validation {
                        field: "provision_net.hub_cert_pem",
                        reason: "must not contain NUL bytes",
                    });
                }
            }
            if let Some(sha) = p.hub_cert_sha256
                && sha == [0u8; 32]
            {
                return Err(ProtocolError::Validation {
                    field: "provision_net.hub_cert_sha256",
                    reason: "must not be all-zero",
                });
            }
            if let Some(ref psk) = p.psk
                && !(MIN_PSK_LEN..=MAX_PROVISION_PSK_LEN).contains(&psk.len())
            {
                return Err(ProtocolError::Validation {
                    field: "provision_net.psk",
                    reason: "must be 16..=64 bytes",
                });
            }
        }
        Payload::ProvisionNetAck(ack) => {
            validate_opt_str_len(
                ack.err.as_ref(),
                1,
                MAX_MESSAGE_LEN,
                "provision_net_ack.err",
            )?;
            validate_opt_str_len(
                ack.wifi_ip.as_ref(),
                1,
                MAX_WIFI_IP_LEN,
                "provision_net_ack.wifi_ip",
            )?;
        }
        Payload::Unknown { msg_type, raw_cbor } => {
            if MsgType::from_u32(*msg_type).is_modeled() {
                return Err(ProtocolError::Validation {
                    field: "envelope.payload",
                    reason: "Payload::Unknown cannot wrap a modeled MsgType",
                });
            }
            validate_cbor_with_max_depth(raw_cbor, MAX_NESTING_DEPTH - 1)?;
        }
        Payload::Ping(_)
        | Payload::Pong(_)
        | Payload::CreditGrant(_)
        | Payload::ReleaseAll(_)
        | Payload::ResyncRequired(_)
        | Payload::AssetPutCommit(_)
        | Payload::Reboot(_) => {}
    }

    Ok(())
}

/// Validate and encode an [`Envelope`] into canonical CBOR bytes (`<= MAX_CBOR_PAYLOAD`).
pub fn encode_envelope(env: &Envelope) -> Result<Vec<u8>, ProtocolError> {
    validate_envelope(env)?;
    let bytes = minicbor::to_vec(env).map_err(|e| ProtocolError::Encode(e.to_string()))?;
    if bytes.len() > MAX_CBOR_PAYLOAD {
        return Err(ProtocolError::PayloadTooLarge {
            len: bytes.len(),
            max: MAX_CBOR_PAYLOAD,
        });
    }
    Ok(bytes)
}

/// Strictly validate CBOR structure, decode an [`Envelope`], and validate semantic bounds.
pub fn decode_envelope(bytes: &[u8]) -> Result<Envelope, ProtocolError> {
    validate_cbor_strict(bytes)?;
    let env: Envelope = minicbor::decode(bytes)?;
    validate_envelope(&env)?;
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PROTOCOL_VERSION;

    fn assert_round_trip(samples: Vec<Envelope>) {
        for env in samples {
            let encoded = encode_envelope(&env).expect("encode should succeed");
            let decoded = decode_envelope(&encoded).expect("decode should succeed");
            assert_eq!(decoded, env);
        }
    }

    #[test]
    fn round_trip_session_messages() {
        let nonce = [0x11u8; 32];
        let mac = [0x22u8; 32];
        assert_round_trip(vec![
            Envelope::new(
                1,
                None,
                Payload::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    device_id: "openplaten-lcd5-001".to_string(),
                    boot_id: 0x1234_5678,
                    fw_version: "0.1.0".to_string(),
                    capabilities: 0x07,
                    screen_w: 800,
                    screen_h: 480,
                    scene_revision: 0,
                    scene_hash: None,
                    auth_nonce: Some(nonce),
                    auth_mac: None,
                }),
            ),
            Envelope::new(
                1,
                Some(1),
                Payload::HelloAck(HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    session_id: 42,
                    negotiated_caps: 0x07,
                    authenticated: true,
                    initial_control_credits: 16,
                    initial_bulk_credits: 4,
                    utc_epoch_secs: 1_766_569_671,
                    posix_tz: Some("CST6CDT,M3.2.0,M11.1.0".to_string()),
                    auth_mac: Some(mac),
                    reject_reason: None,
                }),
            ),
            Envelope::new(2, Some(1), Payload::Ping(PingPong { ts_ms: 123_456 })),
            Envelope::new(2, Some(2), Payload::Pong(PingPong { ts_ms: 123_456 })),
            Envelope::new(
                3,
                None,
                Payload::CreditGrant(CreditGrant {
                    lane: Lane::Bulk,
                    credits: 4,
                }),
            ),
            Envelope::new(
                4,
                None,
                Payload::Superseded(Superseded {
                    new_session_id: 43,
                    reason: Some("usb takeover".to_string()),
                }),
            ),
            Envelope::new(
                5,
                Some(1),
                Payload::AuthChallenge(AuthChallenge {
                    protocol_version: PROTOCOL_VERSION,
                    hub_id: "openplaten-hub-main".to_string(),
                    session_id: 42,
                    negotiated_caps: 0x07,
                    hub_nonce: [0x33u8; 32],
                    hub_mac: mac,
                }),
            ),
            Envelope::new(
                6,
                Some(5),
                Payload::AuthResponse(AuthResponse {
                    session_id: 42,
                    device_mac: [0x44u8; 32],
                }),
            ),
        ]);
    }

    #[test]
    fn round_trip_telemetry_error_and_input_messages() {
        assert_round_trip(vec![
            Envelope::new(
                5,
                Some(3),
                Payload::Telemetry(Telemetry {
                    power: PowerTelemetry {
                        battery_present: Some(true),
                        external_power: Some(true),
                        charging: Some(true),
                        usb_bus_active: true,
                        voltage_mv: Some(4120),
                        current_ma: Some(-420),
                        state_of_charge: Some(85),
                        measurement_source: MeasurementSource::FuelGaugeI2c,
                        sample_age_ms: 250,
                    },
                    wifi_rssi_dbm: Some(-58),
                    free_internal_sram_bytes: 180_224,
                    largest_dma_block_bytes: 65_536,
                    free_psram_bytes: 4_194_304,
                    active_transport: ActiveTransport::Usb,
                    display_state: DisplayState::On,
                    rgb_underrun_count: 0,
                    uptime_ms: 90_000,
                }),
            ),
            Envelope::new(
                6,
                None,
                Payload::Error(ProtoError {
                    code: ProtoErrorCode::StaleRev,
                    ref_seq: Some(5),
                    message: Some("scene rev mismatch".to_string()),
                }),
            ),
            Envelope::new(
                7,
                None,
                Payload::InputEvent(InputEvent {
                    event_id: 101,
                    scene_revision: 3,
                    widget_id: "btn_mute".to_string(),
                    kind: InputKind::Press,
                    value: None,
                }),
            ),
            Envelope::new(
                8,
                None,
                Payload::ReleaseAll(ReleaseAll {
                    reason: ReleaseReason::SessionDrop,
                }),
            ),
        ]);
    }

    #[test]
    fn round_trip_scene_messages() {
        let sha = [0xABu8; 32];
        let hash16: [u8; 16] = sha[..16].try_into().expect("16 bytes");
        assert_round_trip(vec![
            Envelope::new(
                9,
                None,
                Payload::SceneBegin(SceneBegin {
                    rev: 4,
                    total_len: 1024,
                    sha256: sha,
                }),
            ),
            Envelope::new(
                10,
                None,
                Payload::SceneChunk(SceneChunk {
                    rev: 4,
                    offset: 0,
                    data: vec![1, 2, 3, 4],
                }),
            ),
            Envelope::new(11, None, Payload::SceneCommit(SceneCommit { rev: 4 })),
            Envelope::new(
                12,
                None,
                Payload::SceneApplied(SceneApplied {
                    rev: 4,
                    ok: true,
                    err: None,
                }),
            ),
            Envelope::new(
                13,
                None,
                Payload::ResyncRequired(ResyncRequired { cur_rev: 3 }),
            ),
            Envelope::new(
                14,
                None,
                Payload::WidgetPatch(WidgetPatch {
                    base_rev: 4,
                    patch_seq: 12,
                    deltas: vec![WidgetDelta {
                        widget_id: "slider_vol".to_string(),
                        label: Some("Master".to_string()),
                        sublabel: Some("65%".to_string()),
                        bg_rgb: Some(0x001E_1E2E),
                        fg_rgb: Some(0x00CD_D6F4),
                        value: Some(650),
                        sparkline_push: None,
                        img_hash16: Some(hash16),
                        active: Some(true),
                        visible: Some(true),
                        enabled: Some(true),
                    }],
                    active_tab_id: None,
                }),
            ),
            Envelope::new(
                15,
                None,
                Payload::WidgetPatch(WidgetPatch {
                    base_rev: 4,
                    patch_seq: 13,
                    deltas: Vec::new(),
                    active_tab_id: Some("utilities".to_string()),
                }),
            ),
            Envelope::new(
                16,
                None,
                Payload::Toast(Toast {
                    message: "Connected".to_string(),
                    duration_ms: 2000,
                }),
            ),
        ]);
    }

    #[test]
    fn round_trip_asset_and_admin_messages() {
        let sha = [0xABu8; 32];
        let hash16: [u8; 16] = sha[..16].try_into().expect("16 bytes");
        assert_round_trip(vec![
            Envelope::new(
                16,
                None,
                Payload::AssetPutStart(AssetPutStart {
                    hash16,
                    fmt: AssetFormat::Rgb565a8,
                    width: 64,
                    height: 64,
                    total_len: 12288,
                    target: AssetTarget::Flash,
                    sha256_full: sha,
                }),
            ),
            Envelope::new(
                17,
                None,
                Payload::AssetPutChunk(AssetPutChunk {
                    hash16,
                    offset: 0,
                    data: vec![0x55; 16],
                }),
            ),
            Envelope::new(18, None, Payload::AssetPutCommit(AssetPutCommit { hash16 })),
            Envelope::new(
                19,
                None,
                Payload::AssetAck(AssetAck {
                    hash16,
                    next_offset: 12288,
                    ok: true,
                    err: None,
                }),
            ),
            Envelope::new(20, None, Payload::Reboot(Reboot { delay_ms: 500 })),
            Envelope::new(
                21,
                None,
                Payload::EnterBootloader(EnterBootloader {
                    confirm_magic: ENTER_BOOTLOADER_MAGIC,
                }),
            ),
        ]);
    }

    #[test]
    fn bstr_fields_encode_as_major_type_2_and_enums_as_uint() {
        let env = Envelope::new(
            1,
            None,
            Payload::SceneBegin(SceneBegin {
                rev: 1,
                total_len: 100,
                sha256: [0xEE; 32],
            }),
        );
        let bytes = encode_envelope(&env).expect("encode");
        // Key 2 inside scene_begin must be followed by 0x58 0x20 (32-byte bstr)
        assert!(
            bytes.windows(3).any(|w| w == [0x02, 0x58, 0x20]),
            "expected 32-byte bstr header in {bytes:02x?}"
        );

        let ping_env = Envelope::new(
            1,
            None,
            Payload::CreditGrant(CreditGrant {
                lane: Lane::Bulk,
                credits: 4,
            }),
        );
        let grant_bytes = encode_envelope(&ping_env).expect("encode");
        // Payload map is {0: 1, 1: 4} => A2 00 01 01 04
        assert!(
            grant_bytes.ends_with(&[0xA2, 0x00, 0x01, 0x01, 0x04]),
            "expected bare integer enum in {grant_bytes:02x?}"
        );
    }

    #[test]
    fn forward_compat_ignores_unknown_keys_and_unknown_msg_type() {
        // Envelope with unknown key 99 and unknown msg_type 250 with payload {0: "future"}
        // {0: 7, 2: 250, 3: {0: "future"}, 99: true}
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.map(4)
            .and_then(|e| e.u8(0)?.u64(7))
            .and_then(|e| e.u8(2)?.u32(250))
            .and_then(|e| e.u8(3)?.map(1)?.u8(0)?.str("future"))
            .and_then(|e| e.u8(99)?.bool(true))
            .expect("encode");

        let decoded = decode_envelope(&buf).expect("forward-compat decode");
        assert_eq!(decoded.seq, 7);
        assert_eq!(decoded.msg_type(), MsgType::Unknown(250));
        assert!(matches!(
            decoded.payload,
            Payload::Unknown { msg_type: 250, .. }
        ));

        // Known Ping with unknown extra key 99 inside payload AND out-of-order envelope keys (3 before 2)
        // {3: {0: 500, 99: "ignored"}, 2: 2, 0: 9}
        let mut buf2 = Vec::new();
        let mut enc2 = Encoder::new(&mut buf2);
        enc2.map(3)
            .and_then(|e| e.u8(3)?.map(2)?.u8(0)?.u64(500)?.u8(99)?.str("ignored"))
            .and_then(|e| e.u8(2)?.u32(2))
            .and_then(|e| e.u8(0)?.u64(9))
            .expect("encode");

        let decoded2 = decode_envelope(&buf2).expect("out-of-order + extra key decode");
        assert_eq!(
            decoded2,
            Envelope::new(9, None, Payload::Ping(PingPong { ts_ms: 500 }))
        );
    }

    #[test]
    fn strict_validator_rejects_duplicate_keys_and_deep_nesting() {
        // Duplicate key 0 in map: {0: 1, 0: 2} => A2 00 01 00 02
        let dup_simple = [0xA2, 0x00, 0x01, 0x00, 0x02];
        assert!(matches!(
            validate_cbor_strict(&dup_simple),
            Err(ProtocolError::DuplicateMapKey)
        ));

        // Duplicate key 0 where second encoding is non-minimal (0x18 0x00 == 0): A2 00 01 18 00 02
        let dup_non_minimal = [0xA2, 0x00, 0x01, 0x18, 0x00, 0x02];
        assert!(matches!(
            validate_cbor_strict(&dup_non_minimal),
            Err(ProtocolError::DuplicateMapKey)
        ));

        // Depth 8 nested arrays: OK
        let depth8 = [0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x80];
        validate_cbor_strict(&depth8).expect("depth 8 should pass");

        // Depth 9 nested arrays: rejected
        let depth9 = [0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x80];
        assert!(matches!(
            validate_cbor_strict(&depth9),
            Err(ProtocolError::NestingTooDeep { max: 8 })
        ));

        // Forged massive array length bomb (0x9A 0xFF 0xFF 0xFF 0xFF) rejected instantly
        let bomb = [0x9A, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(matches!(
            validate_cbor_strict(&bomb),
            Err(ProtocolError::MalformedCbor(_))
        ));

        // Indefinite-length map rejected
        let indef = [0xBF, 0xFF];
        assert!(matches!(
            validate_cbor_strict(&indef),
            Err(ProtocolError::IndefiniteLengthNotAllowed)
        ));

        // Trailing garbage byte rejected
        let trailing = [0xA0, 0x00];
        assert!(matches!(
            validate_cbor_strict(&trailing),
            Err(ProtocolError::TrailingBytes { count: 1 })
        ));
    }

    #[test]
    fn semantic_validation_enforces_telemetry_input_and_patch_bounds() {
        let bad_soc = Envelope::new(
            1,
            None,
            Payload::Telemetry(Telemetry {
                power: PowerTelemetry {
                    battery_present: Some(true),
                    external_power: None,
                    charging: None,
                    usb_bus_active: false,
                    voltage_mv: None,
                    current_ma: None,
                    state_of_charge: Some(101),
                    measurement_source: MeasurementSource::FuelGaugeI2c,
                    sample_age_ms: 0,
                },
                wifi_rssi_dbm: None,
                free_internal_sram_bytes: 1,
                largest_dma_block_bytes: 1,
                free_psram_bytes: 1,
                active_transport: ActiveTransport::None,
                display_state: DisplayState::On,
                rgb_underrun_count: 0,
                uptime_ms: 1,
            }),
        );
        assert!(matches!(
            validate_envelope(&bad_soc),
            Err(ProtocolError::Validation {
                field: "telemetry.power.state_of_charge",
                ..
            })
        ));

        let bad_widget = Envelope::new(
            1,
            None,
            Payload::InputEvent(InputEvent {
                event_id: 1,
                scene_revision: 1,
                widget_id: "w".repeat(65),
                kind: InputKind::Press,
                value: None,
            }),
        );
        assert!(matches!(
            validate_envelope(&bad_widget),
            Err(ProtocolError::Validation {
                field: "input_event.widget_id",
                ..
            })
        ));

        let too_many_deltas = (0..33)
            .map(|i| WidgetDelta {
                widget_id: format!("w{i}"),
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
            })
            .collect();
        let bad_patch = Envelope::new(
            1,
            None,
            Payload::WidgetPatch(WidgetPatch {
                base_rev: 1,
                patch_seq: 1,
                deltas: too_many_deltas,
                active_tab_id: None,
            }),
        );
        assert!(matches!(
            validate_envelope(&bad_patch),
            Err(ProtocolError::Validation {
                field: "widget_patch.deltas",
                ..
            })
        ));
    }

    #[test]
    fn semantic_validation_enforces_widget_patch_active_tab_id_bounds() {
        let empty_tab_patch = Envelope::new(
            1,
            None,
            Payload::WidgetPatch(WidgetPatch {
                base_rev: 1,
                patch_seq: 2,
                deltas: Vec::new(),
                active_tab_id: Some(String::new()),
            }),
        );
        assert!(matches!(
            validate_envelope(&empty_tab_patch),
            Err(ProtocolError::Validation {
                field: "widget_patch.active_tab_id",
                ..
            })
        ));

        let long_tab_patch = Envelope::new(
            1,
            None,
            Payload::WidgetPatch(WidgetPatch {
                base_rev: 1,
                patch_seq: 3,
                deltas: Vec::new(),
                active_tab_id: Some("t".repeat(MAX_WIDGET_ID_LEN + 1)),
            }),
        );
        assert!(matches!(
            validate_envelope(&long_tab_patch),
            Err(ProtocolError::Validation {
                field: "widget_patch.active_tab_id",
                ..
            })
        ));
    }

    #[test]
    fn widget_patch_active_tab_id_encodes_key_3_and_skips_when_none() {
        let without_tab = Envelope::new(
            1,
            None,
            Payload::WidgetPatch(WidgetPatch {
                base_rev: 2,
                patch_seq: 5,
                deltas: Vec::new(),
                active_tab_id: None,
            }),
        );
        let bytes_none = encode_envelope(&without_tab).expect("encode without active_tab_id");
        // Payload map is {0: 2, 1: 5, 2: []} => A3 00 02 01 05 02 80
        assert!(
            bytes_none.ends_with(&[0xA3, 0x00, 0x02, 0x01, 0x05, 0x02, 0x80]),
            "expected 3-key map omitting key 3, got {bytes_none:02x?}"
        );
        assert_eq!(decode_envelope(&bytes_none).expect("decode"), without_tab);

        let with_tab = Envelope::new(
            2,
            None,
            Payload::WidgetPatch(WidgetPatch {
                base_rev: 2,
                patch_seq: 6,
                deltas: Vec::new(),
                active_tab_id: Some("utilities".to_owned()),
            }),
        );
        let bytes_some = encode_envelope(&with_tab).expect("encode with active_tab_id");
        // Payload map is {0: 2, 1: 6, 2: [], 3: "utilities"} => A4 00 02 01 06 02 80 03 69 "utilities"
        let mut expected_tail = vec![0xA4, 0x00, 0x02, 0x01, 0x06, 0x02, 0x80, 0x03, 0x69];
        expected_tail.extend_from_slice(b"utilities");
        assert!(
            bytes_some.ends_with(&expected_tail),
            "expected 4-key map with key 3 = \"utilities\", got {bytes_some:02x?}"
        );
        assert_eq!(decode_envelope(&bytes_some).expect("decode"), with_tab);
    }

    #[test]
    fn semantic_validation_enforces_chunk_and_admin_bounds() {
        let bad_chunk = Envelope::new(
            1,
            None,
            Payload::AssetPutChunk(AssetPutChunk {
                hash16: [0; 16],
                offset: 0,
                data: vec![0; MAX_ASSET_CHUNK + 1],
            }),
        );
        assert!(matches!(
            validate_envelope(&bad_chunk),
            Err(ProtocolError::Validation {
                field: "asset_put_chunk.data",
                ..
            })
        ));

        let bad_magic = Envelope::new(
            1,
            None,
            Payload::EnterBootloader(EnterBootloader {
                confirm_magic: 0xDEAD_BEEF,
            }),
        );
        assert!(matches!(
            validate_envelope(&bad_magic),
            Err(ProtocolError::Validation {
                field: "enter_bootloader.confirm_magic",
                ..
            })
        ));
    }

    #[test]
    fn unknown_payload_validation_enforces_cbor_depth_and_unmodeled_msg_type() {
        // Modeled MsgType (Ping = 2) cannot be wrapped in Payload::Unknown
        let modeled_unknown = Envelope::new(
            1,
            None,
            Payload::Unknown {
                msg_type: MsgType::Ping.as_u32(),
                raw_cbor: vec![0xA0],
            },
        );
        assert!(matches!(
            validate_envelope(&modeled_unknown),
            Err(ProtocolError::Validation {
                field: "envelope.payload",
                ..
            })
        ));

        // Depth 8 raw_cbor inside Envelope (depth 1) would total depth 9 -> rejected
        let depth8_raw = vec![0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x80];
        let too_deep_unknown = Envelope::new(
            1,
            None,
            Payload::Unknown {
                msg_type: 250,
                raw_cbor: depth8_raw,
            },
        );
        assert!(matches!(
            validate_envelope(&too_deep_unknown),
            Err(ProtocolError::NestingTooDeep { max: 7 })
        ));

        // Invalid raw CBOR (duplicate key) rejected
        let dup_key_unknown = Envelope::new(
            1,
            None,
            Payload::Unknown {
                msg_type: 250,
                raw_cbor: vec![0xA2, 0x00, 0x01, 0x00, 0x02],
            },
        );
        assert!(matches!(
            validate_envelope(&dup_key_unknown),
            Err(ProtocolError::DuplicateMapKey)
        ));

        // Depth 7 raw_cbor for unmodeled msg_type (250) -> valid and round-trips at total depth 8
        let depth7_raw = vec![0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x80];
        let ok_unknown = Envelope::new(
            1,
            None,
            Payload::Unknown {
                msg_type: 250,
                raw_cbor: depth7_raw,
            },
        );
        let wire = encode_envelope(&ok_unknown).expect("encode depth-7 unknown");
        let decoded = decode_envelope(&wire).expect("decode depth-7 unknown");
        assert_eq!(decoded, ok_unknown);
    }

    #[test]
    fn handshake_validation_enforces_nonces_and_session_ids() {
        let base_hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: "openplaten-lcd5-001".to_string(),
            boot_id: 1,
            fw_version: "0.1.0".to_string(),
            capabilities: 1,
            screen_w: 1024,
            screen_h: 600,
            scene_revision: 0,
            scene_hash: None,
            auth_nonce: None,
            auth_mac: None,
        };
        assert!(matches!(
            validate_envelope(&Envelope::new(1, None, Payload::Hello(base_hello.clone()))),
            Err(ProtocolError::Validation {
                field: "hello.auth_nonce",
                ..
            })
        ));
        let zero_nonce_hello = Hello {
            auth_nonce: Some([0u8; 32]),
            ..base_hello
        };
        assert!(matches!(
            validate_envelope(&Envelope::new(1, None, Payload::Hello(zero_nonce_hello))),
            Err(ProtocolError::Validation {
                field: "hello.auth_nonce",
                ..
            })
        ));

        let bad_challenge_zero_nonce = AuthChallenge {
            protocol_version: PROTOCOL_VERSION,
            hub_id: "hub-1".to_string(),
            session_id: 1,
            negotiated_caps: 1,
            hub_nonce: [0u8; 32],
            hub_mac: [0x11u8; 32],
        };
        assert!(matches!(
            validate_envelope(&Envelope::new(
                1,
                None,
                Payload::AuthChallenge(bad_challenge_zero_nonce.clone())
            )),
            Err(ProtocolError::Validation {
                field: "auth_challenge.hub_nonce",
                ..
            })
        ));

        let bad_challenge_sid = AuthChallenge {
            session_id: 0,
            hub_nonce: [0x22u8; 32],
            ..bad_challenge_zero_nonce
        };
        assert!(matches!(
            validate_envelope(&Envelope::new(
                1,
                None,
                Payload::AuthChallenge(bad_challenge_sid)
            )),
            Err(ProtocolError::Validation {
                field: "auth_challenge.session_id",
                ..
            })
        ));

        let bad_resp_sid = AuthResponse {
            session_id: 0,
            device_mac: [0x33u8; 32],
        };
        assert!(matches!(
            validate_envelope(&Envelope::new(1, None, Payload::AuthResponse(bad_resp_sid))),
            Err(ProtocolError::Validation {
                field: "auth_response.session_id",
                ..
            })
        ));

        assert!(MsgType::AuthChallenge.is_credit_exempt());
        assert!(MsgType::AuthResponse.is_credit_exempt());
        assert!(MsgType::AuthChallenge.is_modeled());
        assert!(MsgType::AuthResponse.is_modeled());
    }

    #[test]
    fn provision_net_and_ack_round_trip_bstr_zeroize_and_redacted_debug() {
        assert_eq!(MsgType::ProvisionNet.as_u32(), 70);
        assert_eq!(MsgType::ProvisionNetAck.as_u32(), 71);
        assert_eq!(MsgType::from_u32(70), MsgType::ProvisionNet);
        assert_eq!(MsgType::from_u32(71), MsgType::ProvisionNetAck);
        assert_eq!(MsgType::ProvisionNet.lane(), Lane::Control);
        assert_eq!(MsgType::ProvisionNetAck.lane(), Lane::Control);
        assert!(!MsgType::ProvisionNet.is_credit_exempt());
        assert!(MsgType::ProvisionNetAck.is_credit_exempt());
        assert!(MsgType::ProvisionNet.is_modeled());
        assert!(MsgType::ProvisionNetAck.is_modeled());

        let sha = [0xCDu8; 32];
        let secret_pass = "SuperSecretWiFiPass!99";
        let secret_psk = b"rotation-psk-0123456789abcdef".to_vec();
        let req = ProvisionNet {
            wifi_ssid: Some("StudioWiFi".to_owned()),
            wifi_pass: Some(secret_pass.to_owned()),
            hub_wss_url: Some("wss://192.168.0.121:4171/ws/deck".to_owned()),
            hub_cert_pem: Some(
                "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n".to_owned(),
            ),
            hub_cert_sha256: Some(sha),
            psk: Some(secret_psk.clone()),
        };

        // Redacted Debug must NEVER contain plaintext wifi_pass or psk!
        let debug_str = format!("{req:?}");
        assert!(!debug_str.contains(secret_pass));
        assert!(!debug_str.contains("rotation-psk"));
        assert!(debug_str.contains("[REDACTED]"));
        assert!(debug_str.contains("StudioWiFi"));

        let env_req = Envelope::new(70, None, Payload::ProvisionNet(req.clone()));
        let wire_req = encode_envelope(&env_req).expect("encode ProvisionNet");
        // Verify key 4 (hub_cert_sha256) encodes as 32-byte CBOR bstr (0x58 0x20)
        assert!(
            wire_req.windows(3).any(|w| w == [0x04, 0x58, 0x20]),
            "expected 32-byte bstr for key 4 in {wire_req:02x?}"
        );
        // Verify key 5 (psk) encodes as CBOR bstr (major type 2: 0x58 <len>)
        assert!(
            wire_req
                .windows(3)
                .any(|w| w == [0x05, 0x58, secret_psk.len() as u8]),
            "expected bstr for key 5 in {wire_req:02x?}"
        );
        let decoded_req = decode_envelope(&wire_req).expect("decode ProvisionNet");
        assert_eq!(decoded_req, env_req);

        // Open Wi-Fi (empty wifi_pass) + minimal ProvisionNet round-trip
        let open_wifi = ProvisionNet {
            wifi_ssid: Some("GuestOpen".to_owned()),
            wifi_pass: Some(String::new()),
            hub_wss_url: None,
            hub_cert_pem: None,
            hub_cert_sha256: None,
            psk: None,
        };
        assert_round_trip(vec![
            Envelope::new(71, None, Payload::ProvisionNet(open_wifi)),
            Envelope::new(
                72,
                Some(70),
                Payload::ProvisionNetAck(ProvisionNetAck {
                    ok: true,
                    wifi_configured: true,
                    wss_configured: true,
                    err: None,
                    wifi_ip: Some("192.168.0.55".to_owned()),
                }),
            ),
            Envelope::new(
                73,
                Some(71),
                Payload::ProvisionNetAck(ProvisionNetAck {
                    ok: false,
                    wifi_configured: false,
                    wss_configured: false,
                    err: Some("NVS write failed".to_owned()),
                    wifi_ip: None,
                }),
            ),
        ]);

        // Zeroize wipes secret fields cleanly
        let mut to_wipe = req;
        to_wipe.zeroize();
        assert!(to_wipe.wifi_pass.is_none());
        assert!(to_wipe.psk.is_none());
        assert!(to_wipe.wifi_ssid.is_none());
    }

    #[test]
    fn provision_net_and_ack_validation_enforces_bounds_and_schemes() {
        type Mutator = fn(&mut ProvisionNet);
        let cases: &[(&str, Mutator)] = &[
            ("provision_net.wifi_ssid", |p| {
                p.wifi_ssid = Some(String::new());
            }),
            ("provision_net.wifi_ssid", |p| {
                p.wifi_ssid = Some("a".repeat(MAX_WIFI_SSID_LEN + 1));
            }),
            ("provision_net.wifi_ssid", |p| {
                p.wifi_ssid = Some("my\x00wifi".to_owned());
            }),
            ("provision_net.wifi_pass", |p| {
                p.wifi_pass = Some("pw\x00123".to_owned());
            }),
            ("provision_net.wifi_pass", |p| {
                p.wifi_pass = Some("p".repeat(MAX_WIFI_PASS_LEN + 1));
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some("ws://192.168.0.10:4171/ws/deck".to_owned());
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some("wss://".to_owned());
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some("wss:///ws/deck".to_owned());
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some("wss://user@192.168.0.10:4171/ws/deck".to_owned());
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some("wss://192.168.0.10:4171/ws/deck#frag".to_owned());
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some("wss://192.168.0.10:4171/caf\u{00e9}".to_owned());
            }),
            ("provision_net.hub_wss_url", |p| {
                p.hub_wss_url = Some(format!("wss://{}/ws/deck", "a".repeat(190)));
            }),
            ("provision_net.hub_cert_pem", |p| {
                p.hub_cert_pem = Some("x".repeat(MAX_HUB_CERT_PEM_LEN + 1));
            }),
            ("provision_net.hub_cert_pem", |p| {
                p.hub_cert_pem = Some("-----BEGIN CERTIFICATE-----\x00".to_owned());
            }),
            ("provision_net.hub_cert_sha256", |p| {
                p.hub_cert_sha256 = Some([0u8; 32]);
            }),
            ("provision_net.psk", |p| p.psk = Some(vec![0xAA; 15])),
            ("provision_net.psk", |p| p.psk = Some(vec![0xAA; 65])),
        ];

        for &(expected_field, mutate) in cases {
            let mut p = ProvisionNet {
                wifi_ssid: None,
                wifi_pass: None,
                hub_wss_url: None,
                hub_cert_pem: None,
                hub_cert_sha256: None,
                psk: None,
            };
            mutate(&mut p);
            let err = validate_envelope(&Envelope::new(1, None, Payload::ProvisionNet(p)))
                .expect_err("invalid ProvisionNet must fail validation");
            assert!(
                matches!(err, ProtocolError::Validation { field, .. } if field == expected_field),
                "expected {expected_field}, got {err:?}"
            );
        }

        // ProvisionNetAck wifi_ip > 45 bytes rejected
        assert!(matches!(
            validate_envelope(&Envelope::new(
                1,
                None,
                Payload::ProvisionNetAck(ProvisionNetAck {
                    ok: true,
                    wifi_configured: true,
                    wss_configured: true,
                    err: None,
                    wifi_ip: Some("1".repeat(MAX_WIFI_IP_LEN + 1)),
                })
            )),
            Err(ProtocolError::Validation {
                field: "provision_net_ack.wifi_ip",
                ..
            })
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn round_trip_and_validate_overlay_messages() {
        let show = OverlayShow {
            overlay_id: "rex_picker".to_owned(),
            title: "Rex Agents".to_owned(),
            subtitle: Some("Tap an agent to jump".to_owned()),
            items: vec![
                OverlayItem {
                    id: "block:01a2".to_owned(),
                    label: "codex".to_owned(),
                    sublabel: Some("Approve deploy?".to_owned()),
                    badge: Some("WAIT".to_owned()),
                    accent_rgb: Some(0x00F5_9E0B),
                    disabled: None,
                },
                OverlayItem {
                    id: "block:01a3".to_owned(),
                    label: "antigravity".to_owned(),
                    sublabel: Some("Finished build".to_owned()),
                    badge: Some("NEW".to_owned()),
                    accent_rgb: Some(0x0010_B981),
                    disabled: Some(false),
                },
            ],
            timeout_ms: Some(15_000),
        };
        let dismiss = OverlayDismiss {
            overlay_id: Some("rex_picker".to_owned()),
        };
        let select = OverlaySelect {
            overlay_id: "rex_picker".to_owned(),
            item_id: "block:01a2".to_owned(),
            index: 0,
        };

        for payload in [
            Payload::OverlayShow(show.clone()),
            Payload::OverlayDismiss(dismiss),
            Payload::OverlaySelect(select),
        ] {
            let env = Envelope::new(9, Some(8), payload);
            let encoded = encode_envelope(&env).expect("encode overlay");
            let decoded = decode_envelope(&encoded).expect("decode overlay");
            assert_eq!(decoded, env);
        }

        // Worst-case 12 maximal items still fits inside MAX_CBOR_PAYLOAD (4096 B)
        let max_show = OverlayShow {
            overlay_id: "o".repeat(MAX_OVERLAY_ID_LEN),
            title: "T".repeat(MAX_OVERLAY_TITLE_LEN),
            subtitle: Some("S".repeat(MAX_OVERLAY_SUBTITLE_LEN)),
            items: (0..MAX_OVERLAY_ITEMS)
                .map(|i| OverlayItem {
                    id: format!("{i:02}{}", "i".repeat(MAX_OVERLAY_ID_LEN - 2)),
                    label: "L".repeat(MAX_OVERLAY_TITLE_LEN),
                    sublabel: Some("D".repeat(MAX_OVERLAY_SUBTITLE_LEN)),
                    badge: Some("B".repeat(MAX_OVERLAY_BADGE_LEN)),
                    accent_rgb: Some(0x00FF_FFFF),
                    disabled: Some(false),
                })
                .collect(),
            timeout_ms: Some(MAX_OVERLAY_TIMEOUT_MS),
        };
        let max_encoded = encode_envelope(&Envelope::new(10, None, Payload::OverlayShow(max_show)))
            .expect("maximal 12-item overlay fits in 4096B CBOR frame");
        assert!(max_encoded.len() <= MAX_CBOR_PAYLOAD);

        // Bounds failures
        let mut empty_items = show.clone();
        empty_items.items.clear();
        assert!(matches!(
            validate_envelope(&Envelope::new(1, None, Payload::OverlayShow(empty_items))),
            Err(ProtocolError::Validation {
                field: "overlay_show.items",
                ..
            })
        ));
        let mut bad_timeout = show;
        bad_timeout.timeout_ms = Some(MAX_OVERLAY_TIMEOUT_MS + 1);
        assert!(matches!(
            validate_envelope(&Envelope::new(1, None, Payload::OverlayShow(bad_timeout))),
            Err(ProtocolError::Validation {
                field: "overlay_show.timeout_ms",
                ..
            })
        ));
        assert!(matches!(
            validate_envelope(&Envelope::new(
                1,
                None,
                Payload::OverlaySelect(OverlaySelect {
                    overlay_id: "rex".to_owned(),
                    item_id: "a".to_owned(),
                    index: 12,
                })
            )),
            Err(ProtocolError::Validation {
                field: "overlay_select.index",
                ..
            })
        ));

        // L1: modeled overlay message types must reject Payload::Unknown smuggling
        for mt in [
            MsgType::OverlayShow,
            MsgType::OverlayDismiss,
            MsgType::OverlaySelect,
        ] {
            assert!(mt.is_modeled());
            assert!(matches!(
                validate_envelope(&Envelope::new(
                    1,
                    None,
                    Payload::Unknown {
                        msg_type: mt.as_u32(),
                        raw_cbor: vec![0xA0],
                    }
                )),
                Err(ProtocolError::Validation {
                    field: "envelope.payload",
                    ..
                })
            ));
        }

        // H1: ShortClick round-trips cleanly
        let sc = Envelope::new(
            11,
            None,
            Payload::InputEvent(InputEvent {
                event_id: 42,
                scene_revision: 9,
                widget_id: "btn_rex_focus".to_owned(),
                kind: InputKind::ShortClick,
                value: None,
            }),
        );
        assert_eq!(decode_envelope(&encode_envelope(&sc).unwrap()).unwrap(), sc);
    }
}
