//! End-to-end integration tests for hardened Phase 1B `openplaten-hub`:
//! - 2-round mutual HMAC-SHA256 transcript handshake (`Hello -> AuthChallenge -> AuthResponse -> HelloAck`)
//! - Uniform `"authentication failed"` rejection on tampered/replayed `AuthResponse` or unknown device
//! - Button press execution, `(session_id, event_id)` deduplication, slider volume, monotonic `seq`, latency
//! - Cable yank during held key (zero stuck keys)
//! - Single-owner session takeover (`Superseded`)
//! - Target switch mid-hold (immutable `ActionContext`, zero stuck keys on A, zero spurious release on B)
//! - Control API hardening (duplicate headers, port 0, exact port, HTTPS flasher CORS scoping)
//!   + `release-serial` port mapping (`device_id` -> `COM5`) awaiting handle close before `200 OK`
//! - Stale `scene_revision` rejection (`StaleRev`) on `Press` with `Release` exempt
//! - Re-pressing a held widget cleanly releasing the previous lease
//! - Long slider drag refreshing per-command deadline cleanly

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use openplaten_agent::{
    AgentExecutor, Capability, CapabilityPolicy, KeyCode, MediaCmd, MockEvent, MockOsBackend,
    PhysicalKey, TargetOs, VolumeTarget,
};
use openplaten_hub::{
    ApiToken, HubConfig, HubState, LocalAgentTarget, PairedDevice, SessionError, SessionOutcome,
    TargetAgent, TargetRegistry, UNIFORM_AUTH_REJECT_REASON, build_router_with_port,
    decode_wire_scene_cbor, default_phase1b_scene, run_deck_session, run_deck_session_with_port,
};
use openplaten_protocol::{
    ActiveTransport, AssetAck, AuthChallenge, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, DisplayState, Envelope, HandshakeTranscript, Hello, HelloAck,
    InputEvent, InputKind, Lane, MAX_SCENE_CHUNK, MeasurementSource, PROTOCOL_VERSION, Payload,
    PowerTelemetry, ProtoErrorCode, Psk, SceneApplied, Telemetry, UsbCobsCodec,
    compute_transcript_mac, decode_envelope, encode_envelope, verify_transcript_mac,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TEST_DEVICE_ID: &str = "openplaten-lcd5-test-01";
const TEST_HUB_ID: &str = "openplaten-hub-test";
const TEST_PSK_BYTES: &[u8] = b"openplaten-phase1b-test-psk-0123";
const TEST_API_TOKEN: &str = "test-hub-bearer-token-0123456789abcdef";
const TEST_FLASHER_ORIGIN: &str = "https://flash.openplaten.example";

fn permissive_policy() -> CapabilityPolicy {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    policy.grant(Capability::ArbitraryKeyboard);
    policy.grant(Capability::NamedHotkeys);
    policy
}

fn make_mock_target(id: &str) -> Arc<LocalAgentTarget<MockOsBackend>> {
    let backend = MockOsBackend::new(TargetOs::Windows);
    let executor = AgentExecutor::new(backend, permissive_policy());
    Arc::new(LocalAgentTarget::new(id, executor))
}

fn make_hub_state(targets: Arc<TargetRegistry>) -> Arc<HubState> {
    let psk = Psk::new(TEST_PSK_BYTES.to_vec()).expect("valid test psk");
    let token = ApiToken::new(TEST_API_TOKEN).expect("valid test token");
    let mut config = HubConfig::new(token);
    TEST_HUB_ID.clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config
        .allowed_flasher_origins
        .push(TEST_FLASHER_ORIGIN.to_owned());
    config.paired_devices.push(
        PairedDevice::new(TEST_DEVICE_ID, psk, "Test Desk Deck").expect("valid paired device"),
    );
    Arc::new(HubState::new(config, targets, default_phase1b_scene()).expect("valid hub state"))
}

struct MockDeckPeer {
    framed: Framed<DuplexStream, UsbCobsCodec>,
    next_seq: u64,
    last_hub_seq: u64,
}

impl MockDeckPeer {
    fn new(stream: DuplexStream) -> Self {
        Self {
            framed: Framed::new(stream, UsbCobsCodec::new()),
            next_seq: 1,
            last_hub_seq: 0,
        }
    }

    async fn send_payload(&mut self, payload: Payload) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let env = Envelope::new(seq, None, payload);
        let cbor = encode_envelope(&env).expect("encode envelope");
        self.framed
            .send(Bytes::from(cbor))
            .await
            .expect("send usb frame");
    }

    async fn recv_envelope(&mut self) -> Envelope {
        let raw = tokio::time::timeout(Duration::from_secs(3), self.framed.next())
            .await
            .expect("timed out waiting for frame from hub")
            .expect("stream ended unexpectedly")
            .expect("valid COBS frame");
        let env = decode_envelope(&raw).expect("valid CBOR envelope");
        assert!(
            env.seq > self.last_hub_seq,
            "hub wire seq must be strictly monotonic (prev={}, got={})",
            self.last_hub_seq,
            env.seq
        );
        self.last_hub_seq = env.seq;
        env
    }

    /// Perform the full 2-round mutual transcript handshake:
    /// `Hello -> AuthChallenge (verify hub_mac) -> AuthResponse -> HelloAck`.
    async fn authenticate(&mut self, device_id: &str, psk: &[u8], nonce: [u8; 32]) -> HelloAck {
        let boot_id = 1001u64;
        let device_caps = 0x0007u64;
        self.send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.to_owned(),
            boot_id,
            fw_version: "0.1.0-test".to_owned(),
            capabilities: device_caps,
            screen_w: 1024,
            screen_h: 600,
            scene_revision: 0,
            scene_hash: None,
            auth_nonce: Some(nonce),
            auth_mac: None,
        }))
        .await;

        let challenge = match self.recv_envelope().await.payload {
            Payload::AuthChallenge(c) => c,
            Payload::HelloAck(ack) => return ack,
            other => panic!("expected AuthChallenge or rejected HelloAck, got {other:?}"),
        };

        self.respond_to_challenge(
            &challenge,
            device_id,
            boot_id,
            device_caps,
            psk,
            &nonce,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond_to_challenge(
        &mut self,
        challenge: &AuthChallenge,
        device_id: &str,
        boot_id: u64,
        device_caps: u64,
        psk: &[u8],
        device_nonce: &[u8; 32],
        corrupt_mac: bool,
    ) -> HelloAck {
        let transcript = HandshakeTranscript {
            protocol_version: challenge.protocol_version,
            device_id,
            hub_id: &challenge.hub_id,
            boot_id,
            session_id: challenge.session_id,
            device_caps: device_caps as u32,
            negotiated_caps: challenge.negotiated_caps as u32,
            device_nonce,
            hub_nonce: &challenge.hub_nonce,
        };

        if !corrupt_mac {
            verify_transcript_mac(psk, DOMAIN_HUB_TRANSCRIPT, &transcript, &challenge.hub_mac)
                .expect("hub AuthChallenge transcript MAC must verify");
        }

        let mut device_mac = compute_transcript_mac(psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript)
            .expect("compute device transcript mac");
        if corrupt_mac {
            device_mac[0] ^= 0xFF;
        }

        self.send_payload(Payload::AuthResponse(AuthResponse {
            session_id: challenge.session_id,
            device_mac,
        }))
        .await;

        match self.recv_envelope().await.payload {
            Payload::HelloAck(ack) => ack,
            other => panic!("expected HelloAck after AuthResponse, got {other:?}"),
        }
    }

    /// Receive the complete `SceneBegin -> SceneChunk* -> SceneCommit` transfer
    /// (fast-path acknowledging any preceding icon `AssetPutStart`/`AssetPutCommit` probes),
    /// validate its SHA-256 digest, replenish Bulk credits, and return `(rev, raw_cbor)`.
    async fn recv_full_scene(&mut self) -> (u64, Vec<u8>) {
        let begin = loop {
            let env = self.recv_envelope().await;
            let seq = env.seq;
            match env.payload {
                Payload::AssetPutStart(start) => {
                    let ack_seq = self.next_seq;
                    self.next_seq += 1;
                    let cbor = encode_envelope(&Envelope::new(
                        ack_seq,
                        Some(seq),
                        Payload::AssetAck(AssetAck {
                            hash16: start.hash16,
                            next_offset: start.total_len,
                            ok: true,
                            err: None,
                        }),
                    ))
                    .expect("encode");
                    self.framed.send(Bytes::from(cbor)).await.expect("send");
                    self.send_payload(Payload::CreditGrant(CreditGrant {
                        lane: Lane::Bulk,
                        credits: 2,
                    }))
                    .await;
                }
                Payload::AssetPutCommit(commit) => {
                    let ack_seq = self.next_seq;
                    self.next_seq += 1;
                    let cbor = encode_envelope(&Envelope::new(
                        ack_seq,
                        Some(seq),
                        Payload::AssetAck(AssetAck {
                            hash16: commit.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    ))
                    .expect("encode");
                    self.framed.send(Bytes::from(cbor)).await.expect("send");
                }
                Payload::CreditGrant(_) => {}
                Payload::SceneBegin(b) => break b,
                other => panic!("expected SceneBegin, got {other:?}"),
            }
        };

        let mut bulk_frames_received: u32 = 1;
        let mut buf = Vec::with_capacity(begin.total_len as usize);
        loop {
            match self.recv_envelope().await.payload {
                Payload::SceneChunk(chunk) => {
                    bulk_frames_received += 1;
                    assert_eq!(chunk.rev, begin.rev);
                    assert_eq!(chunk.offset as usize, buf.len());
                    assert!(chunk.data.len() <= MAX_SCENE_CHUNK);
                    buf.extend_from_slice(&chunk.data);
                }
                Payload::SceneCommit(commit) => {
                    bulk_frames_received += 1;
                    assert_eq!(commit.rev, begin.rev);
                    break;
                }
                other => panic!("unexpected frame during scene transfer: {other:?}"),
            }
        }

        self.send_payload(Payload::CreditGrant(CreditGrant {
            lane: Lane::Bulk,
            credits: bulk_frames_received,
        }))
        .await;

        assert_eq!(buf.len(), begin.total_len as usize);
        let actual_hash: [u8; 32] = Sha256::digest(&buf).into();
        assert_eq!(actual_hash, begin.sha256, "scene SHA-256 must match");
        (begin.rev, buf)
    }
}

async fn wait_until<F>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not satisfied within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_rejected_auth_cases(state: &Arc<HubState>) {
    // Case A: Unknown device rejected immediately with uniform reason.
    let (h1, d1) = tokio::io::duplex(4096);
    let t1 = tokio::spawn(run_deck_session(
        h1,
        ActiveTransport::Usb,
        Arc::clone(state),
        CancellationToken::new(),
    ));
    let mut peer1 = MockDeckPeer::new(d1);
    let ack1 = peer1
        .authenticate("unpaired-device", TEST_PSK_BYTES, [0x21u8; 32])
        .await;
    assert!(!ack1.authenticated);
    assert_eq!(
        ack1.reject_reason.as_deref(),
        Some(UNIFORM_AUTH_REJECT_REASON)
    );
    assert!(matches!(
        t1.await.expect("join"),
        Err(SessionError::AuthRejected(_))
    ));

    // Case B: Known device sends corrupted AuthResponse MAC -> uniform rejection.
    let (h2, d2) = tokio::io::duplex(4096);
    let t2 = tokio::spawn(run_deck_session(
        h2,
        ActiveTransport::Usb,
        Arc::clone(state),
        CancellationToken::new(),
    ));
    let mut peer2 = MockDeckPeer::new(d2);
    let nonce = [0x22u8; 32];
    peer2
        .send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: TEST_DEVICE_ID.to_owned(),
            boot_id: 2002,
            fw_version: "0.1.0-test".to_owned(),
            capabilities: 0x0007,
            screen_w: 1024,
            screen_h: 600,
            scene_revision: 0,
            scene_hash: None,
            auth_nonce: Some(nonce),
            auth_mac: None,
        }))
        .await;
    let challenge = match peer2.recv_envelope().await.payload {
        Payload::AuthChallenge(c) => c,
        other => panic!("expected AuthChallenge, got {other:?}"),
    };
    let ack2 = peer2
        .respond_to_challenge(
            &challenge,
            TEST_DEVICE_ID,
            2002,
            0x0007,
            TEST_PSK_BYTES,
            &nonce,
            true,
        )
        .await;
    assert!(!ack2.authenticated);
    assert_eq!(
        ack2.reject_reason.as_deref(),
        Some(UNIFORM_AUTH_REJECT_REASON)
    );
    assert!(matches!(
        t2.await.expect("join"),
        Err(SessionError::AuthRejected(_))
    ));
}

#[tokio::test]
async fn test_1_two_round_mutual_handshake_and_transactional_scene_transfer() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub_stream, mut raw_device_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    // Inject ESP32 ROM boot banner noise before valid COBS framing to verify resync.
    raw_device_stream
        .write_all(b"ESP-ROM:esp32s3-20210327\r\nBuild:Mar 27 2021\r\n\x00")
        .await
        .expect("write boot banner");
    raw_device_stream.flush().await.expect("flush");

    let mut deck = MockDeckPeer::new(raw_device_stream);
    let ack = deck
        .authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x11u8; 32])
        .await;
    assert!(ack.authenticated);
    assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
    assert!(ack.session_id >= 1);
    assert!(ack.initial_control_credits > 0);
    assert!(ack.initial_bulk_credits > 0);
    assert!(ack.utc_epoch_secs > 1_700_000_000);

    let (rev, scene_cbor) = deck.recv_full_scene().await;
    assert_eq!(rev, 1);
    let wire_scene = decode_wire_scene_cbor(&scene_cbor).expect("valid wire scene CBOR");
    assert_eq!(wire_scene.schema_version, 1);
    assert_eq!(wire_scene.revision, 1);
    assert_eq!(wire_scene.active_tab_index, Some(0));
    assert_eq!(wire_scene.tabs.len(), 2);
    assert_eq!(wire_scene.tabs[0].widgets.len(), 9);
    assert_eq!(
        wire_scene.tabs[0].widgets[0].kind,
        openplaten_hub::WidgetKind::Composite
    );
    assert!(
        wire_scene.tabs[0].widgets[0]
            .nodes
            .as_ref()
            .is_some_and(|n| n.len() == 13)
    );

    deck.send_payload(Payload::SceneApplied(SceneApplied {
        rev,
        ok: true,
        err: None,
    }))
    .await;
    deck.send_payload(Payload::Telemetry(Telemetry {
        power: PowerTelemetry {
            battery_present: Some(true),
            external_power: Some(true),
            charging: Some(false),
            usb_bus_active: true,
            voltage_mv: Some(4120),
            current_ma: Some(-350),
            state_of_charge: Some(88),
            measurement_source: MeasurementSource::FuelGaugeI2c,
            sample_age_ms: 100,
        },
        wifi_rssi_dbm: None,
        free_internal_sram_bytes: 200_000,
        largest_dma_block_bytes: 65_536,
        free_psram_bytes: 4_000_000,
        active_transport: ActiveTransport::Usb,
        display_state: DisplayState::On,
        rgb_underrun_count: 0,
        uptime_ms: 5_000,
    }))
    .await;

    wait_until(Duration::from_secs(2), || {
        state
            .device_snapshots()
            .into_iter()
            .any(|d| d.applied_scene_rev == Some(1) && d.latest_telemetry.is_some())
    })
    .await;

    assert_rejected_auth_cases(&state).await;

    cancel.cancel();
    let outcome = session_task
        .await
        .expect("join session")
        .expect("clean exit");
    assert!(matches!(outcome, SessionOutcome::Cancelled { .. }));
}

#[tokio::test]
async fn test_2_button_press_deduplication_slider_and_latency_telemetry() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x33u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    let press_event = InputEvent {
        event_id: 42,
        scene_revision: 1,
        widget_id: "btn_play_pause".to_owned(),
        kind: InputKind::Press,
        value: None,
    };
    deck.send_payload(Payload::InputEvent(press_event.clone()))
        .await;
    deck.send_payload(Payload::InputEvent(press_event)).await;

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 43,
        scene_revision: 1,
        widget_id: "slider_master".to_owned(),
        kind: InputKind::SliderMove,
        value: Some(620),
    }))
    .await;
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 44,
        scene_revision: 1,
        widget_id: "slider_master".to_owned(),
        kind: InputKind::SliderEnd,
        value: Some(750),
    }))
    .await;

    wait_until(Duration::from_secs(2), || {
        local.executor().backend().events().len() == 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert_eq!(
        local.executor().backend().events(),
        vec![
            MockEvent::Media(MediaCmd::PlayPause),
            MockEvent::VolumeSet {
                target: VolumeTarget::Master,
                level_0_to_1000: 620,
            },
            MockEvent::VolumeSet {
                target: VolumeTarget::Master,
                level_0_to_1000: 750,
            },
        ]
    );

    let snap = state
        .device_snapshots()
        .into_iter()
        .find(|d| d.device_id == TEST_DEVICE_ID)
        .expect("device snapshot");
    assert_eq!(snap.events_processed, 3);
    assert_eq!(snap.events_deduplicated, 1);
    assert_eq!(snap.latency.sample_count, 3);

    cancel.cancel();
    let _ = session_task.await.expect("join").expect("ok");
}

#[tokio::test]
async fn test_3_cable_yank_during_held_key_leaves_zero_stuck_keys() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        CancellationToken::new(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x44u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 100,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;

    wait_until(Duration::from_secs(2), || {
        let held = local.executor().backend().currently_pressed_keys();
        held.contains(&KeyCode::Physical(PhysicalKey::LeftShift))
            && held.contains(&KeyCode::Physical(PhysicalKey::F13))
    })
    .await;

    drop(deck);

    let outcome = tokio::time::timeout(Duration::from_secs(3), session_task)
        .await
        .expect("session must terminate promptly on cable yank")
        .expect("join")
        .expect("clean outcome");

    match outcome {
        SessionOutcome::TransportClosed { released_keys, .. } => {
            assert_eq!(released_keys, 2, "must release Shift + F13 on cable yank");
        }
        other => panic!("expected TransportClosed, got {other:?}"),
    }

    assert!(
        local
            .executor()
            .backend()
            .currently_pressed_keys()
            .is_empty()
    );
    assert_eq!(local.executor().held_key_count(), 0);
}

#[tokio::test]
async fn test_4_session_takeover_supersedes_first_session() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub1, dev1) = tokio::io::duplex(16 * 1024);
    let task1 = tokio::spawn(run_deck_session(
        hub1,
        ActiveTransport::Wifi,
        Arc::clone(&state),
        CancellationToken::new(),
    ));
    let mut deck1 = MockDeckPeer::new(dev1);
    let ack1 = deck1
        .authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x51u8; 32])
        .await;
    assert!(ack1.authenticated);
    let (_rev, _cbor) = deck1.recv_full_scene().await;

    let (hub2, dev2) = tokio::io::duplex(16 * 1024);
    let cancel2 = CancellationToken::new();
    let task2 = tokio::spawn(run_deck_session(
        hub2,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel2.clone(),
    ));
    let mut deck2 = MockDeckPeer::new(dev2);
    let ack2 = deck2
        .authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x52u8; 32])
        .await;
    assert!(ack2.authenticated);
    assert!(ack2.session_id > ack1.session_id);
    let (_rev, _cbor) = deck2.recv_full_scene().await;

    match deck1.recv_envelope().await.payload {
        Payload::Superseded(sup) => assert_eq!(sup.new_session_id, ack2.session_id),
        other => panic!("expected Superseded on session 1, got {other:?}"),
    }

    let outcome1 = tokio::time::timeout(Duration::from_secs(3), task1)
        .await
        .expect("session 1 must exit after Superseded")
        .expect("join1")
        .expect("ok1");
    assert_eq!(
        outcome1,
        SessionOutcome::Superseded {
            device_id: TEST_DEVICE_ID.to_owned(),
            session_id: ack1.session_id,
            new_session_id: ack2.session_id,
            released_keys: 0,
        }
    );

    let snap = state
        .device_snapshots()
        .into_iter()
        .find(|d| d.device_id == TEST_DEVICE_ID)
        .expect("snapshot");
    assert!(snap.connected);
    assert_eq!(snap.session_id, Some(ack2.session_id));

    cancel2.cancel();
    let _ = task2.await.expect("join2").expect("ok2");
}

#[tokio::test]
async fn test_5_target_switch_mid_hold_routes_release_to_original_target() {
    let targets = Arc::new(TargetRegistry::new());
    let target_a = make_mock_target("target-a");
    let target_b = make_mock_target("target-b");
    targets.register(Arc::clone(&target_a) as Arc<dyn TargetAgent>);
    targets.register(Arc::clone(&target_b) as Arc<dyn TargetAgent>);

    let state = make_hub_state(Arc::clone(&targets));
    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x66u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 201,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        target_a.executor().backend().currently_pressed_keys().len() == 2
    })
    .await;
    assert_eq!(
        target_b.executor().backend().events(),
        Vec::<MockEvent>::new()
    );

    targets
        .set_active_target("target-b")
        .expect("switch to target-b");

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 202,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Release,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        target_a
            .executor()
            .backend()
            .currently_pressed_keys()
            .is_empty()
    })
    .await;

    assert_eq!(target_a.executor().held_key_count(), 0);
    assert_eq!(
        target_b.executor().backend().events(),
        Vec::<MockEvent>::new()
    );

    // Subsequent new interaction routes cleanly to target-b
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 203,
        scene_revision: 1,
        widget_id: "btn_mute".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        target_b.executor().backend().events() == vec![MockEvent::Media(MediaCmd::MuteToggle)]
    })
    .await;

    cancel.cancel();
    let _ = session_task.await.expect("join").expect("ok");
}

struct ApiCall<'a> {
    method: Method,
    uri: &'a str,
    host: &'a str,
    origin: Option<&'a str>,
    auth: Option<&'a str>,
    content_type: Option<&'a str>,
    body: &'static str,
}

impl<'a> ApiCall<'a> {
    const fn post_json(uri: &'a str, auth: &'a str, body: &'static str) -> Self {
        Self {
            method: Method::POST,
            uri,
            host: "127.0.0.1:4170",
            origin: Some("http://127.0.0.1:4170"),
            auth: Some(auth),
            content_type: Some("application/json"),
            body,
        }
    }
}

async fn send_api(router: &axum::Router, call: ApiCall<'_>) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(call.method)
        .uri(call.uri)
        .header(header::HOST, call.host);
    if let Some(o) = call.origin {
        builder = builder.header(header::ORIGIN, o);
    }
    if let Some(a) = call.auth {
        builder = builder.header(header::AUTHORIZATION, a);
    }
    if let Some(ct) = call.content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req = builder.body(Body::from(call.body)).expect("valid request");
    router.clone().oneshot(req).await.expect("oneshot")
}

async fn assert_api_security_matrix(router: &axum::Router, auth: &str, release_uri: &str) {
    // Missing & invalid Bearer token -> 401
    assert_eq!(
        send_api(
            router,
            ApiCall {
                method: Method::GET,
                uri: "/api/v1/health",
                host: "127.0.0.1:4170",
                origin: None,
                auth: None,
                content_type: None,
                body: "",
            },
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    // Duplicate Host header -> 400 Bad Request
    let dup_host_req = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/health")
        .header(header::HOST, "127.0.0.1:4170")
        .header(header::HOST, "evil.com")
        .header(header::AUTHORIZATION, auth)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(dup_host_req).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    // Wrong port (4171 != 4170) & port 0 -> 403 Forbidden
    for bad_host in ["evil.com", "127.0.0.1:0", "127.0.0.1:4171"] {
        assert_eq!(
            send_api(
                router,
                ApiCall {
                    method: Method::GET,
                    uri: "/api/v1/health",
                    host: bad_host,
                    origin: None,
                    auth: Some(auth),
                    content_type: None,
                    body: "",
                },
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
    }

    // Missing Content-Type or non-JSON Content-Type on POST -> 415 Unsupported Media Type
    for bad_ct in [None, Some("text/plain")] {
        assert_eq!(
            send_api(
                router,
                ApiCall {
                    method: Method::POST,
                    uri: release_uri,
                    host: "127.0.0.1:4170",
                    origin: Some("http://127.0.0.1:4170"),
                    auth: Some(auth),
                    content_type: bad_ct,
                    body: r#"{"ttl_secs":300}"#,
                },
            )
            .await
            .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    assert_flasher_cors_scoping(router, auth, release_uri).await;
}

async fn assert_flasher_cors_scoping(router: &axum::Router, auth: &str, release_uri: &str) {
    // Allowed HTTPS flasher origin: OPTIONS preflight allowed ONLY on release/reclaim-serial,
    // strictly rejected on /api/v1/health!
    let preflight = send_api(
        router,
        ApiCall {
            method: Method::OPTIONS,
            uri: release_uri,
            host: "127.0.0.1:4170",
            origin: Some(TEST_FLASHER_ORIGIN),
            auth: None,
            content_type: None,
            body: "",
        },
    )
    .await;
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(TEST_FLASHER_ORIGIN)
    );

    assert_eq!(
        send_api(
            router,
            ApiCall {
                method: Method::GET,
                uri: "/api/v1/health",
                host: "127.0.0.1:4170",
                origin: Some(TEST_FLASHER_ORIGIN),
                auth: Some(auth),
                content_type: None,
                body: "",
            },
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn test_6_control_api_hardening_port_mapping_and_close_wait_on_release_serial() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    targets.register(make_mock_target("workstation") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let auth = format!("Bearer {TEST_API_TOKEN}");
    let release_uri = format!("/api/v1/devices/{TEST_DEVICE_ID}/release-serial");
    let reclaim_uri = format!("/api/v1/devices/{TEST_DEVICE_ID}/reclaim-serial");
    let resync_uri = format!("/api/v1/devices/{TEST_DEVICE_ID}/scene/resync");

    assert_api_security_matrix(&router, &auth, &release_uri).await;

    #[cfg(windows)]
    let (port_register, port_query) = ("com5", "COM5");
    #[cfg(not(windows))]
    let (port_register, port_query) = ("/dev/cu.usbmodem14101", "/dev/cu.usbmodem14101");

    // Start live USB duplex session bound to the platform test port
    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let session_task = tokio::spawn(run_deck_session_with_port(
        hub_stream,
        ActiveTransport::Usb,
        Some(port_register.to_owned()),
        Arc::clone(&state),
        CancellationToken::new(),
    ));
    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x77u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    // Scene resync via API
    assert_eq!(
        send_api(&router, ApiCall::post_json(&resync_uri, &auth, ""))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(deck.recv_full_scene().await.0, 1);

    // Release serial by device_id from configured HTTPS flasher origin:
    // MUST block COM5 AND await handle close BEFORE returning 200 OK!
    let release_resp = send_api(
        &router,
        ApiCall {
            method: Method::POST,
            uri: &release_uri,
            host: "127.0.0.1:4170",
            origin: Some(TEST_FLASHER_ORIGIN),
            auth: Some(&auth),
            content_type: Some("application/json"),
            body: r#"{"ttl_secs":300}"#,
        },
    )
    .await;
    assert_eq!(release_resp.status(), StatusCode::OK);
    assert_eq!(
        release_resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(TEST_FLASHER_ORIGIN)
    );

    // By the time 200 OK returns, BOTH device_id AND mapped COM5 are released, the firmware
    // received explicit `Superseded(serial_released)` before COM close, AND session closed!
    match deck.recv_envelope().await.payload {
        Payload::Superseded(sup) => {
            assert_eq!(sup.new_session_id, 0);
            assert_eq!(sup.reason.as_deref(), Some("serial_released"));
        }
        other => panic!("expected Superseded(serial_released) on release-serial, got {other:?}"),
    }
    assert!(
        state
            .serial_leases()
            .is_released(Some(TEST_DEVICE_ID), None)
    );
    assert!(state.serial_leases().is_released(None, Some(port_query)));
    assert_eq!(state.serial_leases().active_usb_session_count(), 0);

    let outcome = tokio::time::timeout(Duration::from_secs(1), session_task)
        .await
        .expect("USB session must already be closed")
        .expect("join")
        .expect("clean cancel");
    assert!(matches!(outcome, SessionOutcome::Cancelled { .. }));

    // Reclaim by device_id clears BOTH device_id AND mapped serial port
    assert_eq!(
        send_api(&router, ApiCall::post_json(&reclaim_uri, &auth, ""))
            .await
            .status(),
        StatusCode::OK
    );
    assert!(!state.serial_leases().is_released(None, Some(port_query)));
}

#[tokio::test]
async fn test_7_stale_scene_revision_rejects_press_with_stale_rev_while_release_succeeds() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x81u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    // 1. Hold key on current revision 1
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 301,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        local.executor().backend().currently_pressed_keys().len() == 2
    })
    .await;

    // 2. Hub advances authoritative scene to revision 2
    let mut rev2_scene = default_phase1b_scene();
    rev2_scene.revision = 2;
    state.set_scene(rev2_scene).expect("set rev 2");

    // 3. Stale Press with scene_revision=1 MUST be rejected with ProtoErrorCode::StaleRev
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 302,
        scene_revision: 1,
        widget_id: "btn_mute".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    let err_payload = loop {
        match deck.recv_envelope().await.payload {
            Payload::CreditGrant(_) => {}
            other => break other,
        }
    };
    match err_payload {
        Payload::Error(err) => assert_eq!(err.code, ProtoErrorCode::StaleRev),
        other => panic!("expected ProtoError(StaleRev), got {other:?}"),
    }
    assert!(
        !local
            .executor()
            .backend()
            .events()
            .contains(&MockEvent::Media(MediaCmd::MuteToggle))
    );

    // 4. Release with old scene_revision=1 MUST still succeed (exempt from StaleRev)!
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 303,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Release,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        local
            .executor()
            .backend()
            .currently_pressed_keys()
            .is_empty()
    })
    .await;
    assert_eq!(local.executor().held_key_count(), 0);

    cancel.cancel();
    let _ = session_task.await.expect("join").expect("ok");
}

#[tokio::test]
async fn test_8_repressing_held_widget_releases_previous_lease_cleanly() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x82u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    // First Press acquires lease 1
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 401,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        local.executor().active_lease_count() == 1
    })
    .await;

    // Second Press WITHOUT Release (e.g. dropped release frame) MUST release lease 1 before lease 2!
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 402,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        local
            .executor()
            .backend()
            .events()
            .iter()
            .filter(|e| matches!(e, MockEvent::KeyUp(_)))
            .count()
            >= 2
    })
    .await;
    // Exactly 1 active lease remains (never leaked lease 1!)
    assert_eq!(local.executor().active_lease_count(), 1);

    // Single Release clears the remaining lease cleanly -> zero stuck keys
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 403,
        scene_revision: 1,
        widget_id: "btn_hold_ptt".to_owned(),
        kind: InputKind::Release,
        value: None,
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        local
            .executor()
            .backend()
            .currently_pressed_keys()
            .is_empty()
    })
    .await;
    assert_eq!(local.executor().active_lease_count(), 0);

    cancel.cancel();
    let _ = session_task.await.expect("join").expect("ok");
}

#[tokio::test]
async fn test_9_long_slider_drag_refreshes_deadline_and_preserves_target() {
    let targets = Arc::new(TargetRegistry::new());
    let target_a = make_mock_target("target-a");
    let target_b = make_mock_target("target-b");
    targets.register(Arc::clone(&target_a) as Arc<dyn TargetAgent>);
    targets.register(Arc::clone(&target_b) as Arc<dyn TargetAgent>);
    let state = make_hub_state(Arc::clone(&targets));

    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x83u8; 32])
            .await
            .authenticated
    );
    let (_rev, _cbor) = deck.recv_full_scene().await;

    // Start slider drag on target-a, switch active_target to target-b mid-drag,
    // keep dragging smoothly over multiple ticks, then SliderEnd -> all route to target-a!
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 500,
        scene_revision: 1,
        widget_id: "slider_master".to_owned(),
        kind: InputKind::SliderMove,
        value: Some(200),
    }))
    .await;
    wait_until(Duration::from_secs(2), || {
        target_a.executor().backend().events().len() == 1
    })
    .await;

    targets
        .set_active_target("target-b")
        .expect("switch to target-b");

    for (idx, val) in [350, 500, 650, 800].into_iter().enumerate() {
        tokio::time::sleep(Duration::from_millis(25)).await;
        deck.send_payload(Payload::InputEvent(InputEvent {
            event_id: 501 + idx as u64,
            scene_revision: 1,
            widget_id: "slider_master".to_owned(),
            kind: InputKind::SliderMove,
            value: Some(val),
        }))
        .await;
    }

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 510,
        scene_revision: 1,
        widget_id: "slider_master".to_owned(),
        kind: InputKind::SliderEnd,
        value: Some(900),
    }))
    .await;

    wait_until(Duration::from_secs(2), || {
        target_a.executor().backend().events().len() == 6
    })
    .await;
    assert_eq!(
        target_b.executor().backend().events(),
        Vec::<MockEvent>::new()
    );

    cancel.cancel();
    let _ = session_task.await.expect("join").expect("ok");
}

#[tokio::test]
async fn test_10_switch_tab_button_emits_active_tab_id_patch_and_ignores_unknown_tab() {
    let local = make_mock_target("local");
    let targets = Arc::new(TargetRegistry::new());
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);

    let hub_state = make_hub_state(targets);
    let mut scene = default_phase1b_scene();
    scene.actions.insert(
        "btn_bad_tab".to_owned(),
        openplaten_hub::ButtonAction::SwitchTab {
            tab_id: "nonexistent".to_owned(),
        },
    );
    hub_state.set_scene(scene).expect("valid custom scene");

    let (hub_stream, dev_stream) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&hub_state),
        cancel.clone(),
    ));

    let mut deck = MockDeckPeer::new(dev_stream);
    let ack = deck
        .authenticate(TEST_DEVICE_ID, TEST_PSK_BYTES, [0x91u8; 32])
        .await;
    assert!(ack.authenticated);
    let (rev, _) = deck.recv_full_scene().await;
    deck.send_payload(Payload::SceneApplied(SceneApplied {
        rev,
        ok: true,
        err: None,
    }))
    .await;

    // 1. Pressing `btn_tab_utils` sends a WidgetPatch switching to "utilities".
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 1,
        scene_revision: rev,
        widget_id: "btn_tab_utils".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    let patch_utils = loop {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload
            && p.active_tab_id.is_some()
        {
            break p;
        }
    };
    assert_eq!(patch_utils.base_rev, rev);
    assert_eq!(patch_utils.deltas.len(), 0);
    assert_eq!(patch_utils.active_tab_id.as_deref(), Some("utilities"));

    // 2. Pressing `btn_tab_main` switches back to "main".
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 2,
        scene_revision: rev,
        widget_id: "btn_tab_main".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    let patch_main = loop {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            break p;
        }
    };
    assert_eq!(patch_main.base_rev, rev);
    assert_eq!(patch_main.deltas.len(), 0);
    assert_eq!(patch_main.active_tab_id.as_deref(), Some("main"));

    // 3. Pressing an action targeting an unknown tab_id emits NO WidgetPatch (verified via Toast fence).
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 3,
        scene_revision: rev,
        widget_id: "btn_bad_tab".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    let _ = hub_state.broadcast_toast("fence", 1000);
    loop {
        match deck.recv_envelope().await.payload {
            Payload::CreditGrant(_) => {}
            Payload::Toast(ref t) if t.message == "fence" => break,
            other => {
                panic!("expected no WidgetPatch for unknown tab_id, got {other:?}");
            }
        }
    }

    cancel.cancel();
    let _ = session_task.await;
}
