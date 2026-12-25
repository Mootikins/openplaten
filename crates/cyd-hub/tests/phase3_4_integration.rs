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
    ActiveTransport, AssetAck, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, Envelope, HandshakeTranscript, Hello, HelloAck, Lane, PROTOCOL_VERSION,
    Payload, Psk, SceneApplied, UsbCobsCodec, compute_transcript_mac, decode_envelope,
    encode_envelope, verify_transcript_mac,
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

    #[allow(clippy::too_many_lines)]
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
                Payload::SceneCommit(commit) => break commit.rev,
                _ => {}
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

    let mut saw_bar_cpu = false;
    let mut saw_lbl_cpu = false;
    let mut saw_bar_ram = false;
    let mut saw_lbl_ram = false;
    let mut saw_clock_time = false;
    let mut saw_clock_date = false;

    for _ in 0..10 {
        if let Payload::WidgetPatch(patch) = deck.recv_envelope().await.payload {
            assert_eq!(patch.base_rev, 1);
            // Absent legacy gauge IDs must NOT be emitted on the new composite default scene.
            assert!(
                !patch
                    .deltas
                    .iter()
                    .any(|d| d.widget_id == "gauge_cpu" || d.widget_id == "gauge_ram"),
                "absent legacy gauge IDs must not be emitted: {:?}",
                patch.deltas
            );
            for d in &patch.deltas {
                match d.widget_id.as_str() {
                    "bar_cpu" => {
                        assert_eq!(d.value, Some(125));
                        saw_bar_cpu = true;
                    }
                    "lbl_cpu" => {
                        assert_eq!(d.label.as_deref(), Some("12%"));
                        saw_lbl_cpu = true;
                    }
                    "bar_ram" => {
                        assert_eq!(d.value, Some(250));
                        saw_bar_ram = true;
                    }
                    "lbl_ram" => {
                        assert_eq!(d.label.as_deref(), Some("25%"));
                        saw_lbl_ram = true;
                    }
                    "clock_time" => {
                        let time_str = d.label.as_deref().expect("clock_time label");
                        assert_eq!(time_str.len(), 5, "expected HH:MM, got `{time_str}`");
                        assert_eq!(&time_str[2..3], ":");
                        saw_clock_time = true;
                    }
                    "clock_date" => {
                        let date_str = d.label.as_deref().expect("clock_date label");
                        assert!(
                            date_str.contains(", ") && date_str.is_ascii(),
                            "expected ASCII `Day, Mon D` format, got `{date_str}`"
                        );
                        saw_clock_date = true;
                    }
                    _ => {}
                }
            }
            if saw_bar_cpu
                && saw_lbl_cpu
                && saw_bar_ram
                && saw_lbl_ram
                && saw_clock_time
                && saw_clock_date
            {
                break;
            }
        }
    }
    assert!(
        saw_bar_cpu
            && saw_lbl_cpu
            && saw_bar_ram
            && saw_lbl_ram
            && saw_clock_time
            && saw_clock_date
    );

    cancel.cancel();
    let _ = telemetry_task.await;
    let _ = session_task.await;
}

#[tokio::test]
async fn test_3c_local_clock_ticks_in_hub_mode_with_zero_os_agents() {
    // Empty TargetRegistry simulates `--mode hub` before any remote OS Agent connects.
    let targets = Arc::new(TargetRegistry::new());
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
    deck.authenticate_and_drain_scene([0x49u8; 32]).await;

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
    let time_delta = patch
        .deltas
        .iter()
        .find(|d| d.widget_id == "clock_time")
        .expect("clock_time delta in hub mode");
    let date_delta = patch
        .deltas
        .iter()
        .find(|d| d.widget_id == "clock_date")
        .expect("clock_date delta in hub mode");
    assert_eq!(time_delta.label.as_deref().map(str::len), Some(5));
    assert!(
        date_delta
            .label
            .as_deref()
            .is_some_and(|s| s.contains(", ") && s.is_ascii())
    );

    cancel.cancel();
    let _ = telemetry_task.await;
    let _ = session_task.await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_3b_telemetry_patch_loop_still_patches_legacy_gauge_and_media_card_scenes() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    local
        .executor()
        .backend()
        .set_now_playing(Some(cyd_agent::NowPlayingInfo {
            title: "Legacy Track".to_owned(),
            artist: "Legacy Artist".to_owned(),
            album: String::new(),
            is_playing: true,
            thumbnail_bytes: None,
            position_ms: None,
            duration_ms: None,
        }));
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);

    // Construct a legacy scene containing gauge_cpu, gauge_ram, and media_now_playing ONLY.
    let mut legacy_scene = default_phase1b_scene();
    legacy_scene.tabs[0].widgets = vec![
        cyd_hub::WidgetDef {
            id: "gauge_cpu".to_owned(),
            kind: cyd_hub::WidgetKind::Gauge,
            label: "CPU".to_owned(),
            sublabel: Some("0%".to_owned()),
            row: 0,
            col: 0,
            row_span: 1,
            col_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x0022_C55E),
            min_value: Some(0),
            max_value: Some(1000),
            value: Some(0),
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
        },
        cyd_hub::WidgetDef {
            id: "gauge_ram".to_owned(),
            kind: cyd_hub::WidgetKind::Gauge,
            label: "RAM".to_owned(),
            sublabel: Some("0%".to_owned()),
            row: 0,
            col: 1,
            row_span: 1,
            col_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00A8_55F7),
            min_value: Some(0),
            max_value: Some(1000),
            value: Some(0),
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
        },
        cyd_hub::WidgetDef {
            id: "media_now_playing".to_owned(),
            kind: cyd_hub::WidgetKind::MediaCard,
            label: "Nothing Playing".to_owned(),
            sublabel: Some("Windows Media".to_owned()),
            row: 1,
            col: 0,
            row_span: 2,
            col_span: 2,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00F8_FAFC),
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
        },
    ];
    let state = make_hub_state(targets);
    state.set_scene(legacy_scene).expect("valid legacy scene");

    let (hub_stream, dev_stream) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut deck = MockDeck::new(dev_stream);
    deck.authenticate_and_drain_scene([0x43u8; 32]).await;

    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.clone(),
    );

    let mut saw_legacy_cpu = false;
    let mut saw_legacy_ram = false;
    let mut saw_legacy_media = false;
    for _ in 0..15 {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            for d in &p.deltas {
                assert!(
                    !matches!(
                        d.widget_id.as_str(),
                        "bar_cpu"
                            | "lbl_cpu"
                            | "bar_ram"
                            | "lbl_ram"
                            | "media_title"
                            | "clock_date"
                    ),
                    "absent composite sub-node `{}` must not be emitted on legacy scene",
                    d.widget_id
                );
                if d.widget_id == "gauge_cpu" && d.value == Some(125) {
                    saw_legacy_cpu = true;
                }
                if d.widget_id == "gauge_ram" && d.value == Some(250) {
                    saw_legacy_ram = true;
                }
                if d.widget_id == "media_now_playing"
                    && d.label.as_deref() == Some("Legacy Track")
                    && d.sublabel.as_deref() == Some("Legacy Artist")
                {
                    saw_legacy_media = true;
                }
            }
            if saw_legacy_cpu && saw_legacy_ram && saw_legacy_media {
                break;
            }
        }
    }
    assert!(saw_legacy_cpu && saw_legacy_ram && saw_legacy_media);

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

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_5_slider_move_and_slider_end_dispatch_to_quick_mixer_lua_handler() {
    let targets = Arc::new(TargetRegistry::new());
    let local = make_mock_target("local");
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);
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
        reports.iter().any(|r| r.script_id == "quick_mixer"),
        "expected scripts/quick_mixer.lua to load cleanly"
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
    deck.authenticate_and_drain_scene([0x55u8; 32]).await;

    // 1. SliderMove on `qm_slider` (no Hub VolumeSlider action!) dispatches to Lua `qm_slider`,
    //    sets OS volume to 720, patches `qm_level` to "72%", and does NOT self-patch `qm_slider`.
    deck.send_payload(Payload::InputEvent(cyd_protocol::InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "qm_slider".to_owned(),
        kind: cyd_protocol::InputKind::SliderMove,
        value: Some(720),
    }))
    .await;

    let mut saw_level_72 = false;
    let mut saw_slider_self_patch = false;
    for _ in 0..5 {
        if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(250), async {
            Ok::<_, ()>(deck.recv_envelope().await)
        })
        .await
            && let Payload::WidgetPatch(p) = env.payload
        {
            for d in &p.deltas {
                if d.widget_id == "qm_level" && d.label.as_deref() == Some("72%") {
                    saw_level_72 = true;
                }
                if d.widget_id == "qm_slider" {
                    saw_slider_self_patch = true;
                }
            }
            if saw_level_72 {
                break;
            }
        }
    }
    assert!(
        saw_level_72,
        "expected qm_slider SliderMove to patch qm_level to 72%"
    );
    assert!(
        !saw_slider_self_patch,
        "qm_slider must not self-patch during drag"
    );
    assert!(
        local.executor().backend().events().iter().any(|e| matches!(
            e,
            MockEvent::VolumeSet {
                target: cyd_agent::VolumeTarget::Master,
                level_0_to_1000: 720
            }
        )),
        "expected Lua qm_slider handler to set master volume to 720"
    );

    // 2. SliderEnd on `qm_slider` also dispatches cleanly to Lua (value 880 -> "88%").
    deck.send_payload(Payload::InputEvent(cyd_protocol::InputEvent {
        event_id: 2,
        scene_revision: 1,
        widget_id: "qm_slider".to_owned(),
        kind: cyd_protocol::InputKind::SliderEnd,
        value: Some(880),
    }))
    .await;

    let mut saw_level_88 = false;
    for _ in 0..5 {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload
            && p.deltas
                .iter()
                .any(|d| d.widget_id == "qm_level" && d.label.as_deref() == Some("88%"))
        {
            saw_level_88 = true;
            break;
        }
    }
    assert!(saw_level_88, "expected SliderEnd to patch qm_level to 88%");

    // 3. Pressing `qm_25` preset button patches BOTH `qm_slider` (250) and `qm_level` ("25%").
    deck.send_payload(Payload::InputEvent(cyd_protocol::InputEvent {
        event_id: 3,
        scene_revision: 1,
        widget_id: "qm_25".to_owned(),
        kind: cyd_protocol::InputKind::Press,
        value: None,
    }))
    .await;

    let mut saw_slider_250 = false;
    let mut saw_level_25 = false;
    for _ in 0..6 {
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload {
            for d in &p.deltas {
                if d.widget_id == "qm_slider" && d.value == Some(250) {
                    saw_slider_250 = true;
                }
                if d.widget_id == "qm_level" && d.label.as_deref() == Some("25%") {
                    saw_level_25 = true;
                }
            }
            if saw_slider_250 && saw_level_25 {
                break;
            }
        }
    }
    assert!(saw_slider_250 && saw_level_25);

    state.detach_lua_supervisor();
    if let Ok(owned) = Arc::try_unwrap(supervisor) {
        owned.shutdown().await;
    }
    cancel.cancel();
    let _ = session_task.await;
}
