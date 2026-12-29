//! End-to-end integration tests covering:
//! 1. Hub asset transcoding (`openplaten-assets` via `POST /api/v1/assets`) & paced Bulk-lane device sync
//!    (`AssetPutStart` -> `AssetPutChunk` <= `MAX_ASSET_CHUNK` -> `AssetPutCommit`), Control-lane
//!    preemption over Bulk, `known_assets` deduplication, `AssetAck` `next_offset` resume,
//!    already-cached fast-path, and `WidgetPatch` referencing a new `img_hash16`.
//! 2. Atomic JSON persistence (`HubStore`) & Live Editing Control API (`GET/PUT /api/v1/scene`,
//!    `POST/GET /api/v1/assets`, `POST /api/v1/toast`, `GET /api/v1/hub/pairing`) including
//!    strict security middleware, validation bounds, and 2 MiB vs 64 KiB body limits.
//! 3. Bidirectional Windows/host Master Volume sync in `spawn_telemetry_patch_loop` (change-only
//!    updates for `vol_master`/`slider_master` and `btn_mute`, plus 1.5s drag suppression).
//! 4. End-to-end loopback compatibility between standalone `openplaten-agent::client` and `openplaten-hub`'s
//!    `serve_wss_hub_listener` (pinned TLS, wrong pin rejection, RPC execution, stuck-key release
//!    on disconnect, and exponential reconnect backoff).

#![allow(clippy::too_many_lines)]

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use openplaten_agent::client::{
    AgentClientConfig, ClientError, connect_and_run_once, run_with_reconnect_backoff,
};
use openplaten_agent::{
    AgentCommand, AgentExecutor, AgentResponse, Capability, CapabilityPolicy, KeyCode, MediaCmd,
    MockEvent, MockOsBackend, PhysicalKey, TargetOs, VolumeState,
};
use openplaten_assets::parse_lvgl_header;
use openplaten_hub::{
    ApiToken, AssetMetadata, HubConfig, HubPairingInfo, HubState, HubStore, HubTlsIdentity,
    LocalAgentTarget, MAX_API_BODY_BYTES, MAX_ASSET_API_BODY_BYTES, PairedAgent, PairedDevice,
    SceneDocument, TabDef, TabScope, TargetAgent, TargetRegistry, WidgetDef, WidgetKind,
    build_router_with_port, default_phase1b_scene, run_deck_session, serve_wss_hub_listener,
    spawn_telemetry_patch_loop,
};
use openplaten_protocol::{
    ActiveTransport, AssetAck, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, Envelope, HandshakeTranscript, Hello, HelloAck, InputEvent, InputKind,
    Lane, MAX_ASSET_CHUNK, PROTOCOL_VERSION, Payload, Psk, SceneApplied, UsbCobsCodec, WidgetDelta,
    compute_transcript_mac, decode_envelope, encode_envelope, verify_transcript_mac,
};
use sha2::{Digest, Sha256};
use tokio::io::DuplexStream;
use tokio::net::TcpListener;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const TEST_DEVICE_ID: &str = "openplaten-e2e-01";
const TEST_AGENT_ID: &str = "remote-pc-01";
const TEST_DEVICE_PSK: &[u8] = b"openplaten-e2e-device-psk-012345";
const TEST_AGENT_PSK: &[u8] = b"openplaten-e2e-remote-agent-psk8";
const TEST_API_TOKEN: &str = "e2e-hub-control-api-token-0123456789abcdef";

fn make_mock_target(id: &str) -> Arc<LocalAgentTarget<MockOsBackend>> {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    policy.grant(Capability::ArbitraryKeyboard);
    let exec = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    Arc::new(LocalAgentTarget::new(id, exec))
}

fn make_hub_state(targets: Arc<TargetRegistry>, store: Option<Arc<HubStore>>) -> Arc<HubState> {
    let dev_psk = Psk::new(TEST_DEVICE_PSK.to_vec()).expect("valid device psk");
    let agent_psk = Psk::new(TEST_AGENT_PSK.to_vec()).expect("valid agent psk");
    let token = ApiToken::new(TEST_API_TOKEN).expect("valid token");
    let mut config = HubConfig::new(token);
    "openplaten-hub-e2e".clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config
        .paired_devices
        .push(PairedDevice::new(TEST_DEVICE_ID, dev_psk, "Desk Deck").expect("valid device"));
    config
        .paired_agents
        .push(PairedAgent::new(TEST_AGENT_ID, agent_psk).expect("valid agent"));
    Arc::new(
        HubState::with_store(config, targets, default_phase1b_scene(), store)
            .expect("valid hub state"),
    )
}

fn sample_svg(color: &str) -> Vec<u8> {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <rect width="64" height="64" rx="12" fill="{color}"/>
            <circle cx="32" cy="32" r="18" fill="#ffffff" fill-opacity="0.75"/>
        </svg>"##
    )
    .into_bytes()
}

struct MockDeck {
    framed: Framed<DuplexStream, UsbCobsCodec>,
    next_seq: u64,
    last_hub_seq: u64,
}

impl MockDeck {
    fn new(stream: DuplexStream) -> Self {
        Self {
            framed: Framed::new(stream, UsbCobsCodec::new()),
            next_seq: 1,
            last_hub_seq: 0,
        }
    }

    async fn send_payload(&mut self, payload: Payload) {
        self.send_payload_with_ack(None, payload).await;
    }

    async fn send_payload_with_ack(&mut self, ack: Option<u64>, payload: Payload) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let cbor = encode_envelope(&Envelope::new(seq, ack, payload)).expect("encode");
        self.framed.send(Bytes::from(cbor)).await.expect("send");
    }

    async fn recv_envelope(&mut self) -> Envelope {
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(3), self.framed.next())
                .await
                .expect("timeout waiting for frame from hub")
                .expect("unexpected EOF")
                .expect("valid COBS");
            let env = decode_envelope(&raw).expect("valid CBOR");
            assert!(env.seq > self.last_hub_seq, "hub seq must be monotonic");
            self.last_hub_seq = env.seq;
            // Hub automatically replenishes peer Control credits every 4 inbound Control frames
            // (such as per-chunk AssetAcks); skip those bookkeeping grants here.
            if matches!(env.payload, Payload::CreditGrant(_)) {
                continue;
            }
            return env;
        }
    }

    async fn authenticate_and_drain_scene_with_apply(
        &mut self,
        nonce: [u8; 32],
        send_scene_applied: bool,
    ) -> (HelloAck, u64) {
        let boot_id = 8801u64;
        let caps = 0x0007u64;
        self.send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: TEST_DEVICE_ID.to_owned(),
            boot_id,
            fw_version: "0.4.0".to_owned(),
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
            device_id: TEST_DEVICE_ID,
            hub_id: &challenge.hub_id,
            boot_id,
            session_id: challenge.session_id,
            device_caps: caps as u32,
            negotiated_caps: challenge.negotiated_caps as u32,
            device_nonce: &nonce,
            hub_nonce: &challenge.hub_nonce,
        };
        verify_transcript_mac(
            TEST_DEVICE_PSK,
            DOMAIN_HUB_TRANSCRIPT,
            &transcript,
            &challenge.hub_mac,
        )
        .expect("hub mac");
        let dev_mac =
            compute_transcript_mac(TEST_DEVICE_PSK, DOMAIN_DEVICE_TRANSCRIPT, &transcript)
                .expect("dev mac");
        self.send_payload(Payload::AuthResponse(AuthResponse {
            session_id: challenge.session_id,
            device_mac: dev_mac,
        }))
        .await;

        let ack = match self.recv_envelope().await.payload {
            Payload::HelloAck(a) => a,
            other => panic!("expected HelloAck, got {other:?}"),
        };
        assert!(ack.authenticated);

        let mut scene_bulk_frames = 0u32;
        let committed_rev = loop {
            let env = self.recv_envelope().await;
            let seq = env.seq;
            match env.payload {
                Payload::AssetPutStart(start) => {
                    self.send_payload_with_ack(
                        Some(seq),
                        Payload::AssetAck(AssetAck {
                            hash16: start.hash16,
                            next_offset: start.total_len,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                    self.send_payload(Payload::CreditGrant(CreditGrant {
                        lane: Lane::Bulk,
                        credits: 1,
                    }))
                    .await;
                }
                Payload::AssetPutCommit(commit) => {
                    self.send_payload_with_ack(
                        Some(seq),
                        Payload::AssetAck(AssetAck {
                            hash16: commit.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                    self.send_payload(Payload::CreditGrant(CreditGrant {
                        lane: Lane::Bulk,
                        credits: 1,
                    }))
                    .await;
                }
                Payload::SceneCommit(commit) => {
                    scene_bulk_frames += 1;
                    break commit.rev;
                }
                _ => {
                    if env.msg_type().lane() == Lane::Bulk {
                        scene_bulk_frames += 1;
                    }
                }
            }
        };
        if scene_bulk_frames > 0 {
            self.send_payload(Payload::CreditGrant(CreditGrant {
                lane: Lane::Bulk,
                credits: scene_bulk_frames,
            }))
            .await;
        }
        if send_scene_applied {
            self.send_payload(Payload::SceneApplied(SceneApplied {
                rev: committed_rev,
                ok: true,
                err: None,
            }))
            .await;
        }
        (ack, committed_rev)
    }

    async fn authenticate_and_drain_scene(&mut self, nonce: [u8; 32]) -> HelloAck {
        self.authenticate_and_drain_scene_with_apply(nonce, true)
            .await
            .0
    }
}

async fn api_request(
    router: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<String>,
    token: Option<&str>,
    host: &str,
    content_type: Option<&str>,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req_body = body.map_or_else(Body::empty, Body::from);
    router
        .clone()
        .oneshot(builder.body(req_body).expect("build request"))
        .await
        .expect("router oneshot")
}

async fn response_json<T: serde::de::DeserializeOwned>(resp: axum::response::Response) -> T {
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("parse json response")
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
            "condition not met within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn test_1_asset_upload_paced_bulk_sync_control_preemption_and_known_assets_dedup() {
    let dir = std::env::temp_dir().join(format!("openplaten-hub-asset-sync-{}", Uuid::new_v4()));
    let store = Arc::new(HubStore::new(dir.clone()).expect("init store"));
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, Some(Arc::clone(&store)));
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // Connect a mock deck over USB COBS
    let (hub_stream, dev_stream) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x11u8; 32]).await;

    // 1. Upload an SVG transcoded to 64x64 RGB565A8 (12 + 64*64*3 = 12,300 bytes -> 7 chunks of <= 2048B!)
    let svg_b64 = base64::engine::general_purpose::STANDARD.encode(sample_svg("#2563EB"));
    let upload_body = serde_json::json!({
        "data_base64": svg_b64,
        "max_width": 64,
        "max_height": 64,
        "mime": "image/svg+xml"
    })
    .to_string();

    let upload_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/assets",
        Some(upload_body),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(upload_resp.status(), StatusCode::OK);
    let meta: AssetMetadata = response_json(upload_resp).await;
    assert_eq!(meta.width, 64);
    assert_eq!(meta.height, 64);
    assert_eq!(meta.format, "rgb565a8");
    assert_eq!(meta.byte_len, 12 + 64 * 64 * 3);
    assert_eq!(meta.hash16_hex.len(), 32);

    // Verify GET /api/v1/assets lists the uploaded asset
    let list_resp = api_request(
        &router,
        Method::GET,
        "/api/v1/assets",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_val: serde_json::Value = response_json(list_resp).await;
    let listed = list_val["assets"].as_array().expect("array");
    assert!(
        listed.iter().any(|a| a["hash16"] == meta.hash16_hex),
        "uploaded asset must appear in GET /api/v1/assets"
    );

    // Verify the transcoded `.lvgl` asset persisted under `<data_dir>/assets/<hash16>.lvgl`
    // and survives a simulated Hub restart (`HubState::with_store` preloads it).
    assert!(
        store
            .assets_dir()
            .join(format!("{}.lvgl", meta.hash16_hex))
            .is_file(),
        "uploaded asset must be atomically persisted under <data_dir>/assets/"
    );
    let restarted_targets = Arc::new(TargetRegistry::new());
    restarted_targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let restarted_state = make_hub_state(restarted_targets, Some(Arc::clone(&store)));
    let restarted_router = build_router_with_port(restarted_state, Some(4170));
    let restarted_assets_resp = api_request(
        &restarted_router,
        Method::GET,
        "/api/v1/assets",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(restarted_assets_resp.status(), StatusCode::OK);
    let restarted_list: serde_json::Value = response_json(restarted_assets_resp).await;
    let restarted_assets = restarted_list["assets"].as_array().expect("array");
    assert!(
        restarted_assets
            .iter()
            .any(|a| a["hash16"] == meta.hash16_hex),
        "persisted uploaded asset must reload into HubAssetStore after restart"
    );

    // 2. Edit scene via PUT /api/v1/scene attaching `img_hash16` to btn_play_pause
    let mut edited = (*state.scene_snapshot()).clone();
    edited.tabs[0].widgets[0].img_hash16 = Some(meta.hash16_hex.clone());
    let put_resp = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&edited).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_resp.status(), StatusCode::OK);
    let updated_scene: SceneDocument = response_json(put_resp).await;
    assert_eq!(updated_scene.revision, 2);

    // Verify atomic persistence wrote rev 2 to disk
    let persisted = store.load_scene().expect("load").expect("persisted");
    assert_eq!(persisted.revision, 2);
    assert_eq!(
        persisted.tabs[0].widgets[0].img_hash16.as_deref(),
        Some(meta.hash16_hex.as_str())
    );

    // 3. On deck: AssetPutStart MUST arrive BEFORE SceneBegin!
    // Skip any initial system display-power / live-state WidgetPatch sent right after SceneApplied.
    let (start_seq, start) = loop {
        let start_env = deck.recv_envelope().await;
        let seq = start_env.seq;
        match start_env.payload {
            Payload::AssetPutStart(s) => break (seq, s),
            Payload::WidgetPatch(p) if p.base_rev == 1 => {}
            other => panic!("expected AssetPutStart before SceneBegin, got {other:?}"),
        }
    };
    assert_eq!(hex::encode(start.hash16), meta.hash16_hex);
    assert_eq!(start.total_len as usize, meta.byte_len);

    // Acknowledge start correlated to `start_seq` at offset 0 (do NOT grant extra bulk credits yet -> 3 left!)
    deck.send_payload_with_ack(
        Some(start_seq),
        Payload::AssetAck(AssetAck {
            hash16: start.hash16,
            next_offset: 0,
            ok: true,
            err: None,
        }),
    )
    .await;

    // Receive the first 3 chunks (exhausting Bulk credits to 0!) and send per-chunk AssetAcks
    let mut received_bytes = Vec::with_capacity(start.total_len as usize);
    for expected_idx in 0..3usize {
        let chunk_env = deck.recv_envelope().await;
        let chunk_seq = chunk_env.seq;
        match chunk_env.payload {
            Payload::AssetPutChunk(chunk) => {
                assert_eq!(chunk.hash16, start.hash16);
                assert_eq!(chunk.offset as usize, expected_idx * MAX_ASSET_CHUNK);
                assert!(chunk.data.len() <= MAX_ASSET_CHUNK);
                received_bytes.extend_from_slice(&chunk.data);
                deck.send_payload_with_ack(
                    Some(chunk_seq),
                    Payload::AssetAck(AssetAck {
                        hash16: start.hash16,
                        next_offset: received_bytes.len() as u32,
                        ok: true,
                        err: None,
                    }),
                )
                .await;
            }
            other => panic!("expected AssetPutChunk #{expected_idx}, got {other:?}"),
        }
    }

    // 4. Bulk credits are now 0 -> send a Control-lane Toast via POST /api/v1/toast and verify it
    //    preempts stalled Bulk immediately!
    let toast_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/toast",
        Some(
            serde_json::json!({
                "message": "Control preempts Bulk!",
                "duration_ms": 1500,
                "device_id": TEST_DEVICE_ID
            })
            .to_string(),
        ),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(toast_resp.status(), StatusCode::OK);

    match deck.recv_envelope().await.payload {
        Payload::Toast(t) => {
            assert_eq!(t.message, "Control preempts Bulk!");
            assert_eq!(t.duration_ms, 1500);
        }
        other => panic!("expected Control-lane Toast to preempt stalled Bulk, got {other:?}"),
    }

    // 5. Replenish Bulk credits and finish receiving remaining chunks (with per-chunk ACKs) + AssetPutCommit
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Bulk,
        credits: 16,
    }))
    .await;

    let commit_seq = loop {
        let env = deck.recv_envelope().await;
        let seq = env.seq;
        match env.payload {
            Payload::AssetPutChunk(chunk) => {
                assert_eq!(chunk.offset as usize, received_bytes.len());
                assert!(chunk.data.len() <= MAX_ASSET_CHUNK);
                received_bytes.extend_from_slice(&chunk.data);
                // Even the final chunk's ACK carries `next_offset == total_len`, but correlated to
                // chunk `seq` (!= `commit_seq`), so it MUST NOT prematurely complete the upload!
                deck.send_payload_with_ack(
                    Some(seq),
                    Payload::AssetAck(AssetAck {
                        hash16: start.hash16,
                        next_offset: received_bytes.len() as u32,
                        ok: true,
                        err: None,
                    }),
                )
                .await;
            }
            Payload::AssetPutCommit(commit) => {
                assert_eq!(commit.hash16, start.hash16);
                break seq;
            }
            other => panic!("unexpected frame during asset chunk stream: {other:?}"),
        }
    };

    assert_eq!(received_bytes.len(), meta.byte_len);
    let actual_sha: [u8; 32] = Sha256::digest(&received_bytes).into();
    assert_eq!(actual_sha, start.sha256_full);
    let header = parse_lvgl_header(&received_bytes).expect("valid LVGL v9.3 header");
    assert_eq!(header.w, 64);
    assert_eq!(header.h, 64);

    // Ack commit strictly correlated to `commit_seq` -> marks asset known in 32-entry LRU & unblocks Scene!
    deck.send_payload_with_ack(
        Some(commit_seq),
        Payload::AssetAck(AssetAck {
            hash16: start.hash16,
            next_offset: start.total_len,
            ok: true,
            err: None,
        }),
    )
    .await;

    // Receive SceneBegin(rev=2) .. SceneCommit(rev=2)
    let mut saw_scene_rev2 = false;
    loop {
        match deck.recv_envelope().await.payload {
            Payload::SceneBegin(b) => {
                assert_eq!(b.rev, 2);
                saw_scene_rev2 = true;
            }
            Payload::SceneChunk(_) => {}
            Payload::SceneCommit(c) => {
                assert_eq!(c.rev, 2);
                break;
            }
            other => panic!("expected SceneBegin/Chunk/Commit for rev 2, got {other:?}"),
        }
    }
    assert!(saw_scene_rev2);

    // 6a. Live scene edit via PUT /api/v1/scene (PushScene) preserves `known_assets` LRU -> NO AssetPutStart!
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Bulk,
        credits: 16,
    }))
    .await;
    let mut edited_v3 = (*state.scene_snapshot()).clone();
    edited_v3.tabs[0].widgets[0].label = "Play/Pause v3".to_owned();
    let put_v3 = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&edited_v3).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_v3.status(), StatusCode::OK);
    loop {
        match deck.recv_envelope().await.payload {
            Payload::SceneBegin(b) => assert_eq!(b.rev, 3),
            Payload::SceneChunk(_) => {}
            Payload::SceneCommit(c) => {
                assert_eq!(c.rev, 3);
                break;
            }
            other => panic!(
                "expected SceneBegin(3) without re-uploading known asset on PUT /scene, got {other:?}"
            ),
        }
    }

    // 6b. Explicit POST /scene/resync clears `known_assets` LRU so evicted device assets are
    //     re-probed with AssetPutStart (and device can fast-path ACK with next_offset = total_len)!
    let resync_resp = api_request(
        &router,
        Method::POST,
        &format!("/api/v1/devices/{TEST_DEVICE_ID}/scene/resync"),
        Some("{}".to_owned()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(resync_resp.status(), StatusCode::OK);

    let probe_env = deck.recv_envelope().await;
    let probe_start_seq = probe_env.seq;
    match probe_env.payload {
        Payload::AssetPutStart(s) => {
            assert_eq!(s.hash16, start.hash16);
            deck.send_payload_with_ack(
                Some(probe_start_seq),
                Payload::AssetAck(AssetAck {
                    hash16: s.hash16,
                    next_offset: s.total_len,
                    ok: true,
                    err: None,
                }),
            )
            .await;
        }
        other => panic!(
            "expected explicit ResyncScene to clear known_assets and re-probe AssetPutStart, got {other:?}"
        ),
    }
    let probe_commit_env = deck.recv_envelope().await;
    assert!(matches!(
        probe_commit_env.payload,
        Payload::AssetPutCommit(_)
    ));
    deck.send_payload_with_ack(
        Some(probe_commit_env.seq),
        Payload::AssetAck(AssetAck {
            hash16: start.hash16,
            next_offset: 0, // Firmware backward-compat commit ACK (0 || total_len correlated to commit_seq)
            ok: true,
            err: None,
        }),
    )
    .await;
    // Fast-path ACK any remaining re-probed icon assets until SceneBegin(3) arrives!
    loop {
        let env = deck.recv_envelope().await;
        let seq = env.seq;
        match env.payload {
            Payload::AssetPutStart(s) => {
                deck.send_payload_with_ack(
                    Some(seq),
                    Payload::AssetAck(AssetAck {
                        hash16: s.hash16,
                        next_offset: s.total_len,
                        ok: true,
                        err: None,
                    }),
                )
                .await;
                deck.send_payload(Payload::CreditGrant(CreditGrant {
                    lane: Lane::Bulk,
                    credits: 2,
                }))
                .await;
            }
            Payload::AssetPutCommit(c) => {
                deck.send_payload_with_ack(
                    Some(seq),
                    Payload::AssetAck(AssetAck {
                        hash16: c.hash16,
                        next_offset: 0,
                        ok: true,
                        err: None,
                    }),
                )
                .await;
            }
            Payload::SceneBegin(b) => {
                assert_eq!(b.rev, 3);
                break;
            }
            other => panic!("expected SceneBegin(3) after re-probe commits, got {other:?}"),
        }
    }

    cancel.cancel();
    let _ = session_task.await;
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_2_asset_ack_partial_resume_already_cached_fast_path_and_widget_patch_upload() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, None);

    // Pre-ingest two assets directly into HubState's asset store
    let meta_resume = state
        .assets()
        .ingest(
            &sample_svg("#22C55E"),
            &openplaten_hub::IngestAssetOptions {
                max_width: 48,
                max_height: 48,
                mime: Some("image/svg+xml".to_owned()),
                ..openplaten_hub::IngestAssetOptions::default()
            },
        )
        .expect("ingest asset 1");
    let hash_resume = openplaten_hub::parse_hash16_hex(&meta_resume.hash16_hex).expect("hash1");

    let meta_cached = state
        .assets()
        .ingest(
            &sample_svg("#EF4444"),
            &openplaten_hub::IngestAssetOptions {
                max_width: 48,
                max_height: 48,
                mime: Some("image/svg+xml".to_owned()),
                ..openplaten_hub::IngestAssetOptions::default()
            },
        )
        .expect("ingest asset 2");
    let hash_cached = openplaten_hub::parse_hash16_hex(&meta_cached.hash16_hex).expect("hash2");

    let (hub_stream, dev_stream) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    // Do NOT send SceneApplied yet: verify WidgetPatch is strictly gated on SceneApplied!
    let (_ack, committed_rev) = deck
        .authenticate_and_drain_scene_with_apply([0x22u8; 32], false)
        .await;

    let early_sent = state.broadcast_widget_patch(&[WidgetDelta {
        widget_id: "btn_play_pause".to_owned(),
        label: Some("MustBeGated".to_owned()),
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
    assert_eq!(early_sent, 1);

    // Send a Toast to prove the control loop processed the earlier WidgetPatch and suppressed it!
    state.broadcast_toast("GateCheck", 1000);
    match deck.recv_envelope().await.payload {
        Payload::Toast(t) => assert_eq!(t.message, "GateCheck"),
        other => panic!(
            "expected WidgetPatch before SceneApplied to be suppressed and Toast delivered, got {other:?}"
        ),
    }

    // Now acknowledge SceneApplied -> WidgetPatch frames flow cleanly!
    deck.send_payload(Payload::SceneApplied(SceneApplied {
        rev: committed_rev,
        ok: true,
        err: None,
    }))
    .await;
    wait_until(Duration::from_secs(1), || {
        state
            .active_applied_sessions()
            .iter()
            .any(|(_, rev)| *rev == Some(committed_rev))
    })
    .await;

    // 1. Broadcast a WidgetPatch referencing `hash_resume` -> Control patch + Bulk upload!
    let sent = state.broadcast_widget_patch(&[WidgetDelta {
        widget_id: "btn_play_pause".to_owned(),
        label: None,
        sublabel: None,
        bg_rgb: None,
        fg_rgb: None,
        value: None,
        sparkline_push: None,
        img_hash16: Some(hash_resume),
        active: None,
        visible: None,
        enabled: None,
    }]);
    assert_eq!(sent, 1);

    // Control-lane WidgetPatch arrives FIRST (preempting Bulk AssetPutStart)
    let mut saw_patch = false;
    let (start1_seq, start1) = loop {
        let env = deck.recv_envelope().await;
        let seq = env.seq;
        match env.payload {
            Payload::WidgetPatch(p) => {
                if p.deltas.iter().any(|d| d.widget_id == "__brightness")
                    || (p.deltas.iter().any(|d| d.widget_id == "clock_time")
                        && p.deltas.iter().all(|d| d.widget_id != "btn_play_pause"))
                {
                    continue;
                }
                assert_eq!(p.deltas[0].img_hash16, Some(hash_resume));
                saw_patch = true;
            }
            Payload::AssetPutStart(s) => break (seq, s),
            other => panic!("unexpected frame: {other:?}"),
        }
    };
    assert!(saw_patch);
    assert_eq!(start1.hash16, hash_resume);

    // Respond with PARTIAL resume offset = 2048 correlated to `start1_seq` -> Hub resumes at 2048!
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Bulk,
        credits: 24,
    }))
    .await;
    deck.send_payload_with_ack(
        Some(start1_seq),
        Payload::AssetAck(AssetAck {
            hash16: hash_resume,
            next_offset: 2048,
            ok: true,
            err: None,
        }),
    )
    .await;

    let first_chunk_env = deck.recv_envelope().await;
    let first_chunk = match first_chunk_env.payload {
        Payload::AssetPutChunk(c) => c,
        other => panic!("expected resumed AssetPutChunk at offset 2048, got {other:?}"),
    };
    assert_eq!(first_chunk.offset, 2048);

    // Drain chunks until AssetPutCommit, sending per-chunk AssetAcks (including final chunk
    // ACK with `next_offset == total_len` correlated to final chunk seq!), then FAIL commit!
    let mut last_chunk_seq = first_chunk_env.seq;
    let mut end_offset = first_chunk.offset + first_chunk.data.len() as u32;
    let commit1_seq = loop {
        let env = deck.recv_envelope().await;
        let seq = env.seq;
        match env.payload {
            Payload::AssetPutChunk(c) => {
                last_chunk_seq = seq;
                end_offset = c.offset + c.data.len() as u32;
            }
            Payload::AssetPutCommit(c) => {
                assert_eq!(c.hash16, hash_resume);
                break seq;
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    };
    // Final chunk's ACK (`next_offset == total_len`, correlated to `last_chunk_seq`, NOT `commit1_seq`)
    // MUST NOT spoof commit success!
    deck.send_payload_with_ack(
        Some(last_chunk_seq),
        Payload::AssetAck(AssetAck {
            hash16: hash_resume,
            next_offset: end_offset,
            ok: true,
            err: None,
        }),
    )
    .await;
    // Now send actual commit failure (`ok: false`, correlated to `commit1_seq`) -> must NOT mark known!
    deck.send_payload_with_ack(
        Some(commit1_seq),
        Payload::AssetAck(AssetAck {
            hash16: hash_resume,
            next_offset: 0,
            ok: false,
            err: Some("digest_mismatch".to_owned()),
        }),
    )
    .await;

    // 1b. Re-triggering `hash_resume` MUST re-upload (proving failed commit did NOT mark it known);
    //     reply with a spoofed OOB `next_offset > total_len` -> Hub aborts cleanly!
    state.broadcast_widget_patch(&[WidgetDelta {
        widget_id: "btn_play_pause".to_owned(),
        label: None,
        sublabel: None,
        bg_rgb: None,
        fg_rgb: None,
        value: None,
        sparkline_push: None,
        img_hash16: Some(hash_resume),
        active: None,
        visible: None,
        enabled: None,
    }]);
    let (retry_seq, retry_start) = loop {
        let env = deck.recv_envelope().await;
        let seq = env.seq;
        match env.payload {
            Payload::WidgetPatch(_) => {}
            Payload::AssetPutStart(s) => break (seq, s),
            other => panic!("expected re-upload AssetPutStart after failed commit, got {other:?}"),
        }
    };
    assert_eq!(retry_start.hash16, hash_resume);
    // Spoofed OOB next_offset (`total_len + 1`) -> must abort cleanly without stalling next asset!
    deck.send_payload_with_ack(
        Some(retry_seq),
        Payload::AssetAck(AssetAck {
            hash16: hash_resume,
            next_offset: retry_start.total_len + 1,
            ok: true,
            err: None,
        }),
    )
    .await;

    // 2. Broadcast a WidgetPatch referencing `hash_cached`; device replies with `next_offset == total_len`
    //    (already cached!) correlated to `start2_seq` -> Hub sends ZERO chunks and jumps to AssetPutCommit!
    state.broadcast_widget_patch(&[WidgetDelta {
        widget_id: "btn_next".to_owned(),
        label: None,
        sublabel: None,
        bg_rgb: None,
        fg_rgb: None,
        value: None,
        sparkline_push: None,
        img_hash16: Some(hash_cached),
        active: None,
        visible: None,
        enabled: None,
    }]);

    let (start2_seq, start2) = loop {
        let env = deck.recv_envelope().await;
        let seq = env.seq;
        match env.payload {
            Payload::WidgetPatch(_) => {}
            Payload::AssetPutStart(s) => break (seq, s),
            other => panic!("unexpected frame: {other:?}"),
        }
    };
    assert_eq!(start2.hash16, hash_cached);

    deck.send_payload_with_ack(
        Some(start2_seq),
        Payload::AssetAck(AssetAck {
            hash16: hash_cached,
            next_offset: start2.total_len,
            ok: true,
            err: None,
        }),
    )
    .await;

    let commit2_env = deck.recv_envelope().await;
    match commit2_env.payload {
        Payload::AssetPutCommit(c) => assert_eq!(c.hash16, hash_cached),
        other => panic!("expected immediate AssetPutCommit without chunks, got {other:?}"),
    }
    deck.send_payload_with_ack(
        Some(commit2_env.seq),
        Payload::AssetAck(AssetAck {
            hash16: hash_cached,
            next_offset: start2.total_len,
            ok: true,
            err: None,
        }),
    )
    .await;

    cancel.cancel();
    let _ = session_task.await;
}

#[tokio::test]
async fn test_3_live_api_security_scene_validation_body_limits_toast_and_pairing_endpoint() {
    let dir = std::env::temp_dir().join(format!("openplaten-hub-api-sec-{}", Uuid::new_v4()));
    let store = Arc::new(HubStore::new(dir.clone()).expect("store"));
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, Some(Arc::clone(&store)));

    // Configure public TLS pairing info
    let tls_id = HubTlsIdentity::generate_ephemeral("openplaten-hub-e2e", &[]).expect("gen tls");
    let expected_fp = hex::encode(tls_id.fingerprint_sha256());
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(4171),
        cert_sha256_hex: Some(expected_fp.clone()),
        cert_pem: Some(tls_id.cert_pem().to_owned()),
        suggested_wss_urls: vec!["wss://192.168.0.121:4171/ws/deck".to_owned()],
    });

    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Security middleware checks on ALL new routes: missing auth -> 401, evil Host -> 403, non-JSON -> 415
    for (method, path) in [
        (Method::GET, "/api/v1/scene"),
        (Method::GET, "/api/v1/assets"),
        (Method::GET, "/api/v1/hub/pairing"),
        (Method::POST, "/api/v1/toast"),
        (Method::POST, "/api/v1/assets"),
        (Method::PUT, "/api/v1/scene"),
    ] {
        let unauth = api_request(
            &router,
            method.clone(),
            path,
            None,
            None,
            "127.0.0.1:4170",
            None,
        )
        .await;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{method} {path}");

        let bad_host = api_request(
            &router,
            method.clone(),
            path,
            None,
            Some(TEST_API_TOKEN),
            "evil.example.com",
            Some("application/json"),
        )
        .await;
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }

    let form_csrf = api_request(
        &router,
        Method::POST,
        "/api/v1/assets",
        Some("data_base64=abc".to_owned()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(form_csrf.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 2. GET /api/v1/hub/pairing returns public TLS cert + fingerprint and NEVER leaks PSK or API token
    let pairing_resp = api_request(
        &router,
        Method::GET,
        "/api/v1/hub/pairing",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(pairing_resp.status(), StatusCode::OK);
    let pairing_bytes = axum::body::to_bytes(pairing_resp.into_body(), 64 * 1024)
        .await
        .expect("read");
    let pairing_str = std::str::from_utf8(&pairing_bytes).expect("utf8");
    assert!(!pairing_str.contains(TEST_API_TOKEN));
    assert!(!pairing_str.contains(std::str::from_utf8(TEST_DEVICE_PSK).unwrap()));
    assert!(!pairing_str.contains(std::str::from_utf8(TEST_AGENT_PSK).unwrap()));
    let pairing: HubPairingInfo = serde_json::from_str(pairing_str).expect("parse pairing");
    assert_eq!(pairing.wss_port, Some(4171));
    assert_eq!(
        pairing.cert_sha256_hex.as_deref(),
        Some(expected_fp.as_str())
    );
    assert!(
        pairing
            .cert_pem
            .as_deref()
            .unwrap_or("")
            .contains("BEGIN CERTIFICATE")
    );

    // 3. PUT /api/v1/scene validation: >8 tabs, >24 widgets, bad coords, bad img_hash16, >16 KiB CBOR
    let mut too_many_tabs = default_phase1b_scene();
    too_many_tabs.tabs = (0..9)
        .map(|i| TabDef {
            id: format!("tab_{i}"),
            title: format!("Tab {i}"),
            scope: TabScope::Global,
            target_id: None,
            cols: 4,
            rows: 3,
            widgets: Vec::new(),
        })
        .collect();
    too_many_tabs.active_tab = "tab_0".to_owned();
    let r = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&too_many_tabs).unwrap()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let mut bad_hash_scene = default_phase1b_scene();
    bad_hash_scene.tabs[0].widgets[0].img_hash16 = Some("not-32-hex".to_owned());
    let r = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&bad_hash_scene).unwrap()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let mut bad_grid_scene = default_phase1b_scene();
    bad_grid_scene.tabs[0].widgets[0].col = 99;
    let r = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&bad_grid_scene).unwrap()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Embedded NUL byte in widget label must be rejected with 400 Bad Request
    let mut nul_scene = default_phase1b_scene();
    nul_scene.tabs[0].widgets[0].label = "Play\0Hidden".to_owned();
    let r = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&nul_scene).unwrap()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Too many widgets in a tab (> 24)
    let mut too_many_widgets = default_phase1b_scene();
    too_many_widgets.tabs[0].cols = 8;
    too_many_widgets.tabs[0].rows = 4;
    too_many_widgets.tabs[0].widgets = (0..25u8)
        .map(|i| WidgetDef {
            id: format!("w_{i}"),
            kind: WidgetKind::Button,
            label: "B".to_owned(),
            sublabel: None,
            row: i / 8,
            col: i % 8,
            row_span: 1,
            col_span: 1,
            bg_rgb: None,
            fg_rgb: None,
            min_value: None,
            max_value: None,
            value: None,
            long_press_ms: None,
            img_hash16: None,
            icon: None,
            active_icon: None,
            active_label: None,
            active_bg_rgb: None,
            active_fg_rgb: None,
            radius_px: None,
            border_px: None,
            border_rgb: None,
            bind: None,
            nodes: Vec::new(),
            template_id: None,
            template_revision: None,
            template_node_ids: std::collections::BTreeMap::new(),
        })
        .collect();
    let r = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&too_many_widgets).unwrap()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Revision MUST still be 1 after all invalid PUTs!
    let get_scene = api_request(
        &router,
        Method::GET,
        "/api/v1/scene",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(get_scene.status(), StatusCode::OK);
    let cur_scene: SceneDocument = response_json(get_scene).await;
    assert_eq!(cur_scene.revision, 1);

    // 4. Dedicated body limits: /api/v1/toast rejects > 64 KiB (413); /api/v1/assets accepts > 64 KiB
    //    and rejects > 2 MiB (413)!
    let big_toast = serde_json::json!({
        "message": "A".repeat(MAX_API_BODY_BYTES + 1024),
        "duration_ms": 2000
    })
    .to_string();
    let r_big_toast = api_request(
        &router,
        Method::POST,
        "/api/v1/toast",
        Some(big_toast),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r_big_toast.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Build an SVG padded with XML comment to ~75 KiB raw (~100 KiB base64 JSON > 64 KiB standard cap!)
    let mut large_svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><!--{}--><rect width="32" height="32" fill="#0EA5E9"/></svg>"##,
        "x".repeat(75_000)
    )
    .into_bytes();
    let large_svg_body = serde_json::json!({
        "data_base64": base64::engine::general_purpose::STANDARD.encode(&large_svg),
        "max_width": 32,
        "max_height": 32,
        "mime": "image/svg+xml"
    })
    .to_string();
    assert!(large_svg_body.len() > MAX_API_BODY_BYTES);
    let r_large_asset = api_request(
        &router,
        Method::POST,
        "/api/v1/assets",
        Some(large_svg_body),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r_large_asset.status(), StatusCode::OK);
    large_svg.clear();

    // > 512 KiB transcoded output (500x500 RGB565A8 = 750,012 bytes) MUST be rejected with 400!
    let huge_svg_dimensions =
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="500" height="500"><rect width="500" height="500" fill="#2563EB"/><circle cx="250" cy="250" r="100" fill="#ffffff" fill-opacity="0.5"/></svg>"##;
    let oversized_transcode_body = serde_json::json!({
        "data_base64": base64::engine::general_purpose::STANDARD.encode(huge_svg_dimensions),
        "max_width": 500,
        "max_height": 500,
        "mime": "image/svg+xml"
    })
    .to_string();
    let r_oversized_transcode = api_request(
        &router,
        Method::POST,
        "/api/v1/assets",
        Some(oversized_transcode_body),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r_oversized_transcode.status(), StatusCode::BAD_REQUEST);

    // > 2 MiB JSON on /api/v1/assets MUST fail with 413 Payload Too Large!
    let huge_asset_body = format!(
        r#"{{"data_base64":"{}","mime":"image/png"}}"#,
        "A".repeat(MAX_ASSET_API_BODY_BYTES + 1024)
    );
    let r_huge_asset = api_request(
        &router,
        Method::POST,
        "/api/v1/assets",
        Some(huge_asset_body),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r_huge_asset.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 5. Targeted toast to offline device returns 404
    let r_offline_toast = api_request(
        &router,
        Method::POST,
        "/api/v1/toast",
        Some(
            serde_json::json!({
                "message": "Hello",
                "duration_ms": 2000,
                "device_id": "offline-deck"
            })
            .to_string(),
        ),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(r_offline_toast.status(), StatusCode::NOT_FOUND);

    // 6. Strict POST /api/v1/toast validation: control chars, > 128B, invalid duration_ms -> 400
    for bad_toast in [
        serde_json::json!({ "message": "   ", "duration_ms": 2000 }),
        serde_json::json!({ "message": "a".repeat(129), "duration_ms": 2000 }),
        serde_json::json!({ "message": "line1\nline2", "duration_ms": 2000 }),
        serde_json::json!({ "message": "bad\u{0000}nul", "duration_ms": 2000 }),
        serde_json::json!({ "message": "esc\u{001b}seq", "duration_ms": 2000 }),
        serde_json::json!({ "message": "Zero dur", "duration_ms": 0 }),
        serde_json::json!({ "message": "Too short", "duration_ms": 100 }),
        serde_json::json!({ "message": "Too long", "duration_ms": 10_001 }),
    ] {
        let resp = api_request(
            &router,
            Method::POST,
            "/api/v1/toast",
            Some(bad_toast.to_string()),
            Some(TEST_API_TOKEN),
            "127.0.0.1:4170",
            Some("application/json"),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "bad toast: {bad_toast}"
        );
    }

    // 7. WidgetKind::MediaCard (4 / "media_card") roundtrips via PUT/GET /api/v1/scene & wire CBOR!
    let mut media_scene = default_phase1b_scene();
    media_scene.tabs[0].widgets[0].kind = WidgetKind::MediaCard;
    media_scene.tabs[0].widgets[0].nodes.clear();
    media_scene.tabs[0].widgets[0].template_id = None;
    let put_media = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&media_scene).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_media.status(), StatusCode::OK);
    let media_doc: SceneDocument = response_json(put_media).await;
    assert_eq!(media_doc.tabs[0].widgets[0].kind, WidgetKind::MediaCard);
    let (wire_cbor, _) =
        openplaten_hub::encode_scene_cbor(&media_doc).expect("encode media_card wire");
    let wire_decoded =
        openplaten_hub::decode_wire_scene_cbor(&wire_cbor).expect("decode media_card wire");
    assert_eq!(wire_decoded.tabs[0].widgets[0].kind, WidgetKind::MediaCard);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_4_bidirectional_master_volume_sync_change_only_and_drag_suppression() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, None);

    let (hub_stream, dev_stream) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x44u8; 32]).await;

    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.clone(),
    );

    // 1. Initial tick emits CPU/RAM/clock patch + initial master volume (500 = "50%") & mute (false)
    //    strictly for widgets actually present in the active scene (`slider_master` & `vol_pct`, NOT absent `vol_master`).
    let mut saw_initial_vol = false;
    let mut saw_initial_vol_pct = false;
    let mut saw_initial_mute = false;
    for _ in 0..8 {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            for d in &p.deltas {
                assert_ne!(
                    d.widget_id, "vol_master",
                    "absent vol_master must not be emitted when only slider_master exists"
                );
                if d.widget_id == "slider_master" {
                    assert_eq!(d.value, Some(500));
                    assert_eq!(d.sublabel.as_deref(), Some("50%"));
                    saw_initial_vol = true;
                }
                if d.widget_id == "vol_pct" {
                    assert_eq!(d.label.as_deref(), Some("50%"));
                    saw_initial_vol_pct = true;
                }
                if d.widget_id == "btn_mute" {
                    assert_eq!(d.active, Some(false));
                    saw_initial_mute = true;
                }
            }
            if saw_initial_vol && saw_initial_vol_pct && saw_initial_mute {
                break;
            }
        }
    }
    assert!(saw_initial_vol && saw_initial_vol_pct && saw_initial_mute);

    // 2. Next tick with NO volume/mute change must NOT emit slider_master, vol_pct, or btn_mute again!
    let next_patch = loop {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            break p;
        }
    };
    assert!(
        next_patch.deltas.iter().all(|d| matches!(
            d.widget_id.as_str(),
            "bar_cpu" | "lbl_cpu" | "bar_ram" | "lbl_ram" | "clock_time" | "clock_date"
        )),
        "unchanged volume/mute must not emit redundant deltas: {:?}",
        next_patch.deltas
    );

    // 3. OS volume changes to 750 (75%) and muted = true -> change-only patch emitted!
    local.executor().backend().set_master_volume(750, true);
    let mut saw_vol_750 = false;
    let mut saw_vol_pct_75 = false;
    let mut saw_mute_true = false;
    for _ in 0..10 {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            for d in &p.deltas {
                if d.widget_id == "slider_master" && d.value == Some(750) {
                    assert_eq!(d.sublabel.as_deref(), Some("75%"));
                    saw_vol_750 = true;
                }
                if d.widget_id == "vol_pct" && d.label.as_deref() == Some("75%") {
                    saw_vol_pct_75 = true;
                }
                if d.widget_id == "btn_mute" && d.active == Some(true) {
                    saw_mute_true = true;
                }
            }
            if saw_vol_750 && saw_vol_pct_75 && saw_mute_true {
                break;
            }
        }
    }
    assert!(saw_vol_750 && saw_vol_pct_75 && saw_mute_true);

    // 4. User drags slider -> within drag suppression window, even if OS reverts back to the
    //    PRE-drag level (750), telemetry skips patching during the window while still syncing
    //    `btn_mute`, AND reconciles back to 750 once the suppression window expires!
    deck.send_payload(Payload::InputEvent(InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "slider_master".to_owned(),
        kind: InputKind::SliderMove,
        value: Some(300),
    }))
    .await;
    // Replenish control credits so deck keeps receiving patches cleanly
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Control,
        credits: 32,
    }))
    .await;

    // Wait briefly for SliderMove to register drag timestamp, then revert OS volume back to 750
    // (same as pre-drag value!) and toggle mute = false.
    wait_until(Duration::from_secs(1), || {
        state.master_volume_recently_dragged(Duration::from_millis(600))
    })
    .await;
    local.executor().backend().set_master_volume(750, false);

    // Observe patches for ~250ms (still inside 600ms suppression window)
    let mut saw_mute_false = false;
    let mut saw_premature_vol_750 = false;
    let check_until = tokio::time::Instant::now() + Duration::from_millis(250);
    while tokio::time::Instant::now() < check_until {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(80), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            if let Payload::WidgetPatch(p) = env.payload {
                for d in &p.deltas {
                    if d.widget_id == "btn_mute" && d.active == Some(false) {
                        saw_mute_false = true;
                    }
                    if (d.widget_id == "vol_master" || d.widget_id == "slider_master")
                        && d.value == Some(750)
                    {
                        saw_premature_vol_750 = true;
                    }
                }
            }
        }
    }
    assert!(
        saw_mute_false,
        "btn_mute must still sync during slider drag suppression"
    );
    assert!(
        !saw_premature_vol_750,
        "slider_master must NOT fight user's finger within drag suppression window"
    );

    // 5. After suppression window expires, telemetry MUST reconcile slider back to 750
    //    even though OS volume matched the pre-drag cached value!
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Control,
        credits: 64,
    }))
    .await;
    let mut saw_reconciled_750 = false;
    let reconcile_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < reconcile_deadline {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(200), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            if let Payload::WidgetPatch(p) = env.payload
                && p.deltas
                    .iter()
                    .any(|d| d.widget_id == "slider_master" && d.value == Some(750))
            {
                saw_reconciled_750 = true;
                break;
            }
        }
    }
    assert!(
        saw_reconciled_750,
        "slider_master must reconcile reverted drag back to 750 after drag window expires"
    );

    // 6. Fast reconnect (superseding session_id while active_device_count stays 1!) MUST trigger
    //    immediate volume & mute sync to the new session!
    let (hub_stream2, dev_stream2) = tokio::io::duplex(32 * 1024);
    let session_task2 = tokio::spawn(run_deck_session(
        hub_stream2,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck2 = MockDeck::new(dev_stream2);
    deck2.authenticate_and_drain_scene([0x45u8; 32]).await;

    let mut saw_reconnect_vol = false;
    let mut saw_reconnect_mute = false;
    for _ in 0..10 {
        if let Payload::WidgetPatch(p) = deck2.recv_envelope().await.payload {
            for d in &p.deltas {
                if d.widget_id == "slider_master" && d.value == Some(750) {
                    saw_reconnect_vol = true;
                }
                if d.widget_id == "btn_mute" && d.active == Some(false) {
                    saw_reconnect_mute = true;
                }
            }
            if saw_reconnect_vol && saw_reconnect_mute {
                break;
            }
        }
    }
    assert!(
        saw_reconnect_vol && saw_reconnect_mute,
        "fast-reconnected deck session must immediately receive current master volume and mute"
    );

    cancel.cancel();
    let _ = telemetry_task.await;
    let _ = session_task.await;
    let _ = session_task2.await;
}

#[tokio::test]
async fn test_5_standalone_openplaten_agent_client_and_hub_wss_loopback_e2e_with_reconnect_and_pinning()
 {
    let targets = Arc::new(TargetRegistry::new());
    let state = make_hub_state(Arc::clone(&targets), None);

    let tls_identity = Arc::new(
        HubTlsIdentity::generate_ephemeral("openplaten-hub-e2e", &[])
            .expect("gen ECDSA P-256 cert"),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind wss port");
    let wss_addr = listener.local_addr().expect("local_addr");

    let hub_cancel = CancellationToken::new();
    let hub_id = Arc::clone(&tls_identity);
    let hub_state = Arc::clone(&state);
    let hub_cancel_clone = hub_cancel.clone();
    let hub_task = tokio::spawn(async move {
        serve_wss_hub_listener(listener, &hub_id, hub_state, hub_cancel_clone)
            .await
            .expect("hub wss server");
    });

    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    policy.grant(Capability::ArbitraryKeyboard);
    let mock_backend = MockOsBackend::new(TargetOs::Windows);
    mock_backend.set_master_volume(620, true);
    let executor = AgentExecutor::new(mock_backend, policy);

    let token_hex = hex::encode(TEST_AGENT_PSK);
    let good_pin = hex::encode(tls_identity.fingerprint_sha256());

    // 1. Mismatched SHA-256 pin MUST be rejected at TLS layer (NO insecure bypass!)
    let mut bad_fp = tls_identity.fingerprint_sha256();
    bad_fp[0] ^= 0xFF;
    let bad_cfg = AgentClientConfig::from_raw(
        &format!("wss://{wss_addr}/ws/agent"),
        TEST_AGENT_ID,
        &token_hex,
        &hex::encode(bad_fp),
    )
    .expect("valid bad_cfg");
    let err = connect_and_run_once(&bad_cfg, executor.clone(), CancellationToken::new())
        .await
        .expect_err("wrong TLS pin must fail");
    assert!(
        matches!(err, ClientError::Tls(_)),
        "expected ClientError::Tls, got {err:?}"
    );

    // 2. Connect using standalone `openplaten-agent::client::run_with_reconnect_backoff` with pinned cert
    //    and default path normalization (`wss://127.0.0.1:<port>` -> `/ws/agent`)!
    let mut good_cfg = AgentClientConfig::from_raw(
        &format!("wss://{wss_addr}"),
        TEST_AGENT_ID,
        &token_hex,
        &good_pin,
    )
    .expect("valid good_cfg");
    good_cfg.initial_backoff = Duration::from_millis(50);
    good_cfg.max_backoff = Duration::from_millis(200);

    let agent_cancel = CancellationToken::new();
    let agent_task = tokio::spawn(run_with_reconnect_backoff(
        good_cfg.clone(),
        executor.clone(),
        agent_cancel.clone(),
    ));

    // Wait for remote agent to authenticate and register in Hub TargetRegistry
    wait_until(Duration::from_secs(3), || {
        targets.target_count() == 1 && targets.active_target_id().as_deref() == Some(TEST_AGENT_ID)
    })
    .await;

    // 3. Dispatch Media, GetMasterVolume, and KeyHold RPCs from Hub -> standalone openplaten-agent!
    let ctx = targets
        .resolve_action_context("deck-1", 1, Some(TEST_AGENT_ID), None)
        .expect("resolve remote target");

    targets
        .dispatch(&ctx, AgentCommand::Media(MediaCmd::PlayPause))
        .await
        .expect("remote PlayPause");
    assert!(
        executor
            .backend()
            .events()
            .contains(&MockEvent::Media(MediaCmd::PlayPause))
    );

    let vol_resp = targets
        .dispatch(&ctx, AgentCommand::GetMasterVolume)
        .await
        .expect("remote GetMasterVolume");
    assert_eq!(
        vol_resp,
        AgentResponse::Volume(VolumeState {
            level_0_to_1000: Some(620),
            muted: Some(true),
        })
    );

    let lease_id = Uuid::new_v4();
    targets
        .dispatch(
            &ctx,
            AgentCommand::KeyHold {
                lease_id,
                keys: vec![KeyCode::Physical(PhysicalKey::F13)],
                mods: vec![],
                ttl_ms: Some(10_000),
            },
        )
        .await
        .expect("remote KeyHold");
    assert!(
        executor
            .backend()
            .currently_pressed_keys()
            .contains(&KeyCode::Physical(PhysicalKey::F13))
    );

    // 4. Cancel agent while key is held -> stuck-key safety releases F13 immediately!
    agent_cancel.cancel();
    let _ = agent_task.await;
    assert!(
        executor.backend().currently_pressed_keys().is_empty(),
        "stuck-key safety must release all held keys on disconnect"
    );

    // Wait for Hub to observe disconnect and unregister remote target
    wait_until(Duration::from_secs(3), || targets.target_count() == 0).await;

    // 5. Reconnect backoff test: restart Hub on the SAME port after agent begins backing off
    hub_cancel.cancel();
    let _ = hub_task.await;

    let reconnect_cancel = CancellationToken::new();
    let reconnect_task = tokio::spawn(run_with_reconnect_backoff(
        good_cfg,
        executor.clone(),
        reconnect_cancel.clone(),
    ));

    // Let agent fail at least one attempt against closed port and enter backoff
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Bring Hub back up on the same address & TLS identity
    let listener2 = TcpListener::bind(wss_addr).await.expect("rebind wss port");
    let restarted_cancel = CancellationToken::new();
    let restarted_id = Arc::clone(&tls_identity);
    let restarted_state = Arc::clone(&state);
    let restarted_cancel_task = restarted_cancel.clone();
    let hub_task2 = tokio::spawn(async move {
        serve_wss_hub_listener(
            listener2,
            &restarted_id,
            restarted_state,
            restarted_cancel_task,
        )
        .await
        .expect("hub wss server restart");
    });

    // Agent reconnects automatically via exponential backoff!
    wait_until(Duration::from_secs(3), || targets.target_count() == 1).await;

    reconnect_cancel.cancel();
    restarted_cancel.cancel();
    let _ = reconnect_task.await;
    let _ = hub_task2.await;
}

#[tokio::test]
async fn test_6_smtc_now_playing_transcodes_album_art_uploads_asset_and_resets_when_stopped() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, None);

    // Valid 1x1 red PNG thumbnail (simulating SMTC album art bytes).
    let png_thumb = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
        .expect("valid base64 png");
    local
        .executor()
        .backend()
        .set_now_playing(Some(openplaten_agent::NowPlayingInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            album: "Hurry Up, We're Dreaming".to_owned(),
            is_playing: true,
            thumbnail_bytes: Some(png_thumb),
            position_ms: None,
            duration_ms: None,
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }));

    let (hub_stream, dev_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x66u8; 32]).await;

    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.clone(),
    );

    // 1. Verify composite media_player sub-nodes receive title, artist, progress, active=true,
    //    and a 96x96 Rgb565 img_hash16, btn_play_pause receives active=true, AND AssetPutStart uploads the transcoded art!
    let mut art_hash16: Option<[u8; 16]> = None;
    let mut saw_title = false;
    let mut saw_artist = false;
    let mut saw_prog = false;
    let mut saw_play_active = false;
    let mut saw_asset_put_start = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(200), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            match env.payload {
                Payload::WidgetPatch(p) => {
                    for d in &p.deltas {
                        if d.widget_id == "media_title"
                            && d.label.as_deref() == Some("Midnight City")
                        {
                            saw_title = true;
                        }
                        if d.widget_id == "media_artist" && d.label.as_deref() == Some("M83") {
                            saw_artist = true;
                        }
                        if d.widget_id == "media_art" && d.img_hash16.is_some() {
                            art_hash16 = d.img_hash16;
                        }
                        if d.widget_id == "media_prog"
                            && d.value == Some(1000)
                            && d.active == Some(true)
                        {
                            saw_prog = true;
                        }
                        if d.widget_id == "btn_play_pause" && d.active == Some(true) {
                            saw_play_active = true;
                        }
                    }
                }
                Payload::AssetPutStart(start) => {
                    if start.width == 96 && start.height == 96 {
                        assert_eq!(start.fmt, openplaten_protocol::AssetFormat::Rgb565);
                        assert_eq!(start.target, openplaten_protocol::AssetTarget::Psram);
                        saw_asset_put_start = true;
                    }
                    // Acknowledge as already cached so Bulk lane stays clear (handles both album art and pause icon).
                    deck.send_payload_with_ack(
                        Some(env.seq),
                        Payload::AssetAck(AssetAck {
                            hash16: start.hash16,
                            next_offset: start.total_len,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                    deck.send_payload(Payload::CreditGrant(CreditGrant {
                        lane: Lane::Bulk,
                        credits: 2,
                    }))
                    .await;
                }
                Payload::AssetPutCommit(commit) => {
                    deck.send_payload_with_ack(
                        Some(env.seq),
                        Payload::AssetAck(AssetAck {
                            hash16: commit.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                }
                _ => {}
            }
            if art_hash16.is_some()
                && saw_title
                && saw_artist
                && saw_prog
                && saw_play_active
                && saw_asset_put_start
            {
                break;
            }
        }
    }
    let hash16 = art_hash16.expect("expected media_art WidgetPatch with img_hash16");
    assert!(saw_title, "expected media_title patch");
    assert!(saw_artist, "expected media_artist patch");
    assert!(saw_prog, "expected media_prog patch");
    assert!(saw_play_active, "expected btn_play_pause active=true");
    assert!(
        saw_asset_put_start,
        "expected AssetPutStart for SMTC album art"
    );
    let cached = state
        .assets()
        .get_by_hash16(&hash16)
        .expect("transcoded album art cached in HubAssetStore");
    assert_eq!(cached.width, 96);
    assert_eq!(cached.height, 96);

    // 2. Switching to a track WITHOUT thumbnail restores the fallback `eighth-notes` icon on `media_art`!
    let expected_fallback_art = state
        .resolve_icon_sync("eighth-notes", 0x0064_748B, 40, 20)
        .expect("resolve fallback music icon");
    let expected_play_icon = state
        .resolve_icon_sync("play", 0x00F8_FAFC, 26, 20)
        .expect("resolve play icon");
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Control,
        credits: 32,
    }))
    .await;
    local
        .executor()
        .backend()
        .set_now_playing(Some(openplaten_agent::NowPlayingInfo {
            title: "Podcast Episode 42".to_owned(),
            artist: "Tech Talk".to_owned(),
            album: String::new(),
            is_playing: true,
            thumbnail_bytes: None,
            position_ms: None,
            duration_ms: None,
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }));

    let mut saw_no_art_fallback = false;
    let clear_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < clear_deadline {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(200), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            if let Payload::WidgetPatch(p) = env.payload
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_title" && d.label.as_deref() == Some("Podcast Episode 42")
                })
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_art" && d.img_hash16 == Some(expected_fallback_art)
                })
            {
                saw_no_art_fallback = true;
                break;
            }
        }
    }
    assert!(
        saw_no_art_fallback,
        "expected media_art to restore fallback Lucide music icon on artless track"
    );

    // 3. When playback stops (NowPlaying -> None), composite media_player resets back to
    //    Nothing Playing, restores fallback music icon on media_art, and swaps btn_play_pause to `play`!
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Control,
        credits: 32,
    }))
    .await;
    local.executor().backend().set_now_playing(None);

    let mut saw_reset = false;
    let reset_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < reset_deadline {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(200), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            if let Payload::WidgetPatch(p) = env.payload
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_title" && d.label.as_deref() == Some("Nothing Playing")
                })
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_art" && d.img_hash16 == Some(expected_fallback_art)
                })
                && p.deltas.iter().any(|d| {
                    d.widget_id == "btn_play_pause"
                        && d.active == Some(false)
                        && d.img_hash16 == Some(expected_play_icon)
                })
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_prog" && d.value == Some(0) && d.active == Some(false)
                })
            {
                saw_reset = true;
                break;
            }
        }
    }
    assert!(
        saw_reset,
        "expected composite media_player reset + fallback music & play icon patches when SMTC reports None"
    );

    cancel.cancel();
    let _ = telemetry_task.await;
    let _ = session_task.await;
}

#[tokio::test]
async fn test_7_remote_wss_agent_transfers_large_base64_now_playing_thumbnail_without_disconnect() {
    let targets = Arc::new(TargetRegistry::new());
    let state = make_hub_state(Arc::clone(&targets), None);

    let tls_identity = Arc::new(
        HubTlsIdentity::generate_ephemeral("openplaten-hub-e2e", &[])
            .expect("gen ECDSA P-256 cert"),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind wss port");
    let wss_addr = listener.local_addr().expect("local addr");

    let hub_cancel = CancellationToken::new();
    let hub_id = Arc::clone(&tls_identity);
    let hub_state = Arc::clone(&state);
    let hub_cancel_task = hub_cancel.clone();
    let hub_task = tokio::spawn(async move {
        serve_wss_hub_listener(listener, &hub_id, hub_state, hub_cancel_task)
            .await
            .expect("hub wss server");
    });

    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    let backend = MockOsBackend::new(TargetOs::Windows);
    // 256 KiB thumbnail -> ~342 KiB base64 JSON, cleanly within 768 KiB MAX_AGENT_WS_MESSAGE!
    let large_thumb: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    backend.set_now_playing(Some(openplaten_agent::NowPlayingInfo {
        title: "Large Cover Track".to_owned(),
        artist: "Remote Artist".to_owned(),
        album: "Hi-Res Album".to_owned(),
        is_playing: true,
        thumbnail_bytes: Some(large_thumb.clone()),
        position_ms: None,
        duration_ms: None,
        source_id: None,
        source_app: None,
        sessions: Vec::new(),
        selected_source_id: None,
    }));
    let executor = AgentExecutor::new(backend, policy);

    let client_cfg = AgentClientConfig::from_raw(
        &format!("wss://{wss_addr}/ws/agent"),
        TEST_AGENT_ID,
        &hex::encode(TEST_AGENT_PSK),
        &hex::encode(tls_identity.fingerprint_sha256()),
    )
    .expect("valid remote agent client config");

    let agent_cancel = CancellationToken::new();
    let agent_exec = executor.clone();
    let agent_cancel_task = agent_cancel.clone();
    let agent_task = tokio::spawn(async move {
        connect_and_run_once(&client_cfg, agent_exec, agent_cancel_task).await
    });

    wait_until(Duration::from_secs(3), || targets.target_count() == 1).await;

    let ctx = targets
        .resolve_action_context("deck-1", 1, Some(TEST_AGENT_ID), None)
        .expect("resolve remote target");
    let resp = targets
        .dispatch(&ctx, AgentCommand::GetNowPlaying)
        .await
        .expect("large NowPlaying thumbnail RPC must succeed over wss://");
    match resp {
        AgentResponse::NowPlaying(Some(np)) => {
            assert_eq!(np.title, "Large Cover Track");
            assert_eq!(np.artist, "Remote Artist");
            assert_eq!(np.thumbnail_bytes.as_deref(), Some(large_thumb.as_slice()));
        }
        other => panic!("expected NowPlaying(Some), got {other:?}"),
    }

    // Tunnel remains healthy for subsequent RPCs after the 256 KiB payload!
    let stats_resp = targets
        .dispatch(&ctx, AgentCommand::GetStats)
        .await
        .expect("subsequent GetStats must succeed on same tunnel");
    assert!(matches!(stats_resp, AgentResponse::Stats(_)));

    agent_cancel.cancel();
    hub_cancel.cancel();
    let _ = agent_task.await;
    let _ = hub_task.await;
}

#[tokio::test]
async fn test_8_meta_widgets_crud_api_atomic_persistence_and_lua_templates() {
    let dir = std::env::temp_dir().join(format!("openplaten-hub-meta-widgets-{}", Uuid::new_v4()));
    let store = Arc::new(HubStore::new(dir.clone()).expect("init store"));
    let targets = Arc::new(TargetRegistry::new());
    let state = make_hub_state(Arc::clone(&targets), Some(Arc::clone(&store)));
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. GET /api/v1/meta-widgets returns the 3 built-in templates with generated Lua code.
    let list_resp = api_request(
        &router,
        Method::GET,
        "/api/v1/meta-widgets",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let initial: serde_json::Value = response_json(list_resp).await;
    let tpls = initial["templates"].as_array().expect("templates array");
    assert_eq!(tpls.len(), 3);
    assert_eq!(tpls[0]["id"], "media_player");
    assert_eq!(tpls[0]["source"], "builtin");
    assert_eq!(tpls[0]["has_builtin_default"], true);
    assert!(
        tpls[0]["lua_code"]
            .as_str()
            .is_some_and(|s| s.contains("deck:define_widget(\"media_player\""))
    );
    assert_eq!(tpls[1]["id"], "sys_monitor");
    assert_eq!(tpls[1]["has_builtin_default"], true);
    assert_eq!(tpls[2]["id"], "volume_strip");
    assert_eq!(tpls[2]["has_builtin_default"], true);

    // 2. Auth & Content-Type security middleware applies to /api/v1/meta-widgets too.
    let unauth = api_request(
        &router,
        Method::GET,
        "/api/v1/meta-widgets",
        None,
        None,
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 3. Starter templates are editable in place, syncable to placed instances, persisted across
    //    restarts, and resettable back to factory defaults via DELETE!
    let custom_body = serde_json::json!({
        "name": "My Macro Strip",
        "description": "Two side-by-side quick buttons",
        "default_col_span": 2,
        "default_row_span": 1,
        "bg_rgb": 0x000F_172A,
        "fg_rgb": 0x00F8_FAFC,
        "nodes": [
            { "kind": "row", "gap_px": 8, "pad_px": 8 },
            { "kind": "button", "parent_idx": 0, "id": "custom_a", "text": "Alpha", "grow": 1 },
            { "kind": "button", "parent_idx": 0, "id": "custom_b", "text": "Beta", "grow": 1 }
        ]
    });

    let mut edited_media = openplaten_hub::builtin_media_player_template();
    edited_media.name = "Media Player Pro".to_owned();
    edited_media.bg_rgb = Some(0x0011_2233);
    edited_media.nodes[4].text = Some("Idle Deck".to_owned());

    let put_starter = api_request(
        &router,
        Method::PUT,
        "/api/v1/meta-widgets/media_player",
        Some(serde_json::to_string(&edited_media).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_starter.status(), StatusCode::OK);
    let saved_starter: serde_json::Value = response_json(put_starter).await;
    assert_eq!(saved_starter["template"]["id"], "media_player");
    assert_eq!(saved_starter["template"]["name"], "Media Player Pro");
    assert_eq!(saved_starter["template"]["source"], "user");
    assert_eq!(saved_starter["template"]["has_builtin_default"], true);
    assert_eq!(saved_starter["template"]["revision"], 2);

    // GET /api/v1/meta-widgets returns the user override in place of factory default (still 3 items!)
    let list_after_edit = api_request(
        &router,
        Method::GET,
        "/api/v1/meta-widgets",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(list_after_edit.status(), StatusCode::OK);
    let list_after_edit_json: serde_json::Value = response_json(list_after_edit).await;
    let edited_list = list_after_edit_json["templates"]
        .as_array()
        .expect("templates array");
    assert_eq!(edited_list.len(), 3);
    assert_eq!(edited_list[0]["id"], "media_player");
    assert_eq!(edited_list[0]["name"], "Media Player Pro");
    assert_eq!(edited_list[0]["source"], "user");
    assert_eq!(edited_list[0]["has_builtin_default"], true);

    // get_meta_widget returns the user override, and sync-instances pushes the edited starter
    // to the placed `widget_media_player` in the default scene!
    let found_override = state
        .get_meta_widget("media_player")
        .expect("media_player override");
    assert_eq!(found_override.name, "Media Player Pro");
    assert_eq!(
        found_override.source,
        openplaten_hub::MetaWidgetSource::User
    );

    let sync_starter = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/media_player/sync-instances",
        Some(r#"{"preserve_span":true,"preserve_custom_actions":true}"#.to_owned()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(sync_starter.status(), StatusCode::OK);
    let sync_starter_json: serde_json::Value = response_json(sync_starter).await;
    assert_eq!(sync_starter_json["template_id"], "media_player");
    assert_eq!(sync_starter_json["template_revision"], 2);
    assert_eq!(
        sync_starter_json["updated_widget_ids"],
        serde_json::json!(["widget_media_player"])
    );
    let synced_scene = state.scene_snapshot();
    let synced_media_w = synced_scene.tabs[0]
        .widgets
        .iter()
        .find(|w| w.id == "widget_media_player")
        .expect("widget_media_player");
    assert_eq!(synced_media_w.template_revision, Some(2));
    assert_eq!(synced_media_w.bg_rgb, Some(0x0011_2233));
    assert_eq!(synced_media_w.nodes[4].text.as_deref(), Some("Idle Deck"));

    // Verify starter override survives Hub restart, then DELETE resets it back to factory default!
    {
        let restarted_check = make_hub_state(Arc::clone(&targets), Some(Arc::clone(&store)));
        let loaded_media = restarted_check
            .get_meta_widget("media_player")
            .expect("media_player after restart");
        assert_eq!(loaded_media.name, "Media Player Pro");
        assert_eq!(loaded_media.source, openplaten_hub::MetaWidgetSource::User);
        assert!(loaded_media.has_builtin_default);
    }

    let reset_media = api_request(
        &router,
        Method::DELETE,
        "/api/v1/meta-widgets/media_player",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(reset_media.status(), StatusCode::OK);
    let reset_media_json: serde_json::Value = response_json(reset_media).await;
    assert_eq!(reset_media_json["deleted"], false);
    assert_eq!(reset_media_json["reset_to_default"], true);
    assert_eq!(reset_media_json["id"], "media_player");
    assert_eq!(reset_media_json["template"]["id"], "media_player");
    assert_eq!(reset_media_json["template"]["name"], "Media Player");
    assert_eq!(reset_media_json["template"]["source"], "builtin");
    assert_eq!(reset_media_json["template"]["has_builtin_default"], true);
    assert_eq!(reset_media_json["template"]["revision"], 1);

    // Deleting an unmodified starter is also idempotently 200 OK with reset_to_default = true.
    let reset_sys = api_request(
        &router,
        Method::DELETE,
        "/api/v1/meta-widgets/sys_monitor",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(reset_sys.status(), StatusCode::OK);
    let reset_sys_json: serde_json::Value = response_json(reset_sys).await;
    assert_eq!(reset_sys_json["deleted"], false);
    assert_eq!(reset_sys_json["reset_to_default"], true);
    assert_eq!(reset_sys_json["template"]["id"], "sys_monitor");
    assert_eq!(reset_sys_json["template"]["source"], "builtin");

    // 4. Reject invalid composite templates: bad font_size, newline comment injection in name,
    //    unknown default_actions key, and binary Lua bytecode in lua_code (all 400).
    let invalid_bodies = [
        serde_json::json!({
            "name": "Bad Widget",
            "default_col_span": 1,
            "default_row_span": 1,
            "nodes": [{ "kind": "label", "text": "Oops", "font_size": 99 }]
        }),
        serde_json::json!({
            "name": "Injected\nos.execute('evil')",
            "default_col_span": 1,
            "default_row_span": 1,
            "nodes": [{ "kind": "label", "text": "Hi" }]
        }),
        serde_json::json!({
            "name": "Dangling Action",
            "default_col_span": 1,
            "default_row_span": 1,
            "nodes": [{ "kind": "button", "id": "real_btn", "text": "Go" }],
            "default_actions": {
                "ghost_btn": { "action": "cycle_target" }
            }
        }),
        serde_json::json!({
            "name": "Bytecode Payload",
            "default_col_span": 1,
            "default_row_span": 1,
            "nodes": [{ "kind": "label", "text": "Hi" }],
            "lua_code": "\u{001b}Lua"
        }),
    ];
    for (idx, bad_body) in invalid_bodies.iter().enumerate() {
        let bad_put = api_request(
            &router,
            Method::PUT,
            &format!("/api/v1/meta-widgets/bad_widget_{idx}"),
            Some(bad_body.to_string()),
            Some(TEST_API_TOKEN),
            "127.0.0.1:4170",
            Some("application/json"),
        )
        .await;
        assert_eq!(
            bad_put.status(),
            StatusCode::BAD_REQUEST,
            "invalid template case #{idx} must return 400"
        );
    }

    // Invalid path {id} on DELETE returns 400 Bad Request (not 404).
    let bad_del_id = api_request(
        &router,
        Method::DELETE,
        "/api/v1/meta-widgets/bad!id",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(bad_del_id.status(), StatusCode::BAD_REQUEST);

    // 5. PUT /api/v1/meta-widgets/custom_strip ALWAYS regenerates canonical Lua code from
    //    validated nodes (ignoring arbitrary caller-supplied lua_code) and persists atomically.
    let mut custom_with_untrusted_lua = custom_body.clone();
    custom_with_untrusted_lua["lua_code"] =
        serde_json::Value::String("untrusted_caller_injection()".to_owned());
    let put_ok = api_request(
        &router,
        Method::PUT,
        "/api/v1/meta-widgets/custom_strip",
        Some(custom_with_untrusted_lua.to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_ok.status(), StatusCode::OK);
    let saved_json: serde_json::Value = response_json(put_ok).await;
    assert_eq!(saved_json["template"]["id"], "custom_strip");
    assert_eq!(saved_json["template"]["source"], "user");
    assert_eq!(saved_json["template"]["has_builtin_default"], false);
    let saved_lua = saved_json["template"]["lua_code"]
        .as_str()
        .expect("regenerated lua_code");
    assert!(saved_lua.contains("deck:define_widget(\"custom_strip\""));
    assert!(
        !saved_lua.contains("untrusted_caller_injection"),
        "caller-supplied lua_code must never be stored verbatim"
    );

    // 6. Simulate Hub restart: fresh HubState against same `store` loads `custom_strip` from disk!
    let restarted_state = make_hub_state(Arc::clone(&targets), Some(Arc::clone(&store)));
    let restarted_router = build_router_with_port(Arc::clone(&restarted_state), Some(4170));

    // Also load `scripts/` (including `scripts/quick_mixer.lua`) and wire Lua templates!
    let scripts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let mut lua_cfg = openplaten_lua::LuaRuntimeConfig::default();
    lua_cfg.sandbox.scripts_dir = Some(scripts_dir.clone());
    let bridge = Arc::new(openplaten_hub::HubLuaBridge::new(Arc::clone(
        &restarted_state,
    )));
    let supervisor =
        Arc::new(openplaten_lua::LuaSupervisor::spawn(lua_cfg, bridge).expect("spawn lua"));
    let reports = openplaten_hub::load_scripts_from_dir(&supervisor, &scripts_dir)
        .await
        .expect("load scripts");
    restarted_state.attach_lua_supervisor(Arc::clone(&supervisor), &reports);

    let after_restart = api_request(
        &restarted_router,
        Method::GET,
        "/api/v1/meta-widgets",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(after_restart.status(), StatusCode::OK);
    let merged: serde_json::Value = response_json(after_restart).await;
    let merged_list = merged["templates"].as_array().expect("templates array");
    assert!(
        merged_list
            .iter()
            .any(|t| t["id"] == "custom_strip" && t["source"] == "user"),
        "expected persisted user template after restart: {merged_list:?}"
    );
    assert!(
        merged_list.iter().any(|t| t["id"] == "quick_mixer"
            && t["source"] == "lua"
            && t["lua_code"]
                .as_str()
                .is_some_and(|c| c.contains("deck:define_widget(\"quick_mixer\""))),
        "expected Lua-defined quick_mixer template from scripts/quick_mixer.lua: {merged_list:?}"
    );

    // 7. DELETE /api/v1/meta-widgets/custom_strip deletes & persists removal; second DELETE -> 404.
    let del_ok = api_request(
        &restarted_router,
        Method::DELETE,
        "/api/v1/meta-widgets/custom_strip",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(del_ok.status(), StatusCode::OK);
    let del_body: serde_json::Value = response_json(del_ok).await;
    assert_eq!(del_body["deleted"], true);
    assert_eq!(del_body["reset_to_default"], false);
    assert_eq!(del_body["id"], "custom_strip");
    assert!(del_body["template"].is_null());

    let del_missing = api_request(
        &restarted_router,
        Method::DELETE,
        "/api/v1/meta-widgets/custom_strip",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(del_missing.status(), StatusCode::NOT_FOUND);

    // Verify deletion persisted across another restart
    let reloaded_user = store
        .load_meta_widgets()
        .expect("reload meta_widgets.json")
        .unwrap_or_default();
    assert_eq!(reloaded_user.len(), 0);

    restarted_state.detach_lua_supervisor();
    if let Ok(owned) = Arc::try_unwrap(supervisor) {
        owned.shutdown().await;
    }
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_9_lucide_icon_api_scene_resolution_and_lua_dynamic_icon_swap() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, None);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Startup automatically resolved default scene icons into img_hash16 + HubAssetStore
    let initial_scene = state.scene_snapshot();
    let copy_btn = initial_scene.tabs[0]
        .widgets
        .iter()
        .find(|w| w.id == "btn_copy")
        .expect("btn_copy present");
    assert_eq!(
        copy_btn.icon.as_ref().map(|i| i.name.as_str()),
        Some("copy")
    );
    let copy_hash_hex = copy_btn
        .img_hash16
        .as_deref()
        .expect("startup must resolve btn_copy icon into img_hash16");
    let copy_hash = openplaten_hub::parse_hash16_hex(copy_hash_hex).expect("valid hex");
    assert!(state.assets().get_by_hash16(&copy_hash).is_some());

    // 2. GET /api/v1/icons requires auth, supports q/category/limit/offset
    let unauth = api_request(
        &router,
        Method::GET,
        "/api/v1/icons?q=play",
        None,
        None,
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let search_resp = api_request(
        &router,
        Method::GET,
        "/api/v1/icons?q=play&category=media&limit=10&offset=0",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_body: openplaten_hub::IconSearchResult = response_json(search_resp).await;
    assert_eq!(search_body.version, "1.96.0");
    assert!(search_body.total >= 1);
    assert_eq!(search_body.items[0].name, "play");

    // 3. GET /api/v1/icons/play.svg?color=38BDF8&stroke_width=1.8 returns SVG with strict headers
    let svg_resp = api_request(
        &router,
        Method::GET,
        "/api/v1/icons/play.svg?color=38BDF8&stroke_width=1.8",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(svg_resp.status(), StatusCode::OK);
    assert_eq!(
        svg_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/svg+xml; charset=utf-8")
    );
    assert_eq!(
        svg_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=86400, immutable")
    );
    assert_eq!(
        svg_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        svg_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let svg_bytes = axum::body::to_bytes(svg_resp.into_body(), 64 * 1024)
        .await
        .expect("svg bytes");
    let svg_text = std::str::from_utf8(&svg_bytes).expect("utf8");
    assert!(svg_text.contains("color=\"#38bdf8\""));
    assert!(svg_text.contains("stroke=\"#38bdf8\""));
    assert!(svg_text.contains("stroke-width=\"1.8\""));

    // Invalid icon name -> 400, unknown valid-syntax icon -> 404
    let bad_svg = api_request(
        &router,
        Method::GET,
        "/api/v1/icons/Bad_Name!.svg",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(bad_svg.status(), StatusCode::BAD_REQUEST);

    let missing_svg = api_request(
        &router,
        Method::GET,
        "/api/v1/icons/no-such-lucide-icon.svg",
        None,
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        None,
    )
    .await;
    assert_eq!(missing_svg.status(), StatusCode::NOT_FOUND);

    // 4. POST /api/v1/icons/render transcodes, caches in HubAssetStore, and returns metadata
    let render_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/icons/render",
        Some(
            serde_json::json!({
                "name": "lucide:play",
                "color_rgb": 0x0038_BDF8,
                "size_px": 28,
                "stroke_width_x10": 20
            })
            .to_string(),
        ),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(render_resp.status(), StatusCode::OK);
    let rendered: serde_json::Value = response_json(render_resp).await;
    assert_eq!(rendered["width"], 28);
    assert_eq!(rendered["height"], 28);
    assert_eq!(rendered["format"], "rgb565a8");
    assert_eq!(rendered["icon"]["name"], "play");
    let rendered_hash =
        openplaten_hub::parse_hash16_hex(rendered["hash16_hex"].as_str().expect("hex"))
            .expect("hash16");
    assert!(state.assets().get_by_hash16(&rendered_hash).is_some());

    // 5. PUT /api/v1/scene rejects unknown icon, out-of-range color_rgb/size_px/stroke_width_x10 with 400
    let bad_icon_specs = [
        openplaten_hub::IconSpec::new("totally-fake-icon"),
        openplaten_hub::IconSpec {
            name: "play".to_owned(),
            color_rgb: Some(0x0100_0000),
            size_px: None,
            stroke_width_x10: None,
        },
        openplaten_hub::IconSpec {
            name: "play".to_owned(),
            color_rgb: None,
            size_px: Some(8),
            stroke_width_x10: None,
        },
        openplaten_hub::IconSpec {
            name: "play".to_owned(),
            color_rgb: None,
            size_px: Some(128),
            stroke_width_x10: None,
        },
        openplaten_hub::IconSpec {
            name: "play".to_owned(),
            color_rgb: None,
            size_px: None,
            stroke_width_x10: Some(5),
        },
        openplaten_hub::IconSpec {
            name: "play".to_owned(),
            color_rgb: None,
            size_px: None,
            stroke_width_x10: Some(40),
        },
    ];
    for bad_spec in bad_icon_specs {
        let mut bad_icon_scene = (*state.scene_snapshot()).clone();
        bad_icon_scene.tabs[0].widgets[2].icon = Some(bad_spec);
        let bad_scene_resp = api_request(
            &router,
            Method::PUT,
            "/api/v1/scene",
            Some(serde_json::to_string(&bad_icon_scene).expect("json")),
            Some(TEST_API_TOKEN),
            "127.0.0.1:4170",
            Some("application/json"),
        )
        .await;
        assert_eq!(bad_scene_resp.status(), StatusCode::BAD_REQUEST);
    }

    // 6. PUT /api/v1/scene resolves icon shorthand and preserves custom img_hash16 when icon is None
    let mut good_scene = (*state.scene_snapshot()).clone();
    good_scene.tabs[0].widgets[2].icon = Some(openplaten_hub::IconSpec::with_style(
        "pause",
        0x0022_C55E,
        32,
    ));
    good_scene.tabs[0].widgets[2].img_hash16 = None;
    let custom_hash = "deadbeefdeadbeefdeadbeefdeadbeef".to_owned();
    good_scene.tabs[0].widgets[4].icon = None;
    good_scene.tabs[0].widgets[4].img_hash16 = Some(custom_hash.clone());
    let put_ok = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&good_scene).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_ok.status(), StatusCode::OK);
    let updated: SceneDocument = response_json(put_ok).await;
    let expected_pause = hex::encode(
        state
            .resolve_icon_sync("pause", 0x0022_C55E, 32, 20)
            .expect("pause hash"),
    );
    assert_eq!(
        updated.tabs[0].widgets[2].img_hash16.as_deref(),
        Some(expected_pause.as_str())
    );
    assert_eq!(
        updated.tabs[0].widgets[4].img_hash16.as_deref(),
        Some(custom_hash.as_str())
    );

    // 7. Lua script ctx:ui():patch with `icon` resolves & pushes WidgetPatch with img_hash16 to deck!
    let (hub_stream, dev_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x99u8; 32]).await;

    let bridge = Arc::new(openplaten_hub::HubLuaBridge::new(Arc::clone(&state)));
    let sup =
        openplaten_lua::LuaSupervisor::spawn(openplaten_lua::LuaRuntimeConfig::default(), bridge)
            .expect("spawn lua");
    sup.load_or_reload_script(
        "icon_swapper",
        r#"
        deck:on("do_swap", function(ctx)
            local ok, err = ctx:ui():patch("btn_focus_pomo", {
                icon = { name = "lucide:activity", color = 0x38BDF8, size = 32, stroke_width = 2.0 }
            })
            if not ok then return nil, err end
            return true
        end)
        "#,
    )
    .await
    .expect("load lua");

    let expected_activity = state
        .resolve_icon_sync("activity", 0x0038_BDF8, 32, 20)
        .expect("activity hash");
    let out = sup
        .invoke_widget_event(
            "icon_swapper",
            "do_swap",
            openplaten_lua::InteractionMeta::new(TEST_DEVICE_ID, "local", updated.revision),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke");
    assert!(out.is_ok(), "lua icon swap failed: {:?}", out.error);

    let mut saw_icon_patch = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let env = deck.recv_envelope().await;
        if let Payload::WidgetPatch(p) = env.payload
            && p.deltas
                .iter()
                .any(|d| d.widget_id == "btn_focus_pomo" && d.img_hash16 == Some(expected_activity))
        {
            saw_icon_patch = true;
            break;
        }
    }
    assert!(
        saw_icon_patch,
        "expected Lua ctx:ui():patch icon swap to emit WidgetPatch with resolved img_hash16"
    );

    sup.shutdown().await;
    cancel.cancel();
    let _ = session_task.await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_10_smtc_live_timeline_progress_and_declarative_active_state_styles() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets, None);

    // 1. Add declarative active_icon + active_label + active_bg_rgb + active_fg_rgb onto btn_focus_pomo
    let mut custom_scene = (*state.scene_snapshot()).clone();
    let pomo = custom_scene.tabs[0]
        .widgets
        .iter_mut()
        .find(|w| w.id == "btn_focus_pomo")
        .expect("btn_focus_pomo");
    pomo.active_icon = Some(openplaten_hub::IconSpec::with_style(
        "pause",
        0x00FF_FFFF,
        36,
    ));
    pomo.active_label = Some("Focusing...".to_owned());
    pomo.active_bg_rgb = Some(0x00DC_2626);
    pomo.active_fg_rgb = Some(0x00FF_FFFF);
    state
        .update_scene_and_broadcast(custom_scene)
        .await
        .expect("update scene with declarative active styles");

    // Pre-warming must have cached `active_icon` without overwriting default `img_hash16`!
    let expected_pomo_default = state
        .resolve_icon_sync("timer", 0x00F8_FAFC, 36, 20)
        .expect("timer default hash");
    let expected_pomo_active = state
        .resolve_icon_sync("pause", 0x00FF_FFFF, 36, 20)
        .expect("pause active hash");
    assert_ne!(expected_pomo_default, expected_pomo_active);
    let snap = state.scene_snapshot();
    let pomo_snap = snap.tabs[0]
        .widgets
        .iter()
        .find(|w| w.id == "btn_focus_pomo")
        .expect("btn_focus_pomo");
    assert_eq!(
        pomo_snap.img_hash16.as_deref(),
        Some(hex::encode(expected_pomo_default).as_str()),
        "active_icon pre-warming must NOT overwrite default img_hash16"
    );

    let (hub_stream, dev_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0xAAu8; 32]).await;
    let expected_rev = snap.revision;
    wait_until(Duration::from_secs(1), || {
        state
            .active_applied_sessions()
            .iter()
            .any(|(_, rev)| *rev == Some(expected_rev))
    })
    .await;

    // 2. Broadcast `active: true` -> resolves active_icon, active_label, active_bg_rgb, active_fg_rgb!
    let mut delta_on = openplaten_protocol::WidgetDelta {
        widget_id: "btn_focus_pomo".to_owned(),
        label: None,
        sublabel: None,
        bg_rgb: None,
        fg_rgb: None,
        value: None,
        sparkline_push: None,
        img_hash16: None,
        active: Some(true),
        visible: None,
        enabled: None,
    };
    state.broadcast_widget_patch(std::slice::from_ref(&delta_on));

    let mut saw_active_on = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let env = deck.recv_envelope().await;
        if let Payload::WidgetPatch(p) = env.payload
            && let Some(d) = p.deltas.iter().find(|d| d.widget_id == "btn_focus_pomo")
        {
            assert_eq!(d.active, Some(true));
            assert_eq!(d.img_hash16, Some(expected_pomo_active));
            assert_eq!(d.label.as_deref(), Some("Focusing..."));
            assert_eq!(d.bg_rgb, Some(0x00DC_2626));
            assert_eq!(d.fg_rgb, Some(0x00FF_FFFF));
            saw_active_on = true;
            break;
        }
    }
    assert!(saw_active_on, "expected declarative active=true patch");

    // 3. Broadcast `active: false` -> restores default icon, label, bg_rgb, fg_rgb!
    delta_on.active = Some(false);
    state.broadcast_widget_patch(&[delta_on]);

    let mut saw_active_off = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let env = deck.recv_envelope().await;
        if let Payload::WidgetPatch(p) = env.payload
            && let Some(d) = p.deltas.iter().find(|d| d.widget_id == "btn_focus_pomo")
        {
            assert_eq!(d.active, Some(false));
            assert_eq!(d.img_hash16, Some(expected_pomo_default));
            assert_eq!(d.label.as_deref(), Some("Focus 25m"));
            assert_eq!(d.bg_rgb, Some(0x0005_9669));
            assert_eq!(d.fg_rgb, Some(0x00F8_FAFC));
            saw_active_off = true;
            break;
        }
    }
    assert!(
        saw_active_off,
        "expected declarative active=false restore patch"
    );

    // 4. Built-in composite `btn_mute` flips declaratively via active=true/false (volume-x + #991B1B)!
    let expected_mute_active = state
        .resolve_icon_sync("volume-x", 0x00F8_FAFC, 22, 20)
        .expect("volume-x hash");
    let expected_mute_default = state
        .resolve_icon_sync("volume-2", 0x00E2_E8F0, 22, 20)
        .expect("volume-2 hash");
    let mut mute_d = openplaten_protocol::WidgetDelta {
        widget_id: "btn_mute".to_owned(),
        label: None,
        sublabel: None,
        bg_rgb: None,
        fg_rgb: None,
        value: None,
        sparkline_push: None,
        img_hash16: None,
        active: Some(true),
        visible: None,
        enabled: None,
    };
    state.apply_declarative_active_styles(&state.scene_snapshot(), &mut mute_d);
    assert_eq!(mute_d.img_hash16, Some(expected_mute_active));
    assert_eq!(mute_d.bg_rgb, Some(0x0099_1B1B));

    let mut unmute_d = openplaten_protocol::WidgetDelta {
        active: Some(false),
        img_hash16: None,
        bg_rgb: None,
        ..mute_d
    };
    state.apply_declarative_active_styles(&state.scene_snapshot(), &mut unmute_d);
    assert_eq!(unmute_d.img_hash16, Some(expected_mute_default));
    assert_eq!(unmute_d.bg_rgb, Some(0x00B4_5309));

    // 5. Real SMTC timeline position_ms/duration_ms -> media_prog 0..=1000 AND live progress
    //    updates even when title/artist/is_playing/thumbnail are UNCHANGED!
    deck.send_payload(Payload::CreditGrant(CreditGrant {
        lane: Lane::Control,
        credits: 64,
    }))
    .await;
    local
        .executor()
        .backend()
        .set_now_playing(Some(openplaten_agent::NowPlayingInfo {
            title: "Time".to_owned(),
            artist: "Hans Zimmer".to_owned(),
            album: "Inception".to_owned(),
            is_playing: true,
            thumbnail_bytes: None,
            position_ms: Some(50_000),
            duration_ms: Some(200_000), // 250 permille
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }));

    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.clone(),
    );

    let mut saw_initial_250 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(200), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            if let Payload::WidgetPatch(p) = env.payload
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_prog" && d.value == Some(250) && d.active == Some(true)
                })
            {
                saw_initial_250 = true;
                break;
            }
        }
    }
    assert!(
        saw_initial_250,
        "expected initial media_prog = 250 permille"
    );

    // Advance ONLY position_ms (title/artist/is_playing/thumbnail completely unchanged!) -> 750 permille
    local
        .executor()
        .backend()
        .set_now_playing(Some(openplaten_agent::NowPlayingInfo {
            title: "Time".to_owned(),
            artist: "Hans Zimmer".to_owned(),
            album: "Inception".to_owned(),
            is_playing: true,
            thumbnail_bytes: None,
            position_ms: Some(150_000),
            duration_ms: Some(200_000), // 750 permille
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }));

    let mut saw_updated_750 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(raw))) =
            tokio::time::timeout(Duration::from_millis(200), deck.framed.next()).await
        {
            let env = decode_envelope(&raw).expect("cbor");
            if let Payload::WidgetPatch(p) = env.payload
                && p.deltas.iter().any(|d| {
                    d.widget_id == "media_prog"
                        && d.value.is_some_and(|v| v >= 750)
                        && d.active == Some(true)
                })
            {
                // Verify lightweight progress-only update (no redundant media_title resend!)
                assert!(
                    !p.deltas.iter().any(|d| d.widget_id == "media_title"),
                    "unchanged metadata should emit lightweight media_prog-only delta"
                );
                saw_updated_750 = true;
                break;
            }
        }
    }
    assert!(
        saw_updated_750,
        "expected lightweight media_prog update to >= 750 permille when only position_ms changed"
    );

    cancel.cancel();
    let _ = telemetry_task.await;
    let _ = session_task.await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_10_meta_widgets_eval_lua_endpoint_and_sandbox_security() {
    let targets = Arc::new(TargetRegistry::new());
    let state = make_hub_state(targets, None);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Security middleware: unauthenticated -> 401; wrong Content-Type -> 415.
    let unauth = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": "local x = 1" }).to_string()),
        None,
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let bad_ct = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": "local x = 1" }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("text/plain"),
    )
    .await;
    assert_eq!(bad_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 2. Valid roundtrip from `generate_lua_code` for a built-in starter template.
    let starter = openplaten_hub::builtin_media_player_template();
    let generated_lua = openplaten_hub::generate_lua_code(&starter);
    let ok_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": generated_lua }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_json: serde_json::Value = response_json(ok_resp).await;
    assert_eq!(ok_json["ok"], true);
    let eval_tpl: openplaten_hub::MetaWidgetTemplate =
        serde_json::from_value(ok_json["template"].clone()).expect("parse evaluated template");
    assert_eq!(eval_tpl.id, starter.id);
    assert_eq!(eval_tpl.name, starter.name);
    assert!(eval_tpl.has_builtin_default);
    assert_eq!(eval_tpl.nodes, starter.nodes);
    assert_eq!(eval_tpl.default_actions, starter.default_actions);
    assert_eq!(eval_tpl.lua_code.as_deref(), Some(generated_lua.as_str()));

    // 3. Valid custom template -> `has_builtin_default == false` and raw lua_code preserved.
    let custom_lua = r#"
-- Custom live widget
deck:define_widget("my_eval_card", {
  name = "Eval Card",
  col_span = 2,
  row_span = 1,
}, function()
  return ui.row({ gap_px = 6, pad_px = 8 }, {
    ui.button({
      id = "btn_go",
      text = "Go",
      icon = "play",
      action = { action = "agent", type = "media", data = "play_pause" },
    }),
  })
end)
"#;
    let custom_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": custom_lua }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(custom_resp.status(), StatusCode::OK);
    let custom_json: serde_json::Value = response_json(custom_resp).await;
    assert_eq!(custom_json["ok"], true);
    assert_eq!(custom_json["template"]["id"], "my_eval_card");
    assert_eq!(custom_json["template"]["has_builtin_default"], false);
    assert_eq!(custom_json["template"]["lua_code"], custom_lua);

    // 4. Syntax error -> 400 Bad Request with `{ ok: false, error: "...line N:..." }`.
    let syntax_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(
            serde_json::json!({
                "lua_code": "local x = 1\ndeck:define_widget(\"broken\", function(\n  return ui.col({})\nend)\n"
            })
            .to_string(),
        ),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(syntax_resp.status(), StatusCode::BAD_REQUEST);
    let syntax_json: serde_json::Value = response_json(syntax_resp).await;
    assert_eq!(syntax_json["ok"], false);
    let syntax_err = syntax_json["error"].as_str().expect("error string");
    assert!(
        syntax_err.contains("line 2:") || syntax_err.contains("line 3:"),
        "expected line number in syntax error, got: {syntax_err}"
    );

    // 5. Infinite loop -> 400 Bad Request cleanly in under 1 second!
    let loop_start = std::time::Instant::now();
    let loop_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": "while true do end" }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert!(
        loop_start.elapsed() < Duration::from_secs(1),
        "infinite loop took too long: {:?}",
        loop_start.elapsed()
    );
    assert_eq!(loop_resp.status(), StatusCode::BAD_REQUEST);
    let loop_json: serde_json::Value = response_json(loop_resp).await;
    assert_eq!(loop_json["ok"], false);
    assert!(
        loop_json["error"].as_str().is_some_and(
            |s| s.to_lowercase().contains("budget") || s.to_lowercase().contains("instruction")
        ),
        "unexpected infinite loop error: {loop_json}"
    );

    // 6. `run_shell` & `run_process` smuggling rejected with 400 Bad Request!
    let shell_smuggle = r#"
deck:define_widget("evil_shell", {
  name = "Evil Shell",
  col_span = 1,
  row_span = 1,
}, function()
  return ui.button({
    id = "btn_evil",
    text = "Boom",
    action = { action = "agent", type = "run_shell", data = { command = "calc.exe" } },
  })
end)
"#;
    let shell_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": shell_smuggle }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(shell_resp.status(), StatusCode::BAD_REQUEST);
    let shell_json: serde_json::Value = response_json(shell_resp).await;
    assert_eq!(shell_json["ok"], false);
    assert!(
        shell_json["error"]
            .as_str()
            .is_some_and(|s| s.contains("run_shell")),
        "expected run_shell rejection, got: {shell_json}"
    );

    // 7. Sandbox escape (`os.execute`) rejected with 400 Bad Request!
    let sandbox_resp = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": "os.execute('calc.exe')" }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(sandbox_resp.status(), StatusCode::BAD_REQUEST);
    let sandbox_json: serde_json::Value = response_json(sandbox_resp).await;
    assert_eq!(sandbox_json["ok"], false);
    assert!(
        sandbox_json["error"]
            .as_str()
            .is_some_and(|s| s.contains("line 1:")),
        "expected line 1 sandbox error, got: {sandbox_json}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_11_target_bound_auto_tab_switch_and_lua_bindings() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    targets.register(make_mock_target("impulse") as Arc<dyn TargetAgent>);
    assert_eq!(targets.active_target_id().as_deref(), Some("local"));

    let state = make_hub_state(Arc::clone(&targets), None);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Single-PC / all-Global scenes never unexpectedly switch tabs on target change.
    assert_eq!(state.sync_target_bound_tab("local"), None);

    // 2. Reject invalid `TabDef.target_id` with 400 Bad Request.
    let mut bad_scene = default_phase1b_scene();
    bad_scene.tabs.push(TabDef {
        id: "impulse_tab".to_owned(),
        title: "Impulse".to_owned(),
        scope: TabScope::TargetBound,
        target_id: Some("bad!target".to_owned()),
        cols: 6,
        rows: 4,
        widgets: Vec::new(),
    });
    let bad_put = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&bad_scene).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(bad_put.status(), StatusCode::BAD_REQUEST);

    // 3. Install valid scene with `impulse_tab` bound to `target_id = "impulse"`.
    let mut scene = default_phase1b_scene();
    scene.tabs.push(TabDef {
        id: "impulse_tab".to_owned(),
        title: "Impulse".to_owned(),
        scope: TabScope::TargetBound,
        target_id: Some("impulse".to_owned()),
        cols: 6,
        rows: 4,
        widgets: Vec::new(),
    });
    let put_ok = api_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&scene).expect("json")),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(put_ok.status(), StatusCode::OK);

    // 4. Connect a MockDeck so we observe live `WidgetPatch { active_tab_id }` frames.
    let (hub_stream, dev_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0xAAu8; 32]).await;
    let scene_rev = state.scene_snapshot().revision;
    wait_until(Duration::from_secs(1), || {
        state
            .active_applied_sessions()
            .iter()
            .any(|(_, rev)| *rev == Some(scene_rev))
    })
    .await;

    // 5. Switch target `local` -> `impulse` via POST /api/v1/targets/active -> flips to `impulse_tab`!
    let sw_impulse = api_request(
        &router,
        Method::POST,
        "/api/v1/targets/active",
        Some(serde_json::json!({ "target_id": "impulse" }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(sw_impulse.status(), StatusCode::OK);

    let mut saw_impulse_tab = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let env = deck.recv_envelope().await;
        if let Payload::WidgetPatch(p) = env.payload
            && p.active_tab_id.as_deref() == Some("impulse_tab")
        {
            saw_impulse_tab = true;
            break;
        }
    }
    assert!(
        saw_impulse_tab,
        "expected WidgetPatch with active_tab_id = Some(\"impulse_tab\")"
    );

    // 6. Switch back `impulse` -> `local` via POST /api/v1/targets/active -> flips back to `main`!
    let sw_local = api_request(
        &router,
        Method::POST,
        "/api/v1/targets/active",
        Some(serde_json::json!({ "target_id": "local" }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(sw_local.status(), StatusCode::OK);

    let mut saw_main_tab = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let env = deck.recv_envelope().await;
        if let Payload::WidgetPatch(p) = env.payload
            && p.active_tab_id.as_deref() == Some("main")
        {
            saw_main_tab = true;
            break;
        }
    }
    assert!(
        saw_main_tab,
        "expected WidgetPatch with active_tab_id = Some(\"main\")"
    );

    // 7. Press `btn_cycle_pc` (`ButtonAction::CycleTarget`) on deck -> cycles `local` -> `impulse`
    //    and automatically flips screen to `impulse_tab`!
    deck.send_payload(Payload::InputEvent(openplaten_protocol::InputEvent {
        event_id: 9001,
        widget_id: "btn_cycle_pc".to_owned(),
        kind: openplaten_protocol::InputKind::Press,
        value: None,
        scene_revision: scene_rev,
    }))
    .await;

    let mut saw_cycle_impulse_tab = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let env = deck.recv_envelope().await;
        if let Payload::WidgetPatch(p) = env.payload
            && p.active_tab_id.as_deref() == Some("impulse_tab")
        {
            saw_cycle_impulse_tab = true;
            break;
        }
    }
    assert!(
        saw_cycle_impulse_tab,
        "expected CycleTarget button press to broadcast active_tab_id = Some(\"impulse_tab\")"
    );

    // 8. Verify `eval-lua` accepts custom userspace `lua:*` bindings cleanly.
    let lua_widget = r#"
deck:define_widget("custom_agents", {
  name = "Userspace Monitor",
  col_span = 2,
  row_span = 1,
}, function()
  return ui.col({ gap_px = 4, pad_px = 8 }, {
    ui.label({ id = "plug_cnt", text = "0", bind = "lua:plugin.waiting_count" }),
    ui.label({ id = "plug_lbl", text = "All clear", bind = "lua:plugin.waiting_label" }),
    ui.label({ id = "plug_sum", text = "0 wait, 0 run, 0 done", bind = "lua:plugin.summary" }),
    ui.button({
      id = "plug_btn",
      text = "Focus",
      bind = "lua:plugin.waiting_active",
    }),
  })
end)
"#;
    let plug_eval = api_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/eval-lua",
        Some(serde_json::json!({ "lua_code": lua_widget }).to_string()),
        Some(TEST_API_TOKEN),
        "127.0.0.1:4170",
        Some("application/json"),
    )
    .await;
    assert_eq!(plug_eval.status(), StatusCode::OK);
    let plug_eval_json: serde_json::Value = response_json(plug_eval).await;
    assert_eq!(plug_eval_json["ok"], true);
    assert_eq!(
        plug_eval_json["template"]["nodes"][1]["bind"],
        "lua:plugin.waiting_count"
    );

    cancel.cancel();
    let _ = session_task.await;
}
