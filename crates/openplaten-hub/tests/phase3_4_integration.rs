//! Integration tests for Phase 1B/3/4 wiring in `openplaten-hub`:
//! - Static Config SPA serving (`GET /`, `GET /assets/*`) with loopback `Host` enforcement
//!   and strict Bearer protection retained on `/api/v1/*`
//! - `HubLuaBridge` + `LuaSupervisor` executing Lua timers & widget handlers without `StaleContext`
//!   and pushing `WidgetPatch` + `Toast` frames to connected mock decks
//! - Live host telemetry `WidgetPatch` loop pushing `gauge_cpu` and `gauge_ram` deltas

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use openplaten_agent::{
    AgentExecutor, Capability, CapabilityPolicy, MediaCmd, MockEvent, MockOsBackend, TargetOs,
};
use openplaten_hub::{
    ApiToken, HubConfig, HubLuaBridge, HubState, LocalAgentTarget, PairedDevice, TargetAgent,
    TargetRegistry, build_router_with_port, default_phase1b_scene, run_deck_session,
    spawn_telemetry_patch_loop,
};
use openplaten_lua::{InteractionMeta, LuaRuntimeConfig, LuaSupervisor};
use openplaten_protocol::{
    ActiveTransport, AssetAck, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, Envelope, HandshakeTranscript, Hello, HelloAck, Lane, PROTOCOL_VERSION,
    Payload, Psk, SceneApplied, UsbCobsCodec, compute_transcript_mac, decode_envelope,
    encode_envelope, verify_transcript_mac,
};
use tokio::io::DuplexStream;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TEST_DEVICE_ID: &str = "openplaten-bench-01";
const TEST_PSK_BYTES: &[u8] = b"openplaten-dev-bench-psk-do-not-use-in-prod";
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
    "openplaten-hub-p34".clone_into(&mut config.hub_id);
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
async fn test_1_control_api_enforces_loopback_host_and_bearer_auth() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);
    let router = build_router_with_port(state, Some(4170));

    // 1. Forged `Host: evil.com` MUST be rejected with 403 Forbidden.
    let evil_resp = send_get(&router, "/api/v1/health", "evil.com", Some(TEST_API_TOKEN)).await;
    assert_eq!(evil_resp.status(), StatusCode::FORBIDDEN);

    // 2. `/api/v1/health` requires Bearer token (401 without token, 200 with token).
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
    for _ in 0..10 {
        if let Payload::WidgetPatch(patch) = deck.recv_envelope().await.payload
            && patch.deltas.iter().any(|d| d.widget_id == "gauge_cpu")
        {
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
        if let Payload::WidgetPatch(p) = deck.recv_envelope().await.payload
            && p.deltas.iter().any(|d| d.widget_id == "clock_time")
        {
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
        .set_now_playing(Some(openplaten_agent::NowPlayingInfo {
            title: "Legacy Track".to_owned(),
            artist: "Legacy Artist".to_owned(),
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
    targets.register(Arc::clone(&local) as Arc<dyn TargetAgent>);

    // Construct a legacy scene containing gauge_cpu, gauge_ram, and media_now_playing ONLY.
    let mut legacy_scene = default_phase1b_scene();
    legacy_scene.tabs[0].widgets = vec![
        openplaten_hub::WidgetDef {
            id: "gauge_cpu".to_owned(),
            kind: openplaten_hub::WidgetKind::Gauge,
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
        openplaten_hub::WidgetDef {
            id: "gauge_ram".to_owned(),
            kind: openplaten_hub::WidgetKind::Gauge,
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
        openplaten_hub::WidgetDef {
            id: "media_now_playing".to_owned(),
            kind: openplaten_hub::WidgetKind::MediaCard,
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
#[allow(clippy::too_many_lines)]
async fn test_4_pomodoro_starter_lua_script_loads_and_toggles_on_deck_press() {
    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);

    let scripts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(scripts_dir.clone());
    let bridge = Arc::new(HubLuaBridge::new(Arc::clone(&state)));
    let supervisor = Arc::new(LuaSupervisor::spawn(cfg, bridge).expect("spawn lua"));
    let reports = openplaten_hub::load_scripts_from_dir(&supervisor, &scripts_dir)
        .await
        .expect("load scripts dir");
    let init_report = reports
        .iter()
        .find(|r| r.script_id == "init")
        .expect("expected modular scripts/init.lua to load cleanly");
    assert_eq!(
        init_report
            .handler_sources
            .get("btn_focus_pomo")
            .map(String::as_str),
        Some("components/pomodoro.lua"),
        "expected btn_focus_pomo to be attributed to components/pomodoro.lua"
    );
    state.attach_lua_supervisor(Arc::clone(&supervisor), &reports);
    assert_eq!(
        state
            .live_state_snapshot()
            .lua_handlers
            .get("btn_focus_pomo"),
        Some(&vec!["components/pomodoro.lua".to_owned()])
    );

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
    deck.send_payload(Payload::InputEvent(openplaten_protocol::InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "btn_focus_pomo".to_owned(),
        kind: openplaten_protocol::InputKind::Press,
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
    deck.send_payload(Payload::InputEvent(openplaten_protocol::InputEvent {
        event_id: 2,
        scene_revision: 1,
        widget_id: "btn_focus_pomo".to_owned(),
        kind: openplaten_protocol::InputKind::Press,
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
    let reports = openplaten_hub::load_scripts_from_dir(&supervisor, &scripts_dir)
        .await
        .expect("load scripts dir");
    let init_report = reports
        .iter()
        .find(|r| r.script_id == "init")
        .expect("expected modular scripts/init.lua to load cleanly");
    assert_eq!(
        init_report
            .handler_sources
            .get("qm_slider")
            .map(String::as_str),
        Some("components/quick_mixer.lua"),
        "expected qm_slider to be attributed to components/quick_mixer.lua"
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
    deck.send_payload(Payload::InputEvent(openplaten_protocol::InputEvent {
        event_id: 1,
        scene_revision: 1,
        widget_id: "qm_slider".to_owned(),
        kind: openplaten_protocol::InputKind::SliderMove,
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
                target: openplaten_agent::VolumeTarget::Master,
                level_0_to_1000: 720
            }
        )),
        "expected Lua qm_slider handler to set master volume to 720"
    );

    // 2. SliderEnd on `qm_slider` also dispatches cleanly to Lua (value 880 -> "88%").
    deck.send_payload(Payload::InputEvent(openplaten_protocol::InputEvent {
        event_id: 2,
        scene_revision: 1,
        widget_id: "qm_slider".to_owned(),
        kind: openplaten_protocol::InputKind::SliderEnd,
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
    deck.send_payload(Payload::InputEvent(openplaten_protocol::InputEvent {
        event_id: 3,
        scene_revision: 1,
        widget_id: "qm_25".to_owned(),
        kind: openplaten_protocol::InputKind::Press,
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

async fn scripts_api_call(
    router: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<String>,
) -> (StatusCode, serde_json::Value) {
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
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_6_scripts_crud_and_transactional_hot_reload_api() {
    let tmp_root = std::env::temp_dir().join(format!(
        "openplaten-scripts-api-test-{}",
        uuid::Uuid::new_v4()
    ));
    let scripts_dir = tmp_root.join("scripts");
    std::fs::create_dir_all(scripts_dir.join("components")).expect("mkdir components");
    std::fs::create_dir_all(scripts_dir.join("lib")).expect("mkdir lib");

    // Place a secret file outside `scripts_dir` to verify path-traversal rejection.
    std::fs::write(tmp_root.join("secret.lua"), "return 'do_not_leak'").expect("write secret");

    // Seed modular scripts dir (`init.lua` + `components/pomodoro.lua`).
    std::fs::write(
        scripts_dir.join("init.lua"),
        "-- Entry\nrequire(\"components.pomodoro\")\n",
    )
    .expect("write init.lua");
    std::fs::write(
        scripts_dir.join("components").join("pomodoro.lua"),
        r#"
            deck:on("btn_focus_pomo", function(ctx)
                return { version = 1 }
            end)
            deck:every(1000, { name = "pomo_tick" }, function(ctx) end)
        "#,
    )
    .expect("write components/pomodoro.lua");

    let targets = Arc::new(TargetRegistry::new());
    targets.register(make_mock_target("local") as Arc<dyn TargetAgent>);
    let state = make_hub_state(targets);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 0. Before scripts_dir is configured: GET /api/v1/scripts reports scripts_dir_configured=false.
    let (st, uncfg) = scripts_api_call(&router, Method::GET, "/api/v1/scripts", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(uncfg["scripts_dir_configured"], false);
    assert_eq!(uncfg["has_init_lua"], false);
    assert_eq!(uncfg["scripts"], serde_json::json!([]));

    // Wire scripts_dir + LuaSupervisor.
    state.set_scripts_dir(Some(scripts_dir.clone()));
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(scripts_dir.clone());
    let bridge = Arc::new(HubLuaBridge::new(Arc::clone(&state)));
    let supervisor = Arc::new(LuaSupervisor::spawn(cfg, bridge).expect("spawn lua"));
    let (reports, errors) =
        openplaten_hub::load_scripts_from_dir_with_errors(&supervisor, &scripts_dir)
            .await
            .expect("load scripts");
    state.attach_lua_supervisor_with_errors(Arc::clone(&supervisor), &reports, errors);

    // 1. GET /api/v1/scripts lists init.lua + components/pomodoro.lua with handlers & timers.
    let (st, list_json) = scripts_api_call(&router, Method::GET, "/api/v1/scripts", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list_json["scripts_dir_configured"], true);
    assert_eq!(list_json["has_init_lua"], true);
    let scripts_arr = list_json["scripts"].as_array().expect("scripts array");
    let pomo_entry = scripts_arr
        .iter()
        .find(|s| s["path"] == "components/pomodoro.lua")
        .expect("components/pomodoro.lua entry");
    assert_eq!(pomo_entry["kind"], "component");
    assert_eq!(pomo_entry["loaded"], true);
    assert_eq!(
        pomo_entry["handlers"],
        serde_json::json!(["btn_focus_pomo"])
    );
    assert_eq!(pomo_entry["timers"], 1);
    assert!(pomo_entry["error"].is_null());

    // 2. GET /api/v1/scripts/components/pomodoro.lua returns source content.
    let (st, read_json) = scripts_api_call(
        &router,
        Method::GET,
        "/api/v1/scripts/components/pomodoro.lua",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(read_json["path"], "components/pomodoro.lua");
    assert!(
        read_json["content"]
            .as_str()
            .is_some_and(|c| c.contains("btn_focus_pomo"))
    );

    // 3. Path traversal & invalid paths MUST be rejected (400/403).
    for bad_uri in [
        "/api/v1/scripts/../secret.lua",
        "/api/v1/scripts/..%2Fsecret.lua",
        "/api/v1/scripts/components/../../secret.lua",
        "/api/v1/scripts/components/not_lua.txt",
        "/api/v1/scripts/evil/foo.lua",
    ] {
        let (bad_st, _) = scripts_api_call(&router, Method::GET, bad_uri, None).await;
        assert!(
            matches!(bad_st, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
            "expected 400/403 for `{bad_uri}`, got {bad_st}"
        );
    }

    // 4. PUT /api/v1/scripts/components/custom.lua + update init.lua -> live hot-reload!
    let custom_v1 = r#"
        deck:on("btn_custom_live", function(ctx)
            return { status = "v1_live" }
        end)
    "#;
    let (st, put_custom) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/components/custom.lua",
        Some(serde_json::json!({ "content": custom_v1 }).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "put custom v1 failed: {put_custom}");
    assert_eq!(put_custom["path"], "components/custom.lua");
    assert_eq!(put_custom["saved"], true);

    let init_v2 = "-- Entry\nrequire(\"components.pomodoro\")\nrequire(\"components.custom\")\n";
    let (st, put_init) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/init.lua",
        Some(serde_json::json!({ "content": init_v2 }).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "put init v2 failed: {put_init}");
    assert_eq!(put_init["reloaded"], true);

    // Verify `btn_custom_live` is live in supervisor AND attributed in live-state!
    let out_v1 = supervisor
        .invoke_widget_event(
            "init",
            "btn_custom_live",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_custom_live v1");
    assert_eq!(
        out_v1.value,
        Some(serde_json::json!({ "status": "v1_live" }))
    );
    assert_eq!(
        state
            .live_state_snapshot()
            .lua_handlers
            .get("btn_custom_live"),
        Some(&vec!["components/custom.lua".to_owned()])
    );

    // 5. PUT broken Lua syntax to components/custom.lua -> 422 AND previous live generation kept!
    let custom_broken = "deck:on(\"btn_custom_live\", function(ctx)\n    return {{{ broken\nend)\n";
    let (st, err_json) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/components/custom.lua",
        Some(serde_json::json!({ "content": custom_broken }).to_string()),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNPROCESSABLE_ENTITY,
        "expected 422 on syntax error, got: {err_json}"
    );
    assert_eq!(err_json["error"], "lua_reload_failed");
    assert_eq!(err_json["saved"], true);
    assert_eq!(err_json["previous_generation_kept"], true);
    assert!(err_json["line"].as_u64().is_some());

    // Confirm previous live generation still executes v1 cleanly!
    let out_still_v1 = supervisor
        .invoke_widget_event(
            "init",
            "btn_custom_live",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("previous live generation must keep running");
    assert_eq!(
        out_still_v1.value,
        Some(serde_json::json!({ "status": "v1_live" }))
    );

    // 6. Fix syntax via PUT components/custom.lua -> 200 OK & live hot-reload switches to v2!
    let custom_v2 = r#"
        deck:on("btn_custom_live", function(ctx)
            return { status = "v2_reloaded" }
        end)
    "#;
    let (st, put_v2) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/components/custom.lua",
        Some(serde_json::json!({ "content": custom_v2 }).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "put custom v2 failed: {put_v2}");
    assert_eq!(put_v2["saved"], true);
    assert_eq!(put_v2["reloaded"], true);
    assert_eq!(put_v2["handlers"], serde_json::json!(["btn_custom_live"]));

    let out_v2 = supervisor
        .invoke_widget_event(
            "init",
            "btn_custom_live",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_custom_live v2");
    assert_eq!(
        out_v2.value,
        Some(serde_json::json!({ "status": "v2_reloaded" }))
    );

    // 7. Reject binary bytecode & NUL bytes in PUT content.
    let (st_bin, _) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/components/evil.lua",
        Some(serde_json::json!({ "content": "\u{001b}Lua54" }).to_string()),
    )
    .await;
    assert_eq!(st_bin, StatusCode::BAD_REQUEST);

    let (st_nul, _) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/components/evil.lua",
        Some(serde_json::json!({ "content": "local a = 1\u{0000}" }).to_string()),
    )
    .await;
    assert_eq!(st_nul, StatusCode::BAD_REQUEST);

    // 8. DELETE /api/v1/scripts/init.lua MUST be refused (400).
    let (st_del_init, _) =
        scripts_api_call(&router, Method::DELETE, "/api/v1/scripts/init.lua", None).await;
    assert_eq!(st_del_init, StatusCode::BAD_REQUEST);

    // Remove require from init.lua, then DELETE components/custom.lua cleanly.
    let init_v3 = "-- Entry\nrequire(\"components.pomodoro\")\n";
    let (st, _) = scripts_api_call(
        &router,
        Method::PUT,
        "/api/v1/scripts/init.lua",
        Some(serde_json::json!({ "content": init_v3 }).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, del_custom) = scripts_api_call(
        &router,
        Method::DELETE,
        "/api/v1/scripts/components/custom.lua",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del_custom["deleted"], true);
    assert!(!scripts_dir.join("components").join("custom.lua").exists());

    // 9. POST /api/v1/scripts/reload reloads all scripts from disk and returns updated list.
    let (st, reload_json) =
        scripts_api_call(&router, Method::POST, "/api/v1/scripts/reload", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reload_json["scripts_dir_configured"], true);
    assert_eq!(reload_json["has_init_lua"], true);
    assert!(
        !reload_json["scripts"]
            .as_array()
            .expect("scripts array")
            .iter()
            .any(|s| s["path"] == "components/custom.lua")
    );

    state.detach_lua_supervisor();
    if let Ok(owned) = Arc::try_unwrap(supervisor) {
        owned.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&tmp_root);
}
