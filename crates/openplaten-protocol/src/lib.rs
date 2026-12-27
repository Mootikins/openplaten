//! Canonical wire protocol crate for `OpenPlaten`.
//!
//! Provides:
//! - Integer-keyed canonical CBOR message types matching `protocol/schema.cddl` 1:1
//! - Strict pre-decode CBOR validator (bounds, nesting depth, duplicate-key rejection)
//! - CRC-16/IBM-3740 (CCITT-FALSE) + COBS USB serial framing + `UsbCobsCodec`
//! - Constant-time HMAC-SHA256 challenge-response authentication helpers
//! - Dual-lane (Control / Bulk) credit-window flow control and priority scheduling

pub mod auth;
pub mod cobs;
pub mod crc16;
pub mod flow;
pub mod framing;
pub mod types;
#[cfg(feature = "vectors")]
pub mod vectors;

/// Canonical wire protocol version (`protocol/schema.cddl`).
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum CBOR payload size in bytes (both WebSocket and USB).
pub const MAX_CBOR_PAYLOAD: usize = 4096;

/// Length of little-endian CRC-16 trailer in USB frames.
pub const CRC16_LEN: usize = 2;

/// Maximum unencoded USB frame size in bytes (`MAX_CBOR_PAYLOAD + CRC16_LEN`).
pub const MAX_UNENCODED_USB: usize = 4098;

/// Maximum USB wire frame size in bytes including trailing `0x00` COBS delimiter.
pub const MAX_WIRE_USB_FRAME: usize = 4120;

/// Maximum allowed CBOR container/tag nesting depth.
pub const MAX_NESTING_DEPTH: usize = 8;

/// Maximum asset chunk payload size in bytes.
pub const MAX_ASSET_CHUNK: usize = 2048;

/// Maximum scene chunk payload size in bytes.
pub const MAX_SCENE_CHUNK: usize = 2048;

/// Maximum widget deltas allowed in a single [`WidgetPatch`].
pub const MAX_PATCHES_PER_FRAME: usize = 32;

/// Maximum UTF-8 byte length of widget identifiers.
pub const MAX_WIDGET_ID_LEN: usize = 64;

/// Maximum UTF-8 byte length of widget labels and sublabels.
pub const MAX_LABEL_LEN: usize = 128;

/// Maximum UTF-8 byte length of device/hub identifiers.
pub const MAX_DEVICE_ID_LEN: usize = 64;

/// Maximum UTF-8 byte length of firmware/hub version strings.
pub const MAX_FW_VERSION_LEN: usize = 32;

/// Maximum UTF-8 byte length of POSIX TZ strings.
pub const MAX_POSIX_TZ_LEN: usize = 64;

/// Maximum UTF-8 byte length of error/toast/reason messages.
pub const MAX_MESSAGE_LEN: usize = 128;

/// Maximum UTF-8 byte length of overlay/item identifiers in [`OverlayShow`]/[`OverlaySelect`].
pub const MAX_OVERLAY_ID_LEN: usize = 64;

/// Maximum UTF-8 byte length of modal title / item primary label in [`OverlayShow`].
pub const MAX_OVERLAY_TITLE_LEN: usize = 64;

/// Maximum UTF-8 byte length of modal subtitle / item sublabel in [`OverlayShow`].
pub const MAX_OVERLAY_SUBTITLE_LEN: usize = 96;

/// Maximum UTF-8 byte length of item badge pill text in [`OverlayItem`].
pub const MAX_OVERLAY_BADGE_LEN: usize = 16;

/// Maximum selectable rows in a single [`OverlayShow`] modal (guaranteed to fit in 4,096 B CBOR).
pub const MAX_OVERLAY_ITEMS: usize = 12;

/// Maximum auto-dismiss timeout (in milliseconds) for [`OverlayShow`] (`0` = no auto-dismiss).
pub const MAX_OVERLAY_TIMEOUT_MS: u32 = 60_000;

/// Device capability bitmask flag indicating support for [`OverlayShow`]/[`OverlayDismiss`]/[`OverlaySelect`]
/// and [`InputKind::ShortClick`] (`Hello.capabilities` / `HelloAck.negotiated_caps`).
pub const CAP_OVERLAY_MODAL: u32 = 1 << 4;

/// Maximum UTF-8 byte length of Wi-Fi SSID in [`ProvisionNet`].
pub const MAX_WIFI_SSID_LEN: usize = 32;

/// Maximum UTF-8 byte length of Wi-Fi passphrase in [`ProvisionNet`].
pub const MAX_WIFI_PASS_LEN: usize = 64;

/// Maximum UTF-8 byte length of `hub_wss_url` in [`ProvisionNet`].
pub const MAX_HUB_WSS_URL_LEN: usize = 192;

/// Maximum UTF-8 byte length of `hub_cert_pem` in [`ProvisionNet`].
pub const MAX_HUB_CERT_PEM_LEN: usize = 2048;

/// Maximum byte length of optional PSK rotation material in [`ProvisionNet`].
pub const MAX_PROVISION_PSK_LEN: usize = 64;

/// Maximum UTF-8 byte length of IP address string in [`ProvisionNetAck`].
pub const MAX_WIFI_IP_LEN: usize = 45;

/// Confirmation magic required for [`EnterBootloader`].
pub const ENTER_BOOTLOADER_MAGIC: u32 = 0xB007_10AD;

pub use auth::{
    AuthError, DOMAIN_DEVICE_AUTH, DOMAIN_DEVICE_TRANSCRIPT, DOMAIN_HUB_AUTH,
    DOMAIN_HUB_TRANSCRIPT, HandshakeTranscript, MIN_PSK_LEN, Psk, compute_auth_mac,
    compute_transcript_mac, verify_auth_mac, verify_transcript_mac,
};
pub use cobs::{CobsError, MAX_ENCODED_COBS};
pub use crc16::{crc16, crc16_from_le_bytes, crc16_to_le_bytes, crc16_update};
pub use flow::{CreditWindow, DEFAULT_MAX_CONTROL_BURST, FlowConfig, FlowError, PriorityScheduler};
pub use framing::{
    FRAME_DELIMITER, FrameError, MIN_UNENCODED_USB_FRAME, UsbCobsCodec, decode_usb_frame,
    encode_usb_frame,
};
pub use types::{
    ActiveTransport, AssetAck, AssetFormat, AssetPutChunk, AssetPutCommit, AssetPutStart,
    AssetTarget, AuthChallenge, AuthResponse, CreditGrant, DisplayState, EnterBootloader, Envelope,
    Hello, HelloAck, InputEvent, InputKind, Lane, MeasurementSource, MsgType, OverlayDismiss,
    OverlayItem, OverlaySelect, OverlayShow, Payload, PingPong, PowerTelemetry, ProtoError,
    ProtoErrorCode, ProtocolError, ProvisionNet, ProvisionNetAck, Reboot, ReleaseAll,
    ReleaseReason, ResyncRequired, SceneApplied, SceneBegin, SceneChunk, SceneCommit, Superseded,
    Telemetry, Toast, WidgetDelta, WidgetPatch, decode_envelope, encode_envelope,
    validate_cbor_strict, validate_envelope,
};
