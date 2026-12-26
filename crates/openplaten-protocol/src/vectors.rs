//! Golden interoperability test vectors shared between Rust (`openplaten-protocol`) and C++ firmware.

use serde::{Deserialize, Serialize};

use crate::auth::{
    DOMAIN_DEVICE_TRANSCRIPT, DOMAIN_HUB_AUTH, DOMAIN_HUB_TRANSCRIPT, HandshakeTranscript,
    compute_auth_mac, compute_transcript_mac,
};
use crate::cobs;
use crate::crc16::{crc16, crc16_to_le_bytes};
use crate::framing::encode_usb_frame;
use crate::types::{
    ActiveTransport, AuthChallenge, AuthResponse, DisplayState, Envelope, Hello, HelloAck,
    InputEvent, InputKind, MeasurementSource, Payload, PingPong, PowerTelemetry, SceneChunk,
    Telemetry, WidgetDelta, WidgetPatch, encode_envelope,
};
use crate::{MAX_WIRE_USB_FRAME, PROTOCOL_VERSION};

const GOLDEN_PSK: &[u8] = b"openplaten-golden-test-psk-01234";
const GOLDEN_DEVICE_ID: &str = "openplaten-lcd5-001";
const GOLDEN_HUB_ID: &str = "openplaten-hub-main";
const GOLDEN_BOOT_ID: u64 = 0x0102_0304;
const GOLDEN_SESSION_ID: u64 = 42;
const GOLDEN_CAPS: u32 = 0x0007;

/// Root JSON document stored in `protocol/vectors/golden.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenVectorSuite {
    pub schema_version: u32,
    pub protocol_version: u32,
    pub crc16_check_123456789_hex: String,
    pub auth_vector: AuthVector,
    pub transcript_auth_vector: TranscriptAuthVector,
    pub valid: Vec<ValidVector>,
    pub negative: Vec<NegativeVector>,
}

/// Deterministic legacy 1-RTT HMAC-SHA256 authentication interop test vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthVector {
    pub psk_ascii: String,
    pub domain_ascii: String,
    pub nonce_hex: String,
    pub peer_id_ascii: String,
    pub expected_mac_hex: String,
}

/// Deterministic 2-round mutual handshake transcript HMAC-SHA256 interop test vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptAuthVector {
    pub psk_ascii: String,
    pub hub_domain_ascii: String,
    pub device_domain_ascii: String,
    pub protocol_version: u32,
    pub device_id_ascii: String,
    pub hub_id_ascii: String,
    pub boot_id: u64,
    pub session_id: u64,
    pub device_caps: u32,
    pub negotiated_caps: u32,
    pub device_nonce_hex: String,
    pub hub_nonce_hex: String,
    pub expected_hub_mac_hex: String,
    pub expected_device_mac_hex: String,
}

/// Canonical valid protocol message vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidVector {
    pub name: String,
    pub description: String,
    pub msg_type: u32,
    pub seq: u64,
    pub ack: Option<u64>,
    pub cbor_hex: String,
    pub crc16_le_hex: String,
    pub usb_wire_hex: String,
}

/// Malformed or stream-resync negative test vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegativeVector {
    pub name: String,
    pub description: String,
    pub layer: String,
    pub expected_error: String,
    pub input_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_cbor_hex: Option<String>,
}

fn sample_telemetry_envelope() -> Envelope {
    Envelope::new(
        3,
        Some(2),
        Payload::Telemetry(Telemetry {
            power: PowerTelemetry {
                battery_present: Some(true),
                external_power: Some(true),
                charging: Some(false),
                usb_bus_active: true,
                voltage_mv: Some(4120),
                current_ma: Some(-380),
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
    )
}

fn sample_widget_patch_envelope() -> Envelope {
    let img_hash16: [u8; 16] = core::array::from_fn(|i| 0x10u8 + (i as u8));
    Envelope::new(
        4,
        Some(3),
        Payload::WidgetPatch(WidgetPatch {
            base_rev: 1,
            patch_seq: 10,
            deltas: vec![WidgetDelta {
                widget_id: "slider_vol".to_string(),
                label: Some("Master".to_string()),
                sublabel: Some("65%".to_string()),
                bg_rgb: Some(0x001E_1E2E),
                fg_rgb: Some(0x00CD_D6F4),
                value: Some(650),
                sparkline_push: None,
                img_hash16: Some(img_hash16),
                active: Some(true),
                visible: Some(true),
                enabled: Some(true),
            }],
            active_tab_id: None,
        }),
    )
}

fn sample_scene_chunk_260b_envelope() -> Envelope {
    // 260 strictly non-zero bytes (0x01..=0xFF, 0x01..=0x05) to exercise COBS 0xFF 254-byte block boundary.
    let data: Vec<u8> = (0..260).map(|i| ((i % 255) + 1) as u8).collect();
    Envelope::new(
        5,
        Some(4),
        Payload::SceneChunk(SceneChunk {
            rev: 2,
            offset: 0,
            data,
        }),
    )
}

fn golden_nonces() -> ([u8; 32], [u8; 32]) {
    let device_nonce: [u8; 32] = core::array::from_fn(|i| (i as u8) + 1);
    let hub_nonce: [u8; 32] = core::array::from_fn(|i| 0xA1u8.wrapping_add(i as u8));
    (device_nonce, hub_nonce)
}

fn golden_transcript_macs(device_nonce: &[u8; 32], hub_nonce: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let transcript = HandshakeTranscript {
        protocol_version: PROTOCOL_VERSION,
        device_id: GOLDEN_DEVICE_ID,
        hub_id: GOLDEN_HUB_ID,
        boot_id: GOLDEN_BOOT_ID,
        session_id: GOLDEN_SESSION_ID,
        device_caps: GOLDEN_CAPS,
        negotiated_caps: GOLDEN_CAPS,
        device_nonce,
        hub_nonce,
    };
    let hub_mac =
        compute_transcript_mac(GOLDEN_PSK, DOMAIN_HUB_TRANSCRIPT, &transcript).unwrap_or([0u8; 32]);
    let device_mac = compute_transcript_mac(GOLDEN_PSK, DOMAIN_DEVICE_TRANSCRIPT, &transcript)
        .unwrap_or([0u8; 32]);
    (hub_mac, device_mac)
}

fn sample_handshake_envelopes() -> Vec<(&'static str, &'static str, Envelope)> {
    let (device_nonce, hub_nonce) = golden_nonces();
    let (hub_transcript_mac, device_transcript_mac) =
        golden_transcript_macs(&device_nonce, &hub_nonce);
    let legacy_hub_mac = compute_auth_mac(
        GOLDEN_PSK,
        DOMAIN_HUB_AUTH,
        &device_nonce,
        GOLDEN_DEVICE_ID.as_bytes(),
    )
    .unwrap_or([0u8; 32]);

    vec![
        (
            "hello",
            "Device Hello handshake (1024x600 -5B) with 32-byte auth challenge nonce",
            Envelope::new(
                1,
                None,
                Payload::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    device_id: GOLDEN_DEVICE_ID.to_string(),
                    boot_id: GOLDEN_BOOT_ID,
                    fw_version: "0.1.0".to_string(),
                    capabilities: u64::from(GOLDEN_CAPS),
                    screen_w: 1024,
                    screen_h: 600,
                    scene_revision: 0,
                    scene_hash: None,
                    auth_nonce: Some(device_nonce),
                    auth_mac: None,
                }),
            ),
        ),
        (
            "auth_challenge",
            "Hub AuthChallenge with fresh 32-byte hub nonce and canonical transcript HMAC proof",
            Envelope::new(
                1,
                Some(1),
                Payload::AuthChallenge(AuthChallenge {
                    protocol_version: PROTOCOL_VERSION,
                    hub_id: GOLDEN_HUB_ID.to_string(),
                    session_id: GOLDEN_SESSION_ID,
                    negotiated_caps: u64::from(GOLDEN_CAPS),
                    hub_nonce,
                    hub_mac: hub_transcript_mac,
                }),
            ),
        ),
        (
            "auth_response",
            "Device AuthResponse proving possession of PSK over canonical handshake transcript",
            Envelope::new(
                2,
                Some(1),
                Payload::AuthResponse(AuthResponse {
                    session_id: GOLDEN_SESSION_ID,
                    device_mac: device_transcript_mac,
                }),
            ),
        ),
        (
            "hello_ack",
            "Authenticated Hub HelloAck with credits, UTC time, POSIX TZ, and Hub HMAC proof",
            Envelope::new(
                1,
                Some(1),
                Payload::HelloAck(HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    session_id: GOLDEN_SESSION_ID,
                    negotiated_caps: u64::from(GOLDEN_CAPS),
                    authenticated: true,
                    initial_control_credits: 16,
                    initial_bulk_credits: 4,
                    utc_epoch_secs: 1_766_569_671,
                    posix_tz: Some("CST6CDT,M3.2.0,M11.1.0".to_string()),
                    auth_mac: Some(legacy_hub_mac),
                    reject_reason: None,
                }),
            ),
        ),
    ]
}

/// Build the canonical golden envelopes along with their names and descriptions.
#[must_use]
pub fn canonical_envelopes() -> Vec<(&'static str, &'static str, Envelope)> {
    let mut out = vec![(
        "ping",
        "Control Ping frame (seq=1, ts_ms=123456)",
        Envelope::new(1, None, Payload::Ping(PingPong { ts_ms: 123_456 })),
    )];
    out.extend(sample_handshake_envelopes());
    out.extend([
        (
            "input_event",
            "Button press InputEvent (seq=2, ack=1, widget_id=btn_mute)",
            Envelope::new(
                2,
                Some(1),
                Payload::InputEvent(InputEvent {
                    event_id: 1,
                    scene_revision: 1,
                    widget_id: "btn_mute".to_string(),
                    kind: InputKind::Press,
                    value: None,
                }),
            ),
        ),
        (
            "telemetry",
            "Device Telemetry with nested PowerTelemetry, negative current/RSSI, and memory stats",
            sample_telemetry_envelope(),
        ),
        (
            "widget_patch",
            "WidgetPatch updating slider_vol with label, colors, value, and 16-byte image hash",
            sample_widget_patch_envelope(),
        ),
        (
            "scene_chunk_260b",
            "SceneChunk with 260 non-zero bytes exercising COBS 0xFF 254-byte block boundary",
            sample_scene_chunk_260b_envelope(),
        ),
    ]);
    out
}

fn build_negative_vectors(
    ping_cbor: &[u8],
    ping_wire: &[u8],
) -> Result<Vec<NegativeVector>, Box<dyn std::error::Error>> {
    // Negative 1: bad_crc (valid ping payload with corrupted CRC byte)
    let mut bad_crc_unencoded = ping_cbor.to_vec();
    let mut bad_crc_le = crc16_to_le_bytes(crc16(ping_cbor));
    bad_crc_le[1] ^= 0x01;
    bad_crc_unencoded.extend_from_slice(&bad_crc_le);
    let mut bad_crc_wire = cobs::encode(&bad_crc_unencoded)?;
    bad_crc_wire.push(0x00);

    // Negative 2: truncated_cobs (code byte 0x05 promises 4 data bytes, only 2 present before 0x00)
    let truncated_cobs_wire = [0x05u8, 0x11, 0x22, 0x00];

    // Negative 3: oversized (4120 non-zero bytes + trailing 0x00 = 4121 > MAX_WIRE_USB_FRAME)
    let mut oversized_wire = vec![0x01u8; MAX_WIRE_USB_FRAME];
    oversized_wire.push(0x00);

    // Negative 4: boot_garbage_then_ping
    let mut boot_then_ping = b"ESP-ROM:esp32s3-20210327\r\nboot:0x8\r\n\x00".to_vec();
    boot_then_ping.extend_from_slice(ping_wire);

    // Negative 5: duplicate_cbor_key ({0: 1, 0: 2, 2: 2, 3: {0: 123456}})
    let duplicate_cbor_key = [
        0xA4, 0x00, 0x01, 0x00, 0x02, 0x02, 0x02, 0x03, 0xA1, 0x00, 0x1A, 0x00, 0x01, 0xE2, 0x40,
    ];

    // Negative 6: nesting_too_deep (9 nested arrays exceeding MAX_NESTING_DEPTH = 8)
    let nesting_too_deep = [0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x80];

    // Negative 7: non_minimal_dup_key ({0: 1, 0(non-minimal 18 00): 2})
    let non_minimal_dup_key = [0xA2, 0x00, 0x01, 0x18, 0x00, 0x02];

    // Negative 8: indefinite_length_cbor (indefinite-length empty map BF FF)
    let indefinite_length_cbor = [0xBF, 0xFF];

    // Negative 9: trailing_cbor_bytes (empty map A0 followed by trailing byte 00)
    let trailing_cbor_bytes = [0xA0, 0x00];

    Ok(vec![
        NegativeVector {
            name: "bad_crc".to_string(),
            description: "Valid ping CBOR payload with flipped CRC-16 byte".to_string(),
            layer: "usb_frame".to_string(),
            expected_error: "crc_mismatch".to_string(),
            input_hex: hex::encode(&bad_crc_wire),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "truncated_cobs".to_string(),
            description: "COBS code byte 0x05 claims 4 data bytes but only 2 precede 0x00"
                .to_string(),
            layer: "usb_frame".to_string(),
            expected_error: "truncated_cobs".to_string(),
            input_hex: hex::encode(truncated_cobs_wire),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "oversized".to_string(),
            description: "4121-byte USB wire frame exceeding MAX_WIRE_USB_FRAME (4120)".to_string(),
            layer: "usb_frame".to_string(),
            expected_error: "frame_too_large".to_string(),
            input_hex: hex::encode(&oversized_wire),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "boot_garbage_then_ping".to_string(),
            description: "ESP32 ROM boot banner + 0x00 delimiter followed by valid ping USB frame"
                .to_string(),
            layer: "usb_stream".to_string(),
            expected_error: "resync_then_valid".to_string(),
            input_hex: hex::encode(&boot_then_ping),
            expected_cbor_hex: Some(hex::encode(ping_cbor)),
        },
        NegativeVector {
            name: "duplicate_cbor_key".to_string(),
            description: "Envelope CBOR map containing duplicate integer key 0".to_string(),
            layer: "cbor".to_string(),
            expected_error: "duplicate_map_key".to_string(),
            input_hex: hex::encode(duplicate_cbor_key),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "nesting_too_deep".to_string(),
            description: "9 nested CBOR arrays exceeding MAX_NESTING_DEPTH (8)".to_string(),
            layer: "cbor".to_string(),
            expected_error: "nesting_too_deep".to_string(),
            input_hex: hex::encode(nesting_too_deep),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "non_minimal_dup_key".to_string(),
            description: "CBOR map with duplicate key 0 encoded as 0x00 and non-minimal 0x18 0x00"
                .to_string(),
            layer: "cbor".to_string(),
            expected_error: "duplicate_map_key".to_string(),
            input_hex: hex::encode(non_minimal_dup_key),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "indefinite_length_cbor".to_string(),
            description: "Indefinite-length CBOR map (0xBF 0xFF) forbidden by canonical CBOR"
                .to_string(),
            layer: "cbor".to_string(),
            expected_error: "indefinite_length".to_string(),
            input_hex: hex::encode(indefinite_length_cbor),
            expected_cbor_hex: None,
        },
        NegativeVector {
            name: "trailing_cbor_bytes".to_string(),
            description: "Empty CBOR map (0xA0) followed by trailing byte (0x00)".to_string(),
            layer: "cbor".to_string(),
            expected_error: "trailing_bytes".to_string(),
            input_hex: hex::encode(trailing_cbor_bytes),
            expected_cbor_hex: None,
        },
    ])
}

/// Generate the complete deterministic [`GoldenVectorSuite`].
pub fn generate_golden_suite() -> Result<GoldenVectorSuite, Box<dyn std::error::Error>> {
    let (device_nonce, hub_nonce) = golden_nonces();
    let legacy_hub_mac = compute_auth_mac(
        GOLDEN_PSK,
        DOMAIN_HUB_AUTH,
        &device_nonce,
        GOLDEN_DEVICE_ID.as_bytes(),
    )?;
    let (hub_transcript_mac, device_transcript_mac) =
        golden_transcript_macs(&device_nonce, &hub_nonce);

    let auth_vector = AuthVector {
        psk_ascii: String::from_utf8(GOLDEN_PSK.to_vec())?,
        domain_ascii: String::from_utf8(DOMAIN_HUB_AUTH.to_vec())?,
        nonce_hex: hex::encode(device_nonce),
        peer_id_ascii: GOLDEN_DEVICE_ID.to_string(),
        expected_mac_hex: hex::encode(legacy_hub_mac),
    };

    let transcript_auth_vector = TranscriptAuthVector {
        psk_ascii: String::from_utf8(GOLDEN_PSK.to_vec())?,
        hub_domain_ascii: String::from_utf8(DOMAIN_HUB_TRANSCRIPT.to_vec())?,
        device_domain_ascii: String::from_utf8(DOMAIN_DEVICE_TRANSCRIPT.to_vec())?,
        protocol_version: PROTOCOL_VERSION,
        device_id_ascii: GOLDEN_DEVICE_ID.to_string(),
        hub_id_ascii: GOLDEN_HUB_ID.to_string(),
        boot_id: GOLDEN_BOOT_ID,
        session_id: GOLDEN_SESSION_ID,
        device_caps: GOLDEN_CAPS,
        negotiated_caps: GOLDEN_CAPS,
        device_nonce_hex: hex::encode(device_nonce),
        hub_nonce_hex: hex::encode(hub_nonce),
        expected_hub_mac_hex: hex::encode(hub_transcript_mac),
        expected_device_mac_hex: hex::encode(device_transcript_mac),
    };

    let mut valid = Vec::new();
    let mut ping_cbor = Vec::new();
    let mut ping_wire = Vec::new();

    for (name, description, env) in canonical_envelopes() {
        let cbor = encode_envelope(&env)?;
        let crc_le = crc16_to_le_bytes(crc16(&cbor));
        let wire = encode_usb_frame(&cbor)?;

        if name == "ping" {
            ping_cbor.clone_from(&cbor);
            ping_wire.clone_from(&wire);
        }

        valid.push(ValidVector {
            name: name.to_string(),
            description: description.to_string(),
            msg_type: env.msg_type().as_u32(),
            seq: env.seq,
            ack: env.ack,
            cbor_hex: hex::encode(&cbor),
            crc16_le_hex: hex::encode(crc_le),
            usb_wire_hex: hex::encode(&wire),
        });
    }

    let negative = build_negative_vectors(&ping_cbor, &ping_wire)?;

    Ok(GoldenVectorSuite {
        schema_version: 1,
        protocol_version: PROTOCOL_VERSION,
        crc16_check_123456789_hex: format!("{:04x}", crc16(b"123456789")),
        auth_vector,
        transcript_auth_vector,
        valid,
        negative,
    })
}

/// Serialize a [`GoldenVectorSuite`] to pretty-printed JSON.
pub fn to_golden_suite_json(suite: &GoldenVectorSuite) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(suite)
}

/// Parse a [`GoldenVectorSuite`] from JSON.
pub fn parse_golden_suite_json(json: &str) -> Result<GoldenVectorSuite, serde_json::Error> {
    serde_json::from_str(json)
}
