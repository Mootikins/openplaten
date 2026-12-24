//! Integration tests for Phase 1B/3/4 wiring in `cyd-hub`:
//! - Static Config SPA serving (`GET /`, `GET /assets/*`) with loopback `Host` enforcement
//!   and strict Bearer protection retained on `/api/v1/*`
//! - `HubLuaBridge` + `LuaSupervisor` executing Lua timers & widget handlers without `StaleContext`
//!   and pushing `WidgetPatch` + `Toast` frames to connected mock decks
//! - Live host telemetry `WidgetPatch` loop pushing `gauge_cpu` and `gauge_ram` deltas

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use cyd_agent::{
    AgentExecutor, Capability, CapabilityPolicy, MediaCmd, MockEvent, MockOsBackend, TargetOs,
};
use cyd_hub::{
    ApiToken, HubConfig, HubLuaBridge, HubState, LocalAgentTarget, PairedDevice,
    SPA_CONTENT_SECURITY_POLICY, TargetAgent, TargetRegistry, build_router_with_options,
    default_phase1b_scene, run_deck_session, spawn_telemetry_patch_loop,
};
use cyd_lua::{InteractionMeta, LuaRuntimeConfig, LuaSupervisor};
use cyd_protocol::{
    ActiveTransport, AuthResponse, DOMAIN_DEVICE_TRANSCRIPT, DOMAIN_HUB_TRANSCRIPT, Envelope,
    HandshakeTranscript, Hello, HelloAck, PROTOCOL_VERSION, Payload, Psk, SceneApplied,
    UsbCobsCodec, compute_transcript_mac, decode_envelope, encode_envelope, verify_transcript_mac,
};
use futures_util::{SinkExt, StreamExt};
use tokio::io::DuplexStream;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TEST_DEVICE_ID: &str = "cyd-bench-01";
const TEST_PSK_BYTES: &[u8] = b"cyd-deck-dev-bench-psk-012345678";
const TEST_API_TOKEN: &str = "phase34-hub-token-0123456789abcdef";

fn make_mock_target(id: &str) -> Arc<LocalAgentTarget<MockOsBackend>> {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    let exec = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    Arc::new(LocalAgentTarget::new(id, exec))
}

fn make_hub_state(targets: Arc<TargetRegistry>) -> Arc<HubState> {
    let psk = Psk::new(TEST_PSK_BYTES.to_vec()).expect("valid psk");
    let token = ApiToken::new(TEST_API_TOKEN).expect("valid token");
    let mut config = HubConfig::new(token);
    "cyd-hub-p34".clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config
        .paired_devices
        .push(PairedDevice::new(TEST_DEVICE_ID, psk, "Bench Deck").expect("valid device"));
    Arc::new(HubState::new(config, targets, default_phase1b_scene()).expect("valid hub state"))
}

struct MockDeck {
    framed: Framed<DuplexStream, UsbCobsCodec>,
    next_seq: u64,
}

impl MockDeck {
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
            .expect("timeout waiting for frame")
            .expect("unexpected EOF")
            .expect("valid COBS");
        decode_envelope(&raw).expect("valid CBOR")
    }

    async fn authenticate_and_drain_scene(&mut self, nonce: [u8; 32]) -> HelloAck {
        let boot_id = 7001u64;
        let caps = 0x0007u64;
        self.send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: TEST_DEVICE_ID.to_owned(),
            boot_id,
            fw_version: "0.3.0".to_owned(),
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
            TEST_PSK_BYTES,
            DOMAIN_HUB_TRANSCRIPT,
            &transcript,
            &challenge.hub_mac,
        )
        .expect("hub mac");
        let dev_mac = compute_transcript_mac(TEST_PSK_BYTES, DOMAIN_DEVICE_TRANSCRIPT, &transcript)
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

        let committed_rev = loop {
            if let Payload::SceneCommit(commit) = self.recv_envelope().await.payload {
                break commit.rev;
            }
        };
        self.send_payload(Payload::SceneApplied(SceneApplied {
            rev: committed_rev,
            ok: true,
            err: None,
        }))
        .await;
        ack
    }
}

async fn send_get(
    router: &axum::Router,
    uri: &str,
    host: &str,
    token: Option<&str>,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::HOST, host);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn test_1_static_spa_serves_without_token_enforces_loopback_host_and_protects_api() {
    let dir = std::env::temp_dir().join(format!("cyd-hub-spa-test-{}", uuid::Uuid::new_v4()));
    let assets_dir = dir.join("assets");
    fs::create_dir_all(&assets_dir).expect("create spa dirs");
    fs::write(
        dir.join("index.html"),
        "<!doctype html><html>cyd-deck SPA</html>",
    )
    .expect("index");
    fs::write(assets_dir.join("app.js"), "console.log('cyd-deck');").expect("app.js");

    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);
    let router = build_router_with_options(state, Some(4170), Some(dir.clone()));

    // 1. `GET /` succeeds WITHOUT Bearer token on valid loopback Host and sets strict CSP + nosniff
    let resp = send_get(&router, "/", "127.0.0.1:4170", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some(SPA_CONTENT_SECURITY_POLICY)
    );
    assert_eq!(
        resp.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );

    // 2. `GET /assets/app.js` serves JS without Bearer token
    let asset_resp = send_get(&router, "/assets/app.js", "localhost:4170", None).await;
    assert_eq!(asset_resp.status(), StatusCode::OK);
    assert_eq!(
        asset_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/javascript; charset=utf-8")
    );
    assert_eq!(
        asset_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some(SPA_CONTENT_SECURITY_POLICY)
    );

    // 2b. Path traversal under `/assets/` MUST be rejected (403 Forbidden).
    let trav_resp = send_get(&router, "/assets/../index.html", "127.0.0.1:4170", None).await;
    assert_eq!(trav_resp.status(), StatusCode::FORBIDDEN);

    // 3. Forged `Host: evil.com` on `GET /` MUST still be rejected with 403 Forbidden!
    let evil_resp = send_get(&router, "/", "evil.com", None).await;
    assert_eq!(evil_resp.status(), StatusCode::FORBIDDEN);

    // 4. `/api/v1/health` STILL requires Bearer token (401 without token, 200 with token)!
    let unauth_api = send_get(&router, "/api/v1/health", "127.0.0.1:4170", None).await;
    assert_eq!(unauth_api.status(), StatusCode::UNAUTHORIZED);

    let auth_api = send_get(
        &router,
        "/api/v1/health",
        "127.0.0.1:4170",
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(auth_api.status(), StatusCode::OK);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_2_lua_bridge_executes_timer_and_handler_with_fresh_context_and_emits_widget_patch() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    // Connect a mock deck so we verify live WidgetPatch + Toast frames emitted by Lua!
    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x31u8; 32]).await;

    let bridge = Arc::new(HubLuaBridge::new(Arc::clone(&state)));
    let supervisor = LuaSupervisor::spawn(LuaRuntimeConfig::default(), bridge).expect("spawn lua");

    let script = r#"
        deck:every(60, function(ctx)
            local _, err = ctx:host("active"):stats()
            if not err then
                ctx:ui():patch("gauge_cpu", { value = 420, sublabel = "42%" })
            end
        end)

        deck:on("btn_lua_test", function(ctx)
            local res, err = ctx:host("active"):media("play_pause")
            if err then
                return nil, err
            end
            ctx:ui():toast("Lua OK", 1200)
            return res
        end)
    "#;
    let report = supervisor
        .load_or_reload_script("bench_lua", script)
        .await
        .expect("load script");
    assert_eq!(report.timer_count, 1);

    // 1. Timer executes with meta.target_session == 0 -> HubLuaBridge resolves fresh ActionContext
    //    (zero StaleContext!) and pushes WidgetPatch to the connected deck.
    let mut saw_patch = false;
    for _ in 0..5 {
        if let Payload::WidgetPatch(patch) = deck.recv_envelope().await.payload {
            assert_eq!(patch.base_rev, 1);
            assert_eq!(patch.deltas[0].widget_id, "gauge_cpu");
            assert_eq!(patch.deltas[0].value, Some(420));
            assert_eq!(patch.deltas[0].sublabel.as_deref(), Some("42%"));
            saw_patch = true;
            break;
        }
    }
    assert!(saw_patch, "expected WidgetPatch emitted by Lua timer");

    // 2. Widget handler executes `ctx:host("active"):media("play_pause")` and emits Toast!
    let meta = InteractionMeta::new(TEST_DEVICE_ID, "local", 1);
    let outcome = supervisor
        .invoke_widget_event("bench_lua", "btn_lua_test", meta, serde_json::Value::Null)
        .await
        .expect("invoke handler");
    assert!(outcome.is_ok(), "handler failed: {:?}", outcome.error);
    assert!(
        local
            .executor()
            .backend()
            .events()
            .contains(&MockEvent::Media(MediaCmd::PlayPause))
    );

    let mut saw_toast = false;
    for _ in 0..5 {
        if let Payload::Toast(toast) = deck.recv_envelope().await.payload {
            assert_eq!(toast.message, "Lua OK");
            assert_eq!(toast.duration_ms, 1200);
            saw_toast = true;
            break;
        }
    }
    assert!(saw_toast, "expected Toast emitted by Lua handler");

    supervisor.shutdown().await;
    cancel.cancel();
    let _ = session_task.await;
}

#[tokio::test]
async fn test_3_telemetry_patch_loop_pushes_live_cpu_and_ram_gauges() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let (hub_stream, dev_stream) = tokio::io::duplex(16 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x41u8; 32]).await;

    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.clone(),
    );

    let patch = loop {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            break p;
        }
    };

    assert_eq!(patch.base_rev, 1);
    assert_eq!(patch.deltas.len(), 2);

    // MockOsBackend reports 12.5% CPU and 8 GiB / 32 GiB RAM (25.0%).
    let cpu = &patch.deltas[0];
    assert_eq!(cpu.widget_id, "gauge_cpu");
    assert_eq!(cpu.value, Some(125));
    assert_eq!(cpu.sublabel.as_deref(), Some("12%"));

    let ram = &patch.deltas[1];
    assert_eq!(ram.widget_id, "gauge_ram");
    assert_eq!(ram.value, Some(250));
    assert_eq!(ram.sublabel.as_deref(), Some("25%"));

    cancel.cancel();
    let _ = telemetry_task.await;
    let _ = session_task.await;
}

#[tokio::test]
async fn test_4_pomodoro_starter_lua_script_loads_and_toggles_on_deck_press() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let scripts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(scripts_dir.clone());
    let bridge = Arc::new(HubLuaBridge::new(Arc::clone(&state)));
    let supervisor = Arc::new(LuaSupervisor::spawn(cfg, bridge).expect("spawn lua"));
    let reports = cyd_hub::load_scripts_from_dir(&supervisor, &scripts_dir)
        .await
        .expect("load scripts dir");
    assert!(
        reports.iter().any(|r| r.script_id == "pomodoro"),
        "expected scripts/pomodoro.lua to load cleanly: {reports:?}"
    );
    state.attach_lua_supervisor(Arc::clone(&supervisor), &reports);

    let (hub_stream, dev_stream) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x49u8; 32]).await;

    // 1. First press starts the 25-minute focus sprint.
    deck.send_payload(Payload::InputEvent(cyd_protocol::InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "btn_focus_pomo".to_owned(),
        kind: cyd_protocol::InputKind::Press,
        value: None,
    }))
    .await;

    let mut saw_start_patch = false;
    let mut saw_start_toast = false;
    for _ in 0..8 {
        match deck.recv_envelope().await.payload {
            Payload::WidgetPatch(p) => {
                if p.deltas.iter().any(|d| {
                    d.widget_id == "btn_focus_pomo"
                        && d.label.as_deref() == Some("25:00")
                        && d.sublabel.as_deref() == Some("Focusing")
                        && d.active == Some(true)
                }) {
                    saw_start_patch = true;
                }
            }
            Payload::Toast(t) if t.message.contains("Focus sprint started") => {
                saw_start_toast = true;
            }
            _ => {}
        }
        if saw_start_patch && saw_start_toast {
            break;
        }
    }
    assert!(saw_start_patch && saw_start_toast);

    // 2. Second press pauses the sprint and updates button color/sublabel + toast.
    deck.send_payload(Payload::InputEvent(cyd_protocol::InputEvent {
        event_id: 2,
        scene_revision: 1,
        widget_id: "btn_focus_pomo".to_owned(),
        kind: cyd_protocol::InputKind::Press,
        value: None,
    }))
    .await;

    let mut saw_pause_patch = false;
    let mut saw_pause_toast = false;
    for _ in 0..8 {
        match deck.recv_envelope().await.payload {
            Payload::WidgetPatch(p) => {
                if p.deltas.iter().any(|d| {
                    d.widget_id == "btn_focus_pomo"
                        && d.sublabel.as_deref() == Some("Paused")
                        && d.active == Some(false)
                }) {
                    saw_pause_patch = true;
                }
            }
            Payload::Toast(t) if t.message.contains("Pomodoro paused") => {
                saw_pause_toast = true;
            }
            _ => {}
        }
        if saw_pause_patch && saw_pause_toast {
            break;
        }
    }
    assert!(saw_pause_patch && saw_pause_toast);

    state.detach_lua_supervisor();
    if let Ok(owned) = Arc::try_unwrap(supervisor) {
        owned.shutdown().await;
    }
    cancel.cancel();
    let _ = session_task.await;
}
