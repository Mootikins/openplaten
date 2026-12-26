//! End-to-end integration tests for live runtime device pairing (`POST /api/v1/devices/pair`)
//! and raw serial port release/reclaim (`POST /api/v1/devices/COM10/release-serial` / `reclaim-serial`).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use openplaten_agent::{AgentExecutor, Capability, CapabilityPolicy, MockOsBackend, TargetOs};
use openplaten_hub::api::{
    DevicesResponse, PairDeviceResponse, ReclaimSerialResponse, ReleaseSerialResponse,
};
use openplaten_hub::{
    ApiToken, HubConfig, HubState, HubStore, LocalAgentTarget, PairedDevice, SessionOutcome,
    TargetAgent, TargetRegistry, build_router_with_port, default_phase1b_scene,
    run_deck_session_with_port,
};
use openplaten_protocol::{
    ActiveTransport, AuthResponse, DOMAIN_DEVICE_TRANSCRIPT, DOMAIN_HUB_TRANSCRIPT, Envelope,
    HandshakeTranscript, Hello, HelloAck, PROTOCOL_VERSION, Payload, Psk, UsbCobsCodec,
    compute_transcript_mac, decode_envelope, encode_envelope, verify_transcript_mac,
};
use tokio::io::DuplexStream;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const TEST_HUB_ID: &str = "openplaten-hub-live-pair-test";
const TEST_API_TOKEN: &str = "test-live-pair-bearer-token-0123456789";
const TEST_STATIC_DEVICE_ID: &str = "static-deck-01";
const TEST_STATIC_PSK_BYTES: &[u8] = b"static-deck-preconfigured-psk-01";
const TEST_FLASHER_ORIGIN: &str = "https://flash.openplaten.example";

fn make_targets() -> Arc<TargetRegistry> {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    let backend = MockOsBackend::new(TargetOs::Windows);
    let executor = AgentExecutor::new(backend, policy);
    let target = Arc::new(LocalAgentTarget::new("local", executor));
    let registry = Arc::new(TargetRegistry::new());
    registry.register(target as Arc<dyn TargetAgent>);
    registry
}

fn make_hub_config() -> HubConfig {
    let token = ApiToken::new(TEST_API_TOKEN).expect("valid token");
    let mut config = HubConfig::new(token);
    TEST_HUB_ID.clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config
        .allowed_flasher_origins
        .push(TEST_FLASHER_ORIGIN.to_owned());
    let static_psk = Psk::new(TEST_STATIC_PSK_BYTES.to_vec()).expect("valid static psk");
    config.paired_devices.push(
        PairedDevice::new(TEST_STATIC_DEVICE_ID, static_psk, "Static Deck")
            .expect("valid static device"),
    );
    config
}

async fn send_json_request(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<String>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:4170")
        .header(header::AUTHORIZATION, format!("Bearer {TEST_API_TOKEN}"));
    if matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let req = builder
        .body(match body {
            Some(s) => Body::from(s),
            None => Body::empty(),
        })
        .expect("build request");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("read body")
        .to_vec();
    (status, bytes)
}

async fn complete_usb_handshake(
    stream: DuplexStream,
    device_id: &str,
    psk: &[u8],
    device_nonce: [u8; 32],
) -> (Framed<DuplexStream, UsbCobsCodec>, HelloAck) {
    let mut framed = Framed::new(stream, UsbCobsCodec::new());
    let boot_id = 777u64;
    let device_caps = 0x0007u64;

    let hello_cbor = encode_envelope(&Envelope::new(
        1,
        None,
        Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.to_owned(),
            boot_id,
            fw_version: "0.2.0-test".to_owned(),
            capabilities: device_caps,
            screen_w: 1024,
            screen_h: 600,
            scene_revision: 0,
            scene_hash: None,
            auth_nonce: Some(device_nonce),
            auth_mac: None,
        }),
    ))
    .expect("encode hello");
    framed
        .send(Bytes::from(hello_cbor))
        .await
        .expect("send hello");

    let challenge_raw = tokio::time::timeout(Duration::from_secs(3), framed.next())
        .await
        .expect("timeout waiting for AuthChallenge")
        .expect("stream closed waiting for AuthChallenge")
        .expect("valid COBS frame");
    let challenge_env = decode_envelope(&challenge_raw).expect("decode AuthChallenge");
    let challenge = match challenge_env.payload {
        Payload::AuthChallenge(c) => c,
        other => panic!("expected AuthChallenge, got {other:?}"),
    };

    let transcript = HandshakeTranscript {
        protocol_version: challenge.protocol_version,
        device_id,
        hub_id: &challenge.hub_id,
        boot_id,
        session_id: challenge.session_id,
        device_caps: device_caps as u32,
        negotiated_caps: challenge.negotiated_caps as u32,
        device_nonce: &device_nonce,
        hub_nonce: &challenge.hub_nonce,
    };
    verify_transcript_mac(psk, DOMAIN_HUB_TRANSCRIPT, &transcript, &challenge.hub_mac)
        .expect("hub transcript MAC must verify with dynamically paired PSK");

    let device_mac = compute_transcript_mac(psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript)
        .expect("compute device transcript MAC");
    let resp_cbor = encode_envelope(&Envelope::new(
        2,
        None,
        Payload::AuthResponse(AuthResponse {
            session_id: challenge.session_id,
            device_mac,
        }),
    ))
    .expect("encode AuthResponse");
    framed
        .send(Bytes::from(resp_cbor))
        .await
        .expect("send AuthResponse");

    let ack_raw = tokio::time::timeout(Duration::from_secs(3), framed.next())
        .await
        .expect("timeout waiting for HelloAck")
        .expect("stream closed waiting for HelloAck")
        .expect("valid COBS frame");
    let ack_env = decode_envelope(&ack_raw).expect("decode HelloAck");
    let ack = match ack_env.payload {
        Payload::HelloAck(a) => a,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    (framed, ack)
}

async fn assert_live_usb_handshake_and_disconnect(
    state: Arc<HubState>,
    app: Option<&axum::Router>,
    device_id: &str,
    psk: &[u8],
    nonce: [u8; 32],
    port_name: &str,
) {
    let (hub_stream, deck_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_cancel = cancel.clone();
    let owned_port = port_name.to_owned();
    let session_task = tokio::spawn(async move {
        run_deck_session_with_port(
            hub_stream,
            ActiveTransport::Usb,
            Some(owned_port),
            state,
            session_cancel,
        )
        .await
    });

    let (_deck_framed, ack) = complete_usb_handshake(deck_stream, device_id, psk, nonce).await;
    assert!(
        ack.authenticated,
        "dynamically paired device `{device_id}` must complete 2-round HMAC handshake"
    );
    assert!(ack.session_id > 0);

    if let Some(router) = app {
        let (status, body) = send_json_request(router, Method::GET, "/api/v1/devices", None).await;
        assert_eq!(status, StatusCode::OK);
        let list: DevicesResponse = serde_json::from_slice(&body).expect("parse devices");
        let live = list
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .expect("device present");
        assert!(live.connected);
        assert_eq!(live.port_name.as_deref(), Some(port_name));
    }

    cancel.cancel();
    let outcome = session_task
        .await
        .expect("join session")
        .expect("clean cancel");
    assert!(matches!(outcome, SessionOutcome::Cancelled { .. }));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn live_device_pairing_authenticates_immediately_and_survives_store_reload() {
    let data_dir =
        std::env::temp_dir().join(format!("openplaten-hub-live-pair-{}", Uuid::new_v4()));
    let store = Arc::new(HubStore::new(data_dir.clone()).expect("init store"));
    let state = Arc::new(
        HubState::with_store(
            make_hub_config(),
            make_targets(),
            default_phase1b_scene(),
            Some(Arc::clone(&store)),
        )
        .expect("init hub state"),
    );
    let app = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Pair a brand-new ESP32-S3 deck on the fly with auto-generated 32-byte PSK.
    let (status, body) = send_json_request(
        &app,
        Method::POST,
        "/api/v1/devices/pair",
        Some(r#"{"device_id":"openplaten-s3-fresh-01","name":"Fresh Bench Deck"}"#.to_owned()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let paired: PairDeviceResponse = serde_json::from_slice(&body).expect("parse pair response");
    assert_eq!(paired.device_id, "openplaten-s3-fresh-01");
    assert_eq!(paired.name, "Fresh Bench Deck");
    assert!(!paired.already_paired);
    let generated_psk_bytes = hex::decode(&paired.psk_hex).expect("valid hex psk");
    assert_eq!(
        generated_psk_bytes.len(),
        32,
        "generated PSK must be 32 bytes (64 hex chars)"
    );

    // 2. Immediately visible in GET /api/v1/devices without restarting Hub.
    let (status, body) = send_json_request(&app, Method::GET, "/api/v1/devices", None).await;
    assert_eq!(status, StatusCode::OK);
    let list: DevicesResponse = serde_json::from_slice(&body).expect("parse devices");
    let found = list
        .devices
        .iter()
        .find(|d| d.device_id == "openplaten-s3-fresh-01")
        .expect("newly paired device must immediately appear in GET /api/v1/devices");
    assert_eq!(found.name, "Fresh Bench Deck");
    assert!(!found.connected);

    // 3. Simulated USB deck authenticates immediately via 2-round mutual HMAC-SHA256 handshake.
    assert_live_usb_handshake_and_disconnect(
        Arc::clone(&state),
        Some(&app),
        "openplaten-s3-fresh-01",
        &generated_psk_bytes,
        [0x42u8; 32],
        "COM12",
    )
    .await;

    // 4. Re-pairing an existing static config device overrides its PSK and sets already_paired=true.
    let custom_psk_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let (status, body) = send_json_request(
        &app,
        Method::POST,
        "/api/v1/devices/pair",
        Some(format!(
            r#"{{"device_id":"{TEST_STATIC_DEVICE_ID}","name":"Updated Static Deck","psk_hex":"{custom_psk_hex}"}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let repaired: PairDeviceResponse = serde_json::from_slice(&body).expect("parse repair");
    assert!(repaired.already_paired);
    assert_eq!(repaired.name, "Updated Static Deck");
    assert_eq!(repaired.psk_hex, custom_psk_hex);

    // 5. Simulate Hub restart: reload HubStore into a brand-new HubState and verify persistence!
    let reloaded_store = Arc::new(HubStore::new(data_dir.clone()).expect("reopen store"));
    let reloaded_state = Arc::new(
        HubState::with_store(
            make_hub_config(),
            make_targets(),
            default_phase1b_scene(),
            Some(reloaded_store),
        )
        .expect("reload hub state"),
    );

    let reloaded_fresh = reloaded_state
        .find_paired_device("openplaten-s3-fresh-01")
        .expect("dynamically paired device must survive HubStore reload");
    assert_eq!(reloaded_fresh.name, "Fresh Bench Deck");
    assert_eq!(
        reloaded_fresh.psk.as_bytes(),
        generated_psk_bytes.as_slice()
    );

    let reloaded_static = reloaded_state
        .find_paired_device(TEST_STATIC_DEVICE_ID)
        .expect("updated static device present");
    assert_eq!(reloaded_static.name, "Updated Static Deck");
    assert_eq!(
        reloaded_static.psk.as_bytes(),
        hex::decode(custom_psk_hex).expect("hex").as_slice()
    );

    // Verify handshake works after simulated restart with the persisted PSK too!
    assert_live_usb_handshake_and_disconnect(
        reloaded_state,
        None,
        "openplaten-s3-fresh-01",
        &generated_psk_bytes,
        [0x77u8; 32],
        "COM12",
    )
    .await;

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn pair_endpoint_validates_inputs_and_enforces_security_middleware() {
    let state = Arc::new(
        HubState::new(make_hub_config(), make_targets(), default_phase1b_scene())
            .expect("init hub state"),
    );
    let app = build_router_with_port(state, Some(4170));

    // Invalid device_id (empty, spaces, slash, >64 chars) -> 400 Bad Request
    for bad_id in ["", "deck with space", "../escape", &"a".repeat(65)] {
        let (status, _) = send_json_request(
            &app,
            Method::POST,
            "/api/v1/devices/pair",
            Some(format!(r#"{{"device_id":"{bad_id}"}}"#)),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid device_id `{bad_id}`"
        );
    }

    // Invalid psk_hex (non-hex, <16 bytes, >64 bytes) -> 400 Bad Request
    let too_short = "aa".repeat(15);
    let too_long = "bb".repeat(65);
    for bad_psk in ["not-valid-hex!", "abc", &too_short, &too_long] {
        let (status, _) = send_json_request(
            &app,
            Method::POST,
            "/api/v1/devices/pair",
            Some(format!(
                r#"{{"device_id":"valid-deck-01","psk_hex":"{bad_psk}"}}"#
            )),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid psk_hex"
        );
    }

    // Missing Bearer token -> 401 Unauthorized
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/devices/pair")
        .header(header::HOST, "127.0.0.1:4170")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"device_id":"unauth-deck"}"#))
        .expect("build req");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Flasher HTTPS origin must NOT be allowed on /api/v1/devices/pair -> 403 Forbidden
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/devices/pair")
        .header(header::HOST, "127.0.0.1:4170")
        .header(header::ORIGIN, TEST_FLASHER_ORIGIN)
        .header(header::AUTHORIZATION, format!("Bearer {TEST_API_TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"device_id":"cors-deck"}"#))
        .expect("build req");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn release_and_reclaim_serial_succeed_for_unpaired_raw_com_port() {
    let state = Arc::new(
        HubState::new(make_hub_config(), make_targets(), default_phase1b_scene())
            .expect("init hub state"),
    );
    let app = build_router_with_port(Arc::clone(&state), Some(4170));

    assert!(state.find_paired_device("COM10").is_none());
    assert!(!state.serial_leases().is_released(None, Some("COM10")));

    // Release raw unpaired port name COM10
    let (status, body) = send_json_request(
        &app,
        Method::POST,
        "/api/v1/devices/COM10/release-serial",
        Some(r#"{"ttl_secs":120}"#.to_owned()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rel: ReleaseSerialResponse = serde_json::from_slice(&body).expect("parse release resp");
    assert_eq!(rel.device_id, "COM10");
    assert!(rel.released);
    assert_eq!(rel.ttl_secs, 120);
    assert_eq!(rel.closed_sessions, 0);
    assert!(rel.all_handles_closed);
    assert!(state.serial_leases().is_released(None, Some("COM10")));

    // Reclaim raw unpaired port name COM10
    let (status, body) = send_json_request(
        &app,
        Method::POST,
        "/api/v1/devices/COM10/reclaim-serial",
        Some("{}".to_owned()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rec: ReclaimSerialResponse = serde_json::from_slice(&body).expect("parse reclaim resp");
    assert_eq!(rec.device_id, "COM10");
    assert!(rec.reclaimed);
    assert!(rec.had_lease);
    assert!(!state.serial_leases().is_released(None, Some("COM10")));
}
