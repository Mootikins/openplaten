//! End-to-end integration tests for Phase 2A (Secure `wss://` Deck Listener)
//! and Phase 2B (Outbound Mutual-Auth Remote Agent Server & Client).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use openplaten_agent::{
    AgentCommand, AgentError, AgentExecutor, AgentResponse, Capability, CapabilityPolicy, KeyCode,
    MediaCmd, MockEvent, MockOsBackend, PhysicalKey, TargetOs,
};
use openplaten_hub::{
    ApiToken, HubConfig, HubState, HubTlsIdentity, LocalAgentTarget, PairedAgent, PairedDevice,
    RemoteAgentError, SessionOutcome, TargetAgent, TargetRegistry, WSS_DECK_PATH,
    build_pinned_client_config, connect_remote_agent, decode_wire_scene_cbor,
    default_phase1b_scene, run_deck_session, serve_wss_hub_listener,
};
use openplaten_protocol::{
    ActiveTransport, AssetAck, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, Envelope, HandshakeTranscript, Hello, HelloAck, InputEvent, InputKind,
    Lane, MAX_SCENE_CHUNK, PROTOCOL_VERSION, Payload, ProtoErrorCode, Psk, UsbCobsCodec,
    compute_transcript_mac, decode_envelope, encode_envelope, verify_transcript_mac,
};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::DuplexStream;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;

const TEST_DEVICE_ID: &str = "openplaten-lcd5-wifi-01";
const TEST_AGENT_ID: &str = "macbook";
const TEST_HUB_ID: &str = "openplaten-hub-phase2";
const TEST_DEVICE_PSK: &[u8] = b"openplaten-wifi-device-psk-01234";
const TEST_AGENT_PSK: &[u8] = b"openplaten-remote-agent-psk-7890";
const TEST_API_TOKEN: &str = "phase2-hub-api-token-0123456789abcdef";

fn permissive_policy() -> CapabilityPolicy {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    policy.grant(Capability::ArbitraryKeyboard);
    policy.grant(Capability::NamedHotkeys);
    policy
}

fn make_mock_target(id: &str) -> Arc<LocalAgentTarget<MockOsBackend>> {
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), permissive_policy());
    Arc::new(LocalAgentTarget::new(id, executor))
}

fn make_hub_state(targets: Arc<TargetRegistry>) -> Arc<HubState> {
    let device_psk = Psk::new(TEST_DEVICE_PSK.to_vec()).expect("valid device psk");
    let agent_psk = Psk::new(TEST_AGENT_PSK.to_vec()).expect("valid agent psk");
    let token = ApiToken::new(TEST_API_TOKEN).expect("valid token");
    let mut config = HubConfig::new(token);
    TEST_HUB_ID.clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config.paired_devices.push(
        PairedDevice::new(TEST_DEVICE_ID, device_psk, "Wi-Fi Deck").expect("valid paired device"),
    );
    config
        .paired_agents
        .push(PairedAgent::new(TEST_AGENT_ID, agent_psk).expect("valid paired agent"));
    Arc::new(HubState::new(config, targets, default_phase1b_scene()).expect("valid hub state"))
}

async fn start_wss_hub(
    state: Arc<HubState>,
    cancel: CancellationToken,
) -> (SocketAddr, Arc<HubTlsIdentity>, tokio::task::JoinHandle<()>) {
    let identity = Arc::new(
        HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &[]).expect("generate ECDSA P-256 cert"),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral wss port");
    let addr = listener.local_addr().expect("local_addr");
    let id_clone = Arc::clone(&identity);
    let task = tokio::spawn(async move {
        serve_wss_hub_listener(listener, &id_clone, state, cancel)
            .await
            .expect("wss hub listener ok");
    });
    (addr, identity, task)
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

struct MockWssDeckPeer {
    ws: WebSocketStream<TlsStream<TcpStream>>,
    next_seq: u64,
    last_hub_seq: u64,
}

impl MockWssDeckPeer {
    async fn connect(addr: SocketAddr, pinned_sha256: [u8; 32]) -> Result<Self, String> {
        let cfg = build_pinned_client_config(pinned_sha256).map_err(|e| e.to_string())?;
        let connector = TlsConnector::from(cfg);
        let tcp = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
        let server_name = ServerName::try_from("localhost").map_err(|e| e.to_string())?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        let url = format!("wss://{addr}{WSS_DECK_PATH}");
        let (ws, _) = tokio_tungstenite::client_async(url, tls)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            ws,
            next_seq: 1,
            last_hub_seq: 0,
        })
    }

    async fn send_payload(&mut self, payload: Payload) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let env = Envelope::new(seq, None, payload);
        let cbor = encode_envelope(&env).expect("encode envelope");
        self.ws
            .send(Message::Binary(Bytes::from(cbor)))
            .await
            .expect("send binary ws message");
    }

    async fn recv_envelope(&mut self) -> Envelope {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(3), self.ws.next())
                .await
                .expect("timed out waiting for wss frame")
                .expect("wss stream ended unexpectedly")
                .expect("valid ws message");
            match msg {
                Message::Binary(bytes) => {
                    let env = decode_envelope(&bytes).expect("valid CBOR envelope");
                    assert!(env.seq > self.last_hub_seq, "monotonic hub seq");
                    self.last_hub_seq = env.seq;
                    return env;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected ws message: {other:?}"),
            }
        }
    }

    async fn authenticate(&mut self, device_id: &str, psk: &[u8], nonce: [u8; 32]) -> HelloAck {
        let boot_id = 9001u64;
        let caps = 0x0007u64;
        self.send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.to_owned(),
            boot_id,
            fw_version: "0.2.0-wifi".to_owned(),
            capabilities: caps,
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
            other => panic!("expected AuthChallenge, got {other:?}"),
        };

        let transcript = HandshakeTranscript {
            protocol_version: challenge.protocol_version,
            device_id,
            hub_id: &challenge.hub_id,
            boot_id,
            session_id: challenge.session_id,
            device_caps: caps as u32,
            negotiated_caps: challenge.negotiated_caps as u32,
            device_nonce: &nonce,
            hub_nonce: &challenge.hub_nonce,
        };
        verify_transcript_mac(psk, DOMAIN_HUB_TRANSCRIPT, &transcript, &challenge.hub_mac)
            .expect("hub AuthChallenge MAC must verify");

        let device_mac = compute_transcript_mac(psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript)
            .expect("compute device MAC");
        self.send_payload(Payload::AuthResponse(AuthResponse {
            session_id: challenge.session_id,
            device_mac,
        }))
        .await;

        match self.recv_envelope().await.payload {
            Payload::HelloAck(ack) => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }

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
                    self.ws
                        .send(Message::Binary(Bytes::from(cbor)))
                        .await
                        .expect("send ws");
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
                    self.ws
                        .send(Message::Binary(Bytes::from(cbor)))
                        .await
                        .expect("send ws");
                }
                Payload::CreditGrant(_) | Payload::Ping(_) => {}
                Payload::SceneBegin(b) => break b,
                other => panic!("expected SceneBegin, got {other:?}"),
            }
        };
        let mut frames = 1u32;
        let mut buf = Vec::with_capacity(begin.total_len as usize);
        loop {
            match self.recv_envelope().await.payload {
                Payload::SceneChunk(chunk) => {
                    frames += 1;
                    assert_eq!(chunk.offset as usize, buf.len());
                    assert!(chunk.data.len() <= MAX_SCENE_CHUNK);
                    buf.extend_from_slice(&chunk.data);
                }
                Payload::SceneCommit(commit) => {
                    frames += 1;
                    assert_eq!(commit.rev, begin.rev);
                    break;
                }
                Payload::CreditGrant(_) | Payload::Ping(_) => {}
                other => panic!("unexpected frame during scene transfer: {other:?}"),
            }
        }
        self.send_payload(Payload::CreditGrant(CreditGrant {
            lane: Lane::Bulk,
            credits: frames,
        }))
        .await;
        let actual_hash: [u8; 32] = Sha256::digest(&buf).into();
        assert_eq!(actual_hash, begin.sha256);
        (begin.rev, buf)
    }
}

struct MockUsbDeckPeer {
    framed: Framed<DuplexStream, UsbCobsCodec>,
    next_seq: u64,
}

impl MockUsbDeckPeer {
    fn new(stream: DuplexStream) -> Self {
        Self {
            framed: Framed::new(stream, UsbCobsCodec::new()),
            next_seq: 1,
        }
    }

    async fn send_payload(&mut self, payload: Payload) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let cbor = encode_envelope(&Envelope::new(seq, None, payload)).expect("encode");
        self.framed.send(Bytes::from(cbor)).await.expect("send");
    }

    async fn recv_envelope(&mut self) -> Envelope {
        let raw = tokio::time::timeout(Duration::from_secs(3), self.framed.next())
            .await
            .expect("timeout")
            .expect("eof")
            .expect("cobs");
        decode_envelope(&raw).expect("cbor")
    }

    async fn authenticate(&mut self, device_id: &str, psk: &[u8], nonce: [u8; 32]) -> HelloAck {
        let boot_id = 4001u64;
        let caps = 0x0007u64;
        self.send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.to_owned(),
            boot_id,
            fw_version: "0.2.0-usb".to_owned(),
            capabilities: caps,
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
            other => panic!("expected AuthChallenge, got {other:?}"),
        };
        let transcript = HandshakeTranscript {
            protocol_version: challenge.protocol_version,
            device_id,
            hub_id: &challenge.hub_id,
            boot_id,
            session_id: challenge.session_id,
            device_caps: caps as u32,
            negotiated_caps: challenge.negotiated_caps as u32,
            device_nonce: &nonce,
            hub_nonce: &challenge.hub_nonce,
        };
        verify_transcript_mac(psk, DOMAIN_HUB_TRANSCRIPT, &transcript, &challenge.hub_mac)
            .expect("hub mac");
        let device_mac =
            compute_transcript_mac(psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript).expect("dev mac");
        self.send_payload(Payload::AuthResponse(AuthResponse {
            session_id: challenge.session_id,
            device_mac,
        }))
        .await;
        match self.recv_envelope().await.payload {
            Payload::HelloAck(ack) => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }

    async fn drain_initial_scene(&mut self) {
        loop {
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
                Payload::SceneCommit(_) => return,
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn test_1_pinned_wss_deck_handshake_scene_and_button_execution() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    let mut deck = MockWssDeckPeer::connect(wss_addr, tls_id.fingerprint_sha256())
        .await
        .expect("pinned wss connect must succeed");

    let ack = deck
        .authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK, [0xA1u8; 32])
        .await;
    assert!(ack.authenticated);
    assert!(ack.session_id >= 1);

    let (rev, cbor) = deck.recv_full_scene().await;
    assert_eq!(rev, 1);
    let wire = decode_wire_scene_cbor(&cbor).expect("valid wire scene");
    assert_eq!(wire.active_tab_index, Some(0));
    assert_eq!(wire.tabs.len(), 2);
    assert_eq!(wire.tabs[0].widgets.len(), 9);

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "btn_play_pause".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;

    wait_until(Duration::from_secs(2), || {
        local.executor().backend().events() == vec![MockEvent::Media(MediaCmd::PlayPause)]
    })
    .await;

    let snap = state
        .device_snapshots()
        .into_iter()
        .find(|d| d.device_id == TEST_DEVICE_ID)
        .expect("snapshot");
    assert!(snap.connected);
    assert_eq!(snap.transport, Some(ActiveTransport::Wifi));

    hub_cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn test_2_usb_to_wifi_wss_session_migration_supersedes_with_zero_stuck_keys() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    // 1. Authenticate over USB and hold a key (`btn_hold_ptt` = Shift + F13).
    let (usb_hub, usb_dev) = tokio::io::duplex(16 * 1024);
    let usb_task = tokio::spawn(run_deck_session(
        usb_hub,
        ActiveTransport::Usb,
        Arc::clone(&state),
        CancellationToken::new(),
    ));
    let mut usb_deck = MockUsbDeckPeer::new(usb_dev);
    let usb_ack = usb_deck
        .authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK, [0xB1u8; 32])
        .await;
    assert!(usb_ack.authenticated);
    usb_deck.drain_initial_scene().await;

    usb_deck
        .send_payload(Payload::InputEvent(InputEvent {
            event_id: 10,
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

    // 2. Migrate to Wi-Fi `wss://` for the SAME device_id.
    let mut wss_deck = MockWssDeckPeer::connect(wss_addr, tls_id.fingerprint_sha256())
        .await
        .expect("wss connect");
    let wss_ack = wss_deck
        .authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK, [0xB2u8; 32])
        .await;
    assert!(wss_ack.authenticated);
    assert!(wss_ack.session_id > usb_ack.session_id);
    let _ = wss_deck.recv_full_scene().await;

    // 3. USB session MUST receive `Superseded`, exit cleanly, and release held keys!
    match usb_deck.recv_envelope().await.payload {
        Payload::Superseded(sup) => assert_eq!(sup.new_session_id, wss_ack.session_id),
        other => panic!("expected Superseded on USB session, got {other:?}"),
    }
    let usb_outcome = tokio::time::timeout(Duration::from_secs(3), usb_task)
        .await
        .expect("usb exit")
        .expect("join")
        .expect("ok");
    assert_eq!(
        usb_outcome,
        SessionOutcome::Superseded {
            device_id: TEST_DEVICE_ID.to_owned(),
            session_id: usb_ack.session_id,
            new_session_id: wss_ack.session_id,
            released_keys: 2,
        }
    );
    assert!(
        local
            .executor()
            .backend()
            .currently_pressed_keys()
            .is_empty(),
        "zero stuck keys allowed across USB -> Wi-Fi migration"
    );

    // 4. Wi-Fi `wss://` session is now the sole authoritative session.
    let snap = state
        .device_snapshots()
        .into_iter()
        .find(|d| d.device_id == TEST_DEVICE_ID)
        .expect("snapshot");
    assert!(snap.connected);
    assert_eq!(snap.session_id, Some(wss_ack.session_id));
    assert_eq!(snap.transport, Some(ActiveTransport::Wifi));

    hub_cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn test_3_pinned_cert_verification_rejects_wrong_fingerprint() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    let mut wrong_fp = tls_id.fingerprint_sha256();
    wrong_fp[0] ^= 0xFF;

    // Deck pinned to wrong SHA-256 MUST fail TLS handshake immediately.
    let deck_err = MockWssDeckPeer::connect(wss_addr, wrong_fp)
        .await
        .err()
        .expect("wrong fingerprint must be rejected");
    assert_ne!(deck_err, "");

    // Remote agent pinned to wrong SHA-256 MUST also fail TLS handshake immediately.
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::MacOs), permissive_policy());
    let agent_psk = Psk::new(TEST_AGENT_PSK.to_vec()).expect("psk");
    let agent_res = connect_remote_agent(
        wss_addr,
        wrong_fp,
        TEST_AGENT_ID.to_owned(),
        agent_psk,
        executor,
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(agent_res, Err(RemoteAgentError::Tls(_))));

    hub_cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn test_4_one_esp32_controls_two_computers_via_outbound_remote_agent() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(Arc::clone(&targets));

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    // 1. Second PC ("macbook") dials OUT to Hub over pinned `wss://`.
    let mac_executor = AgentExecutor::new(MockOsBackend::new(TargetOs::MacOs), permissive_policy());
    let mac_exec_observer = mac_executor.clone();
    let agent_psk = Psk::new(TEST_AGENT_PSK.to_vec()).expect("psk");
    let agent_cancel = CancellationToken::new();
    let agent_task = tokio::spawn(connect_remote_agent(
        wss_addr,
        tls_id.fingerprint_sha256(),
        TEST_AGENT_ID.to_owned(),
        agent_psk,
        mac_executor,
        agent_cancel.clone(),
    ));

    wait_until(Duration::from_secs(3), || targets.target_count() == 2).await;

    // 2. Wi-Fi deck connects and switches active_target to "macbook".
    let mut deck = MockWssDeckPeer::connect(wss_addr, tls_id.fingerprint_sha256())
        .await
        .expect("deck connect");
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK, [0xC1u8; 32])
            .await
            .authenticated
    );
    let _ = deck.recv_full_scene().await;

    targets
        .set_active_target(TEST_AGENT_ID)
        .expect("switch active_target to macbook");

    // 3. Button press MUST execute on "macbook", NOT "local"!
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "btn_mute".to_owned(),
        kind: InputKind::Press,
        value: None,
    }))
    .await;

    wait_until(Duration::from_secs(2), || {
        mac_exec_observer.backend().events() == vec![MockEvent::Media(MediaCmd::MuteToggle)]
    })
    .await;
    assert_eq!(local.executor().backend().events(), Vec::<MockEvent>::new());

    // 4. Disconnect remote agent -> target unregisters cleanly, and next press fails with
    //    HostOffline (mapped to ProtoErrorCode::Busy) — NEVER silently rerouting to "local"!
    agent_cancel.cancel();
    agent_task
        .await
        .expect("join agent")
        .expect("clean agent exit");

    wait_until(Duration::from_secs(2), || targets.target_count() == 1).await;

    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 2,
        scene_revision: 1,
        widget_id: "btn_play_pause".to_owned(),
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
        Payload::Error(proto_err) => {
            assert_eq!(proto_err.code, ProtoErrorCode::Busy);
            assert!(
                proto_err
                    .message
                    .as_deref()
                    .is_some_and(|m| m.contains("host_offline"))
            );
        }
        other => panic!("expected ProtoError(Busy/host_offline), got {other:?}"),
    }
    assert_eq!(
        local.executor().backend().events(),
        Vec::<MockEvent>::new(),
        "must never silently reroute to local when remote target goes offline"
    );

    hub_cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn test_5_oversized_deck_ws_frame_is_fatal_and_reconnecting_agent_cancels_old() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(Arc::clone(&targets));

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    // 1. Oversized (>4096 B) binary frame on `/ws/deck` must terminate the deck session cleanly!
    let mut deck = MockWssDeckPeer::connect(wss_addr, tls_id.fingerprint_sha256())
        .await
        .expect("deck connect");
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK, [0xD1u8; 32])
            .await
            .authenticated
    );
    let _ = deck.recv_full_scene().await;

    // Send a 5000-byte binary message exceeding `deck_websocket_config()` 4096 B limit.
    let _ = deck
        .ws
        .send(Message::Binary(Bytes::from(vec![0xAAu8; 5000])))
        .await;

    wait_until(Duration::from_secs(2), || state.active_device_count() == 0).await;

    // 2. Reconnecting remote agent with same `agent_id` MUST cancel old connection cleanly.
    let exec1 = AgentExecutor::new(MockOsBackend::new(TargetOs::MacOs), permissive_policy());
    let psk1 = Psk::new(TEST_AGENT_PSK.to_vec()).expect("psk1");
    let agent1_task = tokio::spawn(connect_remote_agent(
        wss_addr,
        tls_id.fingerprint_sha256(),
        TEST_AGENT_ID.to_owned(),
        psk1,
        exec1,
        CancellationToken::new(),
    ));
    wait_until(Duration::from_secs(2), || targets.target_count() == 2).await;

    let exec2 = AgentExecutor::new(MockOsBackend::new(TargetOs::MacOs), permissive_policy());
    let psk2 = Psk::new(TEST_AGENT_PSK.to_vec()).expect("psk2");
    let cancel2 = CancellationToken::new();
    let agent2_task = tokio::spawn(connect_remote_agent(
        wss_addr,
        tls_id.fingerprint_sha256(),
        TEST_AGENT_ID.to_owned(),
        psk2,
        exec2,
        cancel2.clone(),
    ));

    // Old agent1 task MUST exit promptly once replaced by agent2!
    tokio::time::timeout(Duration::from_secs(3), agent1_task)
        .await
        .expect("displaced remote agent must exit promptly")
        .expect("join1")
        .expect("clean exit1");
    assert_eq!(targets.target_count(), 2);

    cancel2.cancel();
    let _ = agent2_task.await;
    hub_cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn test_6_remote_agent_json_roundtrip_idle_ms_foreground_app_and_errors_over_wss() {
    let targets = Arc::new(TargetRegistry::new());
    let state = make_hub_state(Arc::clone(&targets));

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    // Grant HealthTelemetry + WindowMetadata + MediaControl, keep ShellExecution denied.
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::WindowMetadata);
    policy.grant(Capability::MediaControl);
    let mac_executor = AgentExecutor::new(MockOsBackend::new(TargetOs::MacOs), policy);
    let agent_psk = Psk::new(TEST_AGENT_PSK.to_vec()).expect("psk");
    let agent_cancel = CancellationToken::new();
    let agent_task = tokio::spawn(connect_remote_agent(
        wss_addr,
        tls_id.fingerprint_sha256(),
        TEST_AGENT_ID.to_owned(),
        agent_psk,
        mac_executor,
        agent_cancel.clone(),
    ));

    wait_until(Duration::from_secs(3), || targets.target_count() == 1).await;

    let ctx = targets
        .resolve_action_context(TEST_DEVICE_ID, 1, Some(TEST_AGENT_ID), None)
        .expect("resolve macbook");

    // 1. GetIdleMs -> AgentResponse::IdleMs(1250) (adjacently tagged JSON tuple variant)
    let idle = targets
        .dispatch(&ctx, AgentCommand::GetIdleMs)
        .await
        .expect("GetIdleMs over wss");
    assert_eq!(idle, AgentResponse::IdleMs(1_250));

    // 2. GetForegroundApp -> AgentResponse::ForegroundApp(Some(...))
    let fg = targets
        .dispatch(&ctx, AgentCommand::GetForegroundApp)
        .await
        .expect("GetForegroundApp over wss");
    match fg {
        AgentResponse::ForegroundApp(Some(info)) => {
            assert_eq!(info.process_name, "Code.exe");
            assert_eq!(info.pid, 4242);
        }
        other => panic!("expected ForegroundApp(Some), got {other:?}"),
    }

    // 3. Media(Next) -> Ack
    let ack = targets
        .dispatch(&ctx, AgentCommand::Media(MediaCmd::Next))
        .await
        .expect("Media(Next) over wss");
    assert_eq!(ack, AgentResponse::Ack);

    // 4. Denied capability -> AgentError::PermissionDenied serialized cleanly over JSON-WSS
    let err = targets
        .dispatch(
            &ctx,
            AgentCommand::RunShell {
                command: "echo blocked".to_owned(),
            },
        )
        .await
        .expect_err("ShellExecution must be denied");
    assert!(matches!(
        err,
        AgentError::PermissionDenied {
            capability: Capability::ShellExecution,
            ..
        }
    ));

    agent_cancel.cancel();
    let _ = agent_task.await;
    hub_cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn test_7_silent_wifi_deck_hits_idle_read_deadline_and_releases_held_keys() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);

    let device_psk = Psk::new(TEST_DEVICE_PSK.to_vec()).expect("psk");
    let token = ApiToken::new(TEST_API_TOKEN).expect("token");
    let mut config = HubConfig::new(token);
    TEST_HUB_ID.clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config.deck_ping_interval = Duration::from_millis(60);
    config.deck_idle_read_timeout = Duration::from_millis(180);
    config
        .paired_devices
        .push(PairedDevice::new(TEST_DEVICE_ID, device_psk, "Wi-Fi Deck").expect("valid device"));
    let state =
        Arc::new(HubState::new(config, targets, default_phase1b_scene()).expect("valid hub state"));

    let hub_cancel = CancellationToken::new();
    let (wss_addr, tls_id, wss_task) = start_wss_hub(Arc::clone(&state), hub_cancel.clone()).await;

    let mut deck = MockWssDeckPeer::connect(wss_addr, tls_id.fingerprint_sha256())
        .await
        .expect("deck connect");
    assert!(
        deck.authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK, [0xE1u8; 32])
            .await
            .authenticated
    );
    let _ = deck.recv_full_scene().await;

    // Hold a key and then go completely silent (simulating blackholed Wi-Fi drop without TCP FIN).
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 1,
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

    // Keep `_deck` open without sending anything -> idle_read_timeout fires and releases held keys!
    wait_until(Duration::from_secs(2), || {
        state.active_device_count() == 0
            && local
                .executor()
                .backend()
                .currently_pressed_keys()
                .is_empty()
    })
    .await;
    drop(deck);

    hub_cancel.cancel();
    let _ = wss_task.await;
}
