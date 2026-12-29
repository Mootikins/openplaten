//! Phase 0, 1, and 2 regression & integration test suite:
//! - Sanitized `9×5` layout regression fixture (two media players + `sys_monitor` + `volume_strip`
//!   + `4×5` tall player with legacy `media_title_2`/`media_art_2`/`media_prog_2`/`btn_play_pause_2`
//!     auto-heal + explicit `bind` overrides + `lua:<key>` fan-out + per-deck `deck.battery_pct` /
//!     `deck.wifi_rssi` isolation)
//! - Dynamic album art bucket sizing (`96` / `160` / `256` px RGB565) + cache re-transcode on box
//!   resize + per-target fallback icon restoration on playback stop
//! - Authenticated `GET /api/v1/live-state` snapshot verification
//! - Atomic `POST /api/v1/meta-widgets/{id}/sync-instances` (position/span preservation,
//!   `template_node_ids` remapping, orphan-free `scene.actions` reconciliation, icon resolution,
//!   disk persistence, and live deck scene push)
//! - Canonical wire CBOR roundtrip for `wire_node` keys `17..=26` and `wire_widget` keys `15..=17`
//!   plus 0-byte overhead when omitted/default.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use openplaten_agent::{
    ActionContext, AgentCommand, AgentError, AgentResponse, Capability, CapabilityMap,
    CapabilityState, HostStats, HotkeyMode, KeyCode, LogicalKey, MediaCmd, NowPlayingInfo,
    VolumeState, VolumeTarget,
};
use openplaten_hub::{
    ApiToken, ButtonAction, CompositeNode, CompositeNodeKind, DataBinding, FlexAlignCross,
    FlexAlignMain, HubConfig, HubLuaBridge, HubState, HubStore, IconPos, IconSpec, ImageFit,
    LAYOUT_FLAG_SCROLL_TEXT, LAYOUT_FLAG_SQUARE, LiveStateSnapshot, MetaWidgetSource,
    MetaWidgetTemplate, PairedDevice, SceneDocument, SyncInstancesResponse, TabDef, TabScope,
    TargetAgent, TargetRegistry, TextAlign, WidgetDef, WidgetKind, build_router_with_port,
    builtin_media_player_template, builtin_sys_monitor_template, builtin_volume_strip_template,
    decode_wire_scene_cbor, default_phase1b_scene, encode_scene_cbor, instantiate_template,
    optimal_album_art_dim_for_scene, run_deck_session, spawn_telemetry_patch_loop,
};
use openplaten_lua::{LuaHostBridge, LuaRuntimeConfig, LuaSupervisor};
use openplaten_protocol::{
    ActiveTransport, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT, DisplayState, Envelope,
    HandshakeTranscript, Hello, Lane, MeasurementSource, PROTOCOL_VERSION, Payload, PowerTelemetry,
    Psk, SceneApplied, Telemetry, UsbCobsCodec, WidgetDelta, compute_transcript_mac,
    decode_envelope, encode_envelope,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TEST_API_TOKEN: &str = "phase012-regression-test-token-0123456789";
const TEST_PSK: &str = "phase012-regression-psk-0123456789abcdef";

struct MockTelemetryAgent {
    id: String,
    stats: AsyncMutex<HostStats>,
    volume: AsyncMutex<VolumeState>,
    now_playing: AsyncMutex<Option<NowPlayingInfo>>,
}

impl MockTelemetryAgent {
    fn new(id: &str, name: &str, np: Option<NowPlayingInfo>) -> Self {
        Self {
            id: id.to_owned(),
            stats: AsyncMutex::new(HostStats {
                cpu_usage_percent: 37.4,
                memory_used_bytes: 17_179_869_184,  // 16.0 GiB
                memory_total_bytes: 34_359_738_368, // 32.0 GiB (50%)
                uptime_secs: 3600,
                hostname: Some(name.to_owned()),
                os_name: Some("Windows".to_owned()),
                desktop_locked: false,
                mic_muted: Some(false),
                foreground_app: Some("Code".to_owned()),
                foreground_title: Some("OpenPlaten".to_owned()),
            }),
            volume: AsyncMutex::new(VolumeState {
                level_0_to_1000: Some(640),
                muted: Some(false),
            }),
            now_playing: AsyncMutex::new(np),
        }
    }
}

impl TargetAgent for MockTelemetryAgent {
    fn target_id(&self) -> &str {
        &self.id
    }

    fn is_online(&self) -> bool {
        true
    }

    fn target_session(&self) -> u64 {
        1
    }

    fn capabilities(&self) -> Pin<Box<dyn Future<Output = CapabilityMap> + Send + '_>> {
        Box::pin(async {
            let mut caps = BTreeMap::new();
            caps.insert(Capability::MediaControl, CapabilityState::Available);
            caps.insert(Capability::VolumeControl, CapabilityState::Available);
            caps.insert(Capability::HealthTelemetry, CapabilityState::Available);
            caps
        })
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ActionContext,
        cmd: AgentCommand,
    ) -> Pin<Box<dyn Future<Output = Result<AgentResponse, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            match cmd {
                AgentCommand::GetStats => Ok(AgentResponse::Stats(self.stats.lock().await.clone())),
                AgentCommand::GetMasterVolume => {
                    Ok(AgentResponse::Volume(*self.volume.lock().await))
                }
                AgentCommand::GetNowPlaying => Ok(AgentResponse::NowPlaying(
                    self.now_playing.lock().await.clone(),
                )),
                _ => Ok(AgentResponse::Ack),
            }
        })
    }

    fn release_session(
        &self,
        _session_id: u64,
    ) -> Pin<Box<dyn Future<Output = Result<usize, AgentError>> + Send + '_>> {
        Box::pin(async { Ok(0) })
    }

    fn release_all(&self) -> Pin<Box<dyn Future<Output = Result<usize, AgentError>> + Send + '_>> {
        Box::pin(async { Ok(0) })
    }
}

fn blank_node(kind: CompositeNodeKind, parent_idx: Option<i16>) -> CompositeNode {
    CompositeNode {
        kind,
        parent_idx,
        id: None,
        text: None,
        bg_rgb: None,
        fg_rgb: None,
        grow: None,
        w_px: None,
        h_px: None,
        gap_px: None,
        pad_px: None,
        font_size: None,
        vertical: None,
        value: None,
        min_value: None,
        max_value: None,
        img_hash16: None,
        icon: None,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        active_fg_rgb: None,
        align_main: None,
        align_cross: None,
        text_align: None,
        image_fit: None,
        radius_px: None,
        border_px: None,
        border_rgb: None,
        pad_x_px: None,
        pad_y_px: None,
        square: None,
        scroll_text: None,
        max_lines: None,
        icon_pos: None,
        bind: None,
    }
}

fn make_test_cover_svg(width: u32, height: u32, hex_color: &str) -> Vec<u8> {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}">
            <rect width="{width}" height="{height}" fill="{hex_color}"/>
            <circle cx="{cx}" cy="{cy}" r="{r}" fill="#ffffff"/>
        </svg>"##,
        cx = width / 2,
        cy = height / 2,
        r = width.min(height) / 4,
    )
    .into_bytes()
}

fn make_hub_state_with_store(
    targets: Arc<TargetRegistry>,
    scene: SceneDocument,
    store: Option<Arc<HubStore>>,
) -> Arc<HubState> {
    let mut config = HubConfig::new(ApiToken::new(TEST_API_TOKEN).expect("valid token"));
    "hub-phase012".clone_into(&mut config.hub_id);
    config.paired_devices.push(PairedDevice {
        device_id: "deck-a".to_owned(),
        name: "Desk Deck A".to_owned(),
        psk: Psk::new(TEST_PSK).expect("valid psk"),
    });
    config.paired_devices.push(PairedDevice {
        device_id: "deck-b".to_owned(),
        name: "Desk Deck B".to_owned(),
        psk: Psk::new(TEST_PSK).expect("valid psk"),
    });
    config.deck_ping_interval = Duration::from_secs(30);
    config.deck_idle_read_timeout = Duration::from_secs(60);
    Arc::new(HubState::with_store(config, targets, scene, store).expect("valid hub state"))
}

/// Sanitized `9×5` layout modeled on a real user layout:
/// - Compact `2×2` Media Player (`widget_media_1`) at `(col=0, row=0)` using built-in explicit `bind`
/// - `2×1` System Monitor (`widget_sys`) at `(col=2, row=0)`
/// - `1×2` Volume Strip (`widget_vol`) at `(col=4, row=0)`
/// - `4×5` Tall Media Player (`widget_media_tall`) at `(col=5, row=0)` using legacy copied IDs
///   (`media_title_2`, `media_artist_2`, `media_art_2`, `media_prog_2`, `btn_play_pause_2`) with
///   `bind: None` (verifying legacy auto-heal!) PLUS explicit `bind` nodes (`media.album`,
///   `media.time_elapsed`, `media.time_total`) and flex-growing `square: true` album art (> 160 px
///   => dynamic `256×256` album art bucket!).
/// - Extra telemetry badges for `sys.ram_used_gb`, `host.active_target`, `deck.battery_pct`,
///   `deck.wifi_rssi`, and two `lua:pomo.time` labels.
#[allow(clippy::too_many_lines)]
fn build_9x5_regression_scene() -> SceneDocument {
    let media_tpl = builtin_media_player_template();
    let sys_tpl = builtin_sys_monitor_template();
    let vol_tpl = builtin_volume_strip_template();

    let mut media_1 = instantiate_template(&media_tpl, "widget_media_1", 0, 0);
    media_1.radius_px = Some(14);
    media_1.border_px = Some(1);
    media_1.border_rgb = Some(0x0033_4155);

    let sys_1 = instantiate_template(&sys_tpl, "widget_sys", 0, 2);
    let vol_1 = instantiate_template(&vol_tpl, "widget_vol", 0, 4);

    // Tall 4x5 player with flex-growing square album art (`media_art_2`, bind: None -> auto-heal!)
    // and custom fallback icon (`disc`, 64px) distinct from player 1's `eighth-notes` 40px.
    let tall_nodes = vec![
        // 0: root Col
        CompositeNode {
            gap_px: Some(8),
            pad_x_px: Some(12),
            pad_y_px: Some(12),
            align_main: Some(FlexAlignMain::SpaceBetween),
            align_cross: Some(FlexAlignCross::Stretch),
            ..blank_node(CompositeNodeKind::Col, None)
        },
        // 1: Big flex-growing square album art (no fixed w_px/h_px -> flexes to ~300px -> bucket 256!)
        CompositeNode {
            id: Some("media_art_2".to_owned()),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            icon: Some(IconSpec::with_style("disc", 0x0094_A3B8, 64)),
            image_fit: Some(ImageFit::Cover),
            square: Some(true),
            radius_px: Some(16),
            border_px: Some(2),
            border_rgb: Some(0x0038_BDF8),
            ..blank_node(CompositeNodeKind::Image, Some(0))
        },
        // 2: Legacy copied title (`media_title_2`, bind: None -> auto-heals to `media.title`)
        CompositeNode {
            id: Some("media_title_2".to_owned()),
            text: Some("Nothing Playing".to_owned()),
            h_px: Some(28),
            font_size: Some(24),
            text_align: Some(TextAlign::Center),
            scroll_text: Some(true),
            max_lines: Some(1),
            ..blank_node(CompositeNodeKind::Label, Some(0))
        },
        // 3: Legacy copied artist (`media_artist_2`)
        CompositeNode {
            id: Some("media_artist_2".to_owned()),
            text: Some("Artist".to_owned()),
            h_px: Some(20),
            font_size: Some(16),
            text_align: Some(TextAlign::Center),
            ..blank_node(CompositeNodeKind::Label, Some(0))
        },
        // 4: Explicit `media.album` binding
        CompositeNode {
            id: Some("custom_album_lbl".to_owned()),
            text: Some(String::new()),
            h_px: Some(18),
            font_size: Some(14),
            text_align: Some(TextAlign::Center),
            bind: Some(DataBinding::MediaAlbum),
            ..blank_node(CompositeNodeKind::Label, Some(0))
        },
        // 5: Time row (`media.time_elapsed` + `media_prog_2` + `media.time_total`)
        CompositeNode {
            h_px: Some(20),
            gap_px: Some(6),
            align_cross: Some(FlexAlignCross::Center),
            ..blank_node(CompositeNodeKind::Row, Some(0))
        },
        // 6: Elapsed time
        CompositeNode {
            id: Some("lbl_elapsed".to_owned()),
            text: Some("0:00".to_owned()),
            w_px: Some(44),
            font_size: Some(14),
            bind: Some(DataBinding::MediaTimeElapsed),
            ..blank_node(CompositeNodeKind::Label, Some(5))
        },
        // 7: Legacy copied progress bar (`media_prog_2`)
        CompositeNode {
            id: Some("media_prog_2".to_owned()),
            grow: Some(1),
            h_px: Some(8),
            value: Some(0),
            min_value: Some(0),
            max_value: Some(1000),
            ..blank_node(CompositeNodeKind::Bar, Some(5))
        },
        // 8: Total time
        CompositeNode {
            id: Some("lbl_total".to_owned()),
            text: Some("0:00".to_owned()),
            w_px: Some(44),
            font_size: Some(14),
            text_align: Some(TextAlign::Right),
            bind: Some(DataBinding::MediaTimeTotal),
            ..blank_node(CompositeNodeKind::Label, Some(5))
        },
        // 9: Transport row
        CompositeNode {
            h_px: Some(48),
            gap_px: Some(8),
            ..blank_node(CompositeNodeKind::Row, Some(0))
        },
        // 10: Legacy copied play/pause (`btn_play_pause_2`)
        CompositeNode {
            id: Some("btn_play_pause_2".to_owned()),
            text: Some("Play".to_owned()),
            grow: Some(1),
            bg_rgb: Some(0x0025_63EB),
            icon: Some(IconSpec::with_style("play", 0x00F8_FAFC, 24)),
            active_icon: Some(IconSpec::with_style("pause", 0x00F8_FAFC, 24)),
            icon_pos: Some(IconPos::Top),
            ..blank_node(CompositeNodeKind::Button, Some(9))
        },
    ];

    let tall_player = WidgetDef {
        id: "widget_media_tall".to_owned(),
        kind: WidgetKind::Composite,
        label: "Tall Media Player".to_owned(),
        sublabel: None,
        row: 0,
        col: 5,
        row_span: 5,
        col_span: 4,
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
        radius_px: Some(20),
        border_px: Some(2),
        border_rgb: Some(0x0038_BDF8),
        bind: None,
        nodes: tall_nodes,
        template_id: None,
        template_revision: None,
        template_node_ids: BTreeMap::new(),
    };

    let make_bound_tile = |id: &str, row: u8, col: u8, bind: DataBinding| WidgetDef {
        id: id.to_owned(),
        kind: WidgetKind::Button,
        label: "--".to_owned(),
        sublabel: None,
        row,
        col,
        row_span: 1,
        col_span: 1,
        bg_rgb: Some(0x001E_293B),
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
        bind: Some(bind),
        nodes: Vec::new(),
        template_id: None,
        template_revision: None,
        template_node_ids: BTreeMap::new(),
    };

    let mut actions = BTreeMap::new();
    actions.extend(media_tpl.default_actions);
    actions.extend(sys_tpl.default_actions);
    actions.extend(vol_tpl.default_actions);

    SceneDocument {
        revision: 1,
        name: "Sanitized 9x5 Regression Deck".to_owned(),
        screen_w: 1024,
        screen_h: 600,
        long_press_ms: 500,
        active_tab: "main".to_owned(),
        tabs: vec![TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: TabScope::Global,
            target_id: None,
            cols: 9,
            rows: 5,
            widgets: vec![
                media_1,
                sys_1,
                vol_1,
                tall_player,
                make_bound_tile("tile_ram_gb", 2, 0, DataBinding::SysRamUsedGb),
                make_bound_tile("tile_target", 2, 1, DataBinding::HostActiveTarget),
                make_bound_tile("tile_batt", 2, 2, DataBinding::DeckBatteryPct),
                make_bound_tile("tile_wifi", 2, 3, DataBinding::DeckWifiRssi),
                make_bound_tile(
                    "tile_pomo_a",
                    3,
                    0,
                    DataBinding::LuaState("pomo.time".to_owned()),
                ),
                make_bound_tile(
                    "tile_pomo_b",
                    3,
                    1,
                    DataBinding::LuaState("pomo.time".to_owned()),
                ),
            ],
        }],
        actions,
        theme: Some("nord".to_owned()),
    }
}

#[allow(clippy::too_many_lines)]
async fn perform_mock_deck_handshake(
    device_id: &str,
    stream: tokio::io::DuplexStream,
) -> (
    FramedRead<tokio::io::ReadHalf<tokio::io::DuplexStream>, UsbCobsCodec>,
    FramedWrite<tokio::io::WriteHalf<tokio::io::DuplexStream>, UsbCobsCodec>,
    u64,
) {
    let (rh, wh) = tokio::io::split(stream);
    let mut reader = FramedRead::new(rh, UsbCobsCodec::new());
    let mut writer = FramedWrite::new(wh, UsbCobsCodec::new());

    let psk = Psk::new(TEST_PSK).expect("psk");
    let device_nonce = [0x42u8; 32];
    let boot_id = 999u64;

    let hello = Envelope::new(
        1,
        None,
        Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.to_owned(),
            boot_id,
            fw_version: "0.2.0-test".to_owned(),
            capabilities: 0xFFFF,
            screen_w: 1024,
            screen_h: 600,
            scene_revision: 0,
            scene_hash: None,
            auth_nonce: Some(device_nonce),
            auth_mac: None,
        }),
    );
    writer
        .send(encode_envelope(&hello).expect("encode hello"))
        .await
        .expect("send hello");

    let challenge_bytes = reader
        .next()
        .await
        .expect("challenge frame")
        .expect("challenge ok");
    let challenge_env = decode_envelope(&challenge_bytes).expect("decode challenge");
    let Payload::AuthChallenge(ch) = challenge_env.payload else {
        panic!("expected AuthChallenge, got {:?}", challenge_env.payload);
    };

    let transcript = HandshakeTranscript {
        protocol_version: PROTOCOL_VERSION,
        device_id,
        hub_id: &ch.hub_id,
        boot_id,
        session_id: ch.session_id,
        device_caps: 0xFFFF,
        negotiated_caps: ch.negotiated_caps as u32,
        device_nonce: &device_nonce,
        hub_nonce: &ch.hub_nonce,
    };
    let device_mac =
        compute_transcript_mac(&psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript).expect("mac");

    let resp = Envelope::new(
        2,
        Some(challenge_env.seq),
        Payload::AuthResponse(AuthResponse {
            session_id: ch.session_id,
            device_mac,
        }),
    );
    writer
        .send(encode_envelope(&resp).expect("encode auth resp"))
        .await
        .expect("send auth resp");

    // Drain until SceneCommit (answering AssetPutStart/Commit with AssetAck and granting Bulk
    // credits so all initial icons + scene chunks stream cleanly), then send SceneApplied.
    let mut seq = 3u64;
    let mut bulk_rx_count = 0u32;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), reader.next())
            .await
            .expect("handshake/scene frame timeout")
            .expect("stream open")
            .expect("frame ok");
        let env = decode_envelope(&frame).expect("decode");
        if env.msg_type().lane() == Lane::Bulk && !env.msg_type().is_credit_exempt() {
            bulk_rx_count += 1;
            if bulk_rx_count >= 2 {
                let grant = Envelope::new(
                    seq,
                    Some(env.seq),
                    Payload::CreditGrant(CreditGrant {
                        lane: Lane::Bulk,
                        credits: bulk_rx_count,
                    }),
                );
                seq += 1;
                bulk_rx_count = 0;
                writer
                    .send(encode_envelope(&grant).expect("grant"))
                    .await
                    .expect("send grant");
            }
        }
        match env.payload {
            Payload::AssetPutStart(st) => {
                let ack = Envelope::new(
                    seq,
                    Some(env.seq),
                    Payload::AssetAck(openplaten_protocol::AssetAck {
                        hash16: st.hash16,
                        next_offset: 0,
                        ok: true,
                        err: None,
                    }),
                );
                seq += 1;
                writer
                    .send(encode_envelope(&ack).expect("ack"))
                    .await
                    .expect("send ack");
            }
            Payload::AssetPutCommit(cm) => {
                let ack = Envelope::new(
                    seq,
                    Some(env.seq),
                    Payload::AssetAck(openplaten_protocol::AssetAck {
                        hash16: cm.hash16,
                        next_offset: 0,
                        ok: true,
                        err: None,
                    }),
                );
                seq += 1;
                writer
                    .send(encode_envelope(&ack).expect("ack"))
                    .await
                    .expect("send ack");
            }
            Payload::SceneCommit(cm) => {
                assert!(cm.rev >= 1);
                let applied = Envelope::new(
                    seq,
                    Some(env.seq),
                    Payload::SceneApplied(SceneApplied {
                        rev: cm.rev,
                        ok: true,
                        err: None,
                    }),
                );
                seq += 1;
                writer
                    .send(encode_envelope(&applied).expect("applied"))
                    .await
                    .expect("send applied");
                break;
            }
            _ => {}
        }
    }

    (reader, writer, seq)
}

async fn api_json_request(
    router: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<String>,
    token: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:4170");
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let req = builder
        .body(Body::from(body.unwrap_or_default()))
        .expect("build request");
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[allow(clippy::too_many_lines)]
#[test]
fn wire_cbor_roundtrips_keys_17_to_26_and_15_to_17_with_zero_overhead_when_omitted() {
    let scene = build_9x5_regression_scene();
    scene.validate().expect("9x5 scene must validate");

    // Confirm optimal album art bucket for the 4x5 tall player is 384px!
    assert_eq!(optimal_album_art_dim_for_scene(&scene), 384);

    // Confirm default 2x2 media_player scene stays at 96px bucket!
    let default_scene = default_phase1b_scene();
    assert_eq!(optimal_album_art_dim_for_scene(&default_scene), 96);

    // Confirm medium 140x140 box maps to 160px, 220x220 maps to 256px, and 440x440 maps to 480px!
    let mut med_scene = default_phase1b_scene();
    med_scene.tabs[0].widgets[0].nodes[3].w_px = Some(140);
    med_scene.tabs[0].widgets[0].nodes[3].h_px = Some(140);
    assert_eq!(optimal_album_art_dim_for_scene(&med_scene), 160);
    med_scene.tabs[0].widgets[0].nodes[3].w_px = Some(220);
    med_scene.tabs[0].widgets[0].nodes[3].h_px = Some(220);
    assert_eq!(optimal_album_art_dim_for_scene(&med_scene), 256);
    med_scene.tabs[0].widgets[0].nodes[3].w_px = Some(440);
    med_scene.tabs[0].widgets[0].nodes[3].h_px = Some(440);
    assert_eq!(optimal_album_art_dim_for_scene(&med_scene), 480);

    // Encode & decode full 9x5 scene wire CBOR and assert keys 15..17 and 17..26 roundtrip!
    let (cbor, _sha) = encode_scene_cbor(&scene).expect("encode 9x5 scene");
    let wire = decode_wire_scene_cbor(&cbor).expect("decode 9x5 scene");

    // Widget 3 is `widget_media_tall`: verify widget keys 15..=17
    let tall_w = &wire.tabs[0].widgets[3];
    assert_eq!(tall_w.radius_px, Some(20));
    assert_eq!(tall_w.border_px, Some(2));
    assert_eq!(tall_w.border_rgb, Some(0x0038_BDF8));

    let tall_nodes = tall_w.nodes.as_ref().expect("tall nodes");
    // Root node 0: align_main=SpaceBetween(3), align_cross=Stretch(3), pad_x=12, pad_y=12
    assert_eq!(tall_nodes[0].align_main, Some(3));
    assert_eq!(tall_nodes[0].align_cross, Some(3));
    assert_eq!(tall_nodes[0].pad_x_px, Some(12));
    assert_eq!(tall_nodes[0].pad_y_px, Some(12));
    assert_eq!(tall_nodes[0].layout_flags, None);

    // Node 1 (`media_art_2`): image_fit=Cover(3), radius=16, border=2, border_rgb=0x38BDF8, square=bit0
    assert_eq!(tall_nodes[1].image_fit, Some(3));
    assert_eq!(tall_nodes[1].radius_px, Some(16));
    assert_eq!(tall_nodes[1].border_px, Some(2));
    assert_eq!(tall_nodes[1].border_rgb, Some(0x0038_BDF8));
    assert_eq!(tall_nodes[1].layout_flags, Some(LAYOUT_FLAG_SQUARE));

    // Node 2 (`media_title_2`): text_align=Center(1), scroll_text=bit1, max_lines=1(mode 0)
    assert_eq!(tall_nodes[2].text_align, Some(1));
    assert_eq!(tall_nodes[2].layout_flags, Some(LAYOUT_FLAG_SCROLL_TEXT));

    // Node 10 (`btn_play_pause_2`): icon_pos=Top(1) -> bits 4..5 = 1 << 4 = 0x0010
    assert_eq!(tall_nodes[10].layout_flags, Some(1u16 << 4));

    // Verify default/omitted values incur ZERO CBOR byte overhead
    let mut s_omitted = default_phase1b_scene();
    s_omitted.tabs[0].widgets = vec![WidgetDef {
        id: "w_plain".to_owned(),
        kind: WidgetKind::Composite,
        label: "Plain".to_owned(),
        sublabel: None,
        row: 0,
        col: 0,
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
        nodes: vec![blank_node(CompositeNodeKind::Label, None)],
        template_id: None,
        template_revision: None,
        template_node_ids: BTreeMap::new(),
    }];
    let (bytes_omitted, _) = encode_scene_cbor(&s_omitted).expect("encode omitted");

    // Adding default-valued enums + Hub-only bind/theme/template_revision must produce identical bytes!
    let mut s_defaults = s_omitted.clone();
    s_defaults.theme = Some("catppuccin".to_owned());
    s_defaults.tabs[0].widgets[0].bind = Some(DataBinding::MediaTitle);
    s_defaults.tabs[0].widgets[0].template_revision = Some(42);
    s_defaults.tabs[0].widgets[0].nodes[0].align_main = Some(FlexAlignMain::Start);
    s_defaults.tabs[0].widgets[0].nodes[0].align_cross = Some(FlexAlignCross::Center);
    s_defaults.tabs[0].widgets[0].nodes[0].text_align = Some(TextAlign::Left);
    s_defaults.tabs[0].widgets[0].nodes[0].image_fit = Some(ImageFit::Auto);
    s_defaults.tabs[0].widgets[0].nodes[0].square = Some(false);
    s_defaults.tabs[0].widgets[0].nodes[0].scroll_text = Some(false);
    s_defaults.tabs[0].widgets[0].nodes[0].max_lines = Some(1);
    s_defaults.tabs[0].widgets[0].nodes[0].icon_pos = Some(IconPos::Left);
    s_defaults.tabs[0].widgets[0].nodes[0].bind = Some(DataBinding::MediaTitle);
    let (bytes_defaults, _) = encode_scene_cbor(&s_defaults).expect("encode defaults");
    assert_eq!(
        bytes_omitted, bytes_defaults,
        "default style values and Hub-only fields must add 0 bytes on wire CBOR"
    );

    // Explicit `bind` on a node overrides legacy ID matching, while `bind: None` auto-heals `_2`
    let title_ids: Vec<&str> = scene
        .targets_for_binding(&DataBinding::MediaTitle)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(title_ids, vec!["media_title", "media_title_2"]);

    let art_ids: Vec<&str> = scene
        .targets_for_binding(&DataBinding::MediaArt)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(art_ids, vec!["media_art", "media_art_2"]);

    let play_ids: Vec<&str> = scene
        .targets_for_binding(&DataBinding::MediaIsPlaying)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(play_ids, vec!["btn_play_pause", "btn_play_pause_2"]);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn regression_9x5_live_bindings_dynamic_256_art_live_state_lua_fanout_and_per_deck_isolation()
{
    let big_cover_png = make_test_cover_svg(320, 320, "#2288ee");
    let agent = Arc::new(MockTelemetryAgent::new(
        "pc-main",
        "Workstation",
        Some(NowPlayingInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            album: "Hurry Up, We're Dreaming".to_owned(),
            is_playing: true,
            thumbnail_bytes: Some(big_cover_png),
            position_ms: Some(95_000),  // 1:35
            duration_ms: Some(243_000), // 4:03
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }),
    ));
    let targets = Arc::new(TargetRegistry::new());
    targets.register(Arc::clone(&agent) as Arc<dyn TargetAgent>);

    let scene = build_9x5_regression_scene();
    let state = make_hub_state_with_store(targets, scene, None);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // Unauthenticated GET /api/v1/live-state must return 401
    let (unauth_status, _) =
        api_json_request(&router, Method::GET, "/api/v1/live-state", None, None).await;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

    // Connect two independent decks (`deck-a` and `deck-b`) to verify per-deck telemetry isolation!
    let cancel = CancellationToken::new();
    let (hub_a, dev_a) = tokio::io::duplex(64 * 1024);
    let (hub_b, dev_b) = tokio::io::duplex(64 * 1024);
    let sess_a = tokio::spawn(run_deck_session(
        hub_a,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.child_token(),
    ));
    let sess_b = tokio::spawn(run_deck_session(
        hub_b,
        ActiveTransport::Wifi,
        Arc::clone(&state),
        cancel.child_token(),
    ));

    let (mut reader_a, mut writer_a, mut seq_a) =
        perform_mock_deck_handshake("deck-a", dev_a).await;
    let (mut reader_b, _writer_b, _seq_b) = perform_mock_deck_handshake("deck-b", dev_b).await;

    // Start fast telemetry patch loop
    let tel_loop = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.child_token(),
    );

    // Collect WidgetDeltas received by deck-a until we see both media players, stats, volume, target
    let mut seen_a: BTreeMap<String, WidgetDelta> = BTreeMap::new();
    let mut bulk_rx_a = 0u32;
    let mut ctrl_rx_a = 0u32;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(120), reader_a.next()).await
            && let Ok(env) = decode_envelope(&bytes)
        {
            if !env.msg_type().is_credit_exempt() {
                match env.msg_type().lane() {
                    Lane::Bulk => {
                        bulk_rx_a += 1;
                        if bulk_rx_a >= 2 {
                            let grant = Envelope::new(
                                seq_a,
                                Some(env.seq),
                                Payload::CreditGrant(CreditGrant {
                                    lane: Lane::Bulk,
                                    credits: bulk_rx_a,
                                }),
                            );
                            seq_a += 1;
                            bulk_rx_a = 0;
                            let _ = writer_a.send(encode_envelope(&grant).expect("grant")).await;
                        }
                    }
                    Lane::Control => {
                        ctrl_rx_a += 1;
                        if ctrl_rx_a >= 2 {
                            let grant = Envelope::new(
                                seq_a,
                                Some(env.seq),
                                Payload::CreditGrant(CreditGrant {
                                    lane: Lane::Control,
                                    credits: ctrl_rx_a,
                                }),
                            );
                            seq_a += 1;
                            ctrl_rx_a = 0;
                            let _ = writer_a.send(encode_envelope(&grant).expect("grant")).await;
                        }
                    }
                }
            }
            match env.payload {
                Payload::AssetPutStart(st) => {
                    let ack = Envelope::new(
                        seq_a,
                        Some(env.seq),
                        Payload::AssetAck(openplaten_protocol::AssetAck {
                            hash16: st.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    );
                    seq_a += 1;
                    let _ = writer_a.send(encode_envelope(&ack).expect("ack")).await;
                }
                Payload::AssetPutCommit(cm) => {
                    let ack = Envelope::new(
                        seq_a,
                        Some(env.seq),
                        Payload::AssetAck(openplaten_protocol::AssetAck {
                            hash16: cm.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    );
                    seq_a += 1;
                    let _ = writer_a.send(encode_envelope(&ack).expect("ack")).await;
                }
                Payload::WidgetPatch(patch) => {
                    for d in patch.deltas {
                        seen_a.insert(d.widget_id.clone(), d);
                    }
                }
                _ => {}
            }
        }
        if seen_a.contains_key("media_title")
            && seen_a.contains_key("media_title_2")
            && seen_a.contains_key("media_art")
            && seen_a.contains_key("media_art_2")
            && seen_a.contains_key("custom_album_lbl")
            && seen_a.contains_key("lbl_elapsed")
            && seen_a.contains_key("lbl_total")
            && seen_a.contains_key("btn_play_pause_2")
            && seen_a.contains_key("tile_ram_gb")
            && seen_a.contains_key("tile_target")
            && seen_a.contains_key("vol_pct")
        {
            break;
        }
    }

    // Verify BOTH media players updated simultaneously!
    assert_eq!(
        seen_a.get("media_title").and_then(|d| d.label.as_deref()),
        Some("Midnight City")
    );
    assert_eq!(
        seen_a.get("media_title_2").and_then(|d| d.label.as_deref()),
        Some("Midnight City")
    );
    assert_eq!(
        seen_a
            .get("custom_album_lbl")
            .and_then(|d| d.label.as_deref()),
        Some("Hurry Up, We're Dreaming")
    );
    assert_eq!(
        seen_a.get("lbl_elapsed").and_then(|d| d.label.as_deref()),
        Some("1:35")
    );
    assert_eq!(
        seen_a.get("lbl_total").and_then(|d| d.label.as_deref()),
        Some("4:03")
    );
    assert_eq!(
        seen_a.get("btn_play_pause_2").and_then(|d| d.active),
        Some(true)
    );
    assert_eq!(
        seen_a.get("tile_ram_gb").and_then(|d| d.label.as_deref()),
        Some("16.0 GB")
    );
    assert_eq!(
        seen_a.get("tile_target").and_then(|d| d.label.as_deref()),
        Some("pc-main")
    );
    assert_eq!(
        seen_a.get("vol_pct").and_then(|d| d.label.as_deref()),
        Some("64%")
    );

    // Verify transcoded album art is crisp 384×384 RGB565 in HubAssetStore!
    let art_hash = seen_a
        .get("media_art_2")
        .and_then(|d| d.img_hash16)
        .expect("media_art_2 must receive 384px album art hash");
    assert_eq!(
        seen_a.get("media_art").and_then(|d| d.img_hash16),
        Some(art_hash)
    );
    let encoded_art = state
        .assets()
        .get_by_hash16(&art_hash)
        .expect("album art cached in HubAssetStore");
    assert_eq!(encoded_art.width, 384);
    assert_eq!(encoded_art.height, 384);

    // Verify GET /api/v1/live-state returns real live values!
    let (ls_status, ls_body) = api_json_request(
        &router,
        Method::GET,
        "/api/v1/live-state",
        None,
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(ls_status, StatusCode::OK);
    let snap: LiveStateSnapshot = serde_json::from_str(&ls_body).expect("parse live state");
    assert_ne!(snap.clock_time, "");
    assert_eq!(snap.active_target.as_deref(), Some("pc-main"));
    assert_eq!(snap.ram_pct, Some(50));
    assert_eq!(snap.volume_pct, Some(64));
    assert_eq!(snap.muted, Some(false));
    assert_eq!(snap.media.title, "Midnight City");
    assert_eq!(snap.media.artist, "M83");
    assert_eq!(snap.media.album, "Hurry Up, We're Dreaming");
    assert!(snap.media.is_playing);
    assert_eq!(snap.media.duration_ms, Some(243_000));
    assert_eq!(
        snap.media.art_hash16_hex.as_deref(),
        Some(hex::encode(art_hash).as_str())
    );

    // Verify per-deck `deck.battery_pct` & `deck.wifi_rssi`: send Telemetry ONLY from deck-a
    let deck_a_tel = Envelope::new(
        seq_a,
        None,
        Payload::Telemetry(Telemetry {
            power: PowerTelemetry {
                battery_present: Some(true),
                external_power: Some(false),
                charging: Some(false),
                usb_bus_active: true,
                voltage_mv: Some(3920),
                current_ma: Some(-380),
                state_of_charge: Some(82),
                measurement_source: MeasurementSource::FuelGaugeI2c,
                sample_age_ms: 50,
            },
            wifi_rssi_dbm: Some(-58),
            free_internal_sram_bytes: 180_000,
            largest_dma_block_bytes: 64_000,
            free_psram_bytes: 4_000_000,
            active_transport: ActiveTransport::Wifi,
            display_state: DisplayState::On,
            rgb_underrun_count: 0,
            uptime_ms: 12_345,
        }),
    );
    writer_a
        .send(encode_envelope(&deck_a_tel).expect("tel"))
        .await
        .expect("send tel");

    let mut saw_batt_a = false;
    let mut saw_wifi_a = false;
    let tel_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < tel_deadline && !(saw_batt_a && saw_wifi_a) {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(100), reader_a.next()).await
            && let Ok(env) = decode_envelope(&bytes)
            && let Payload::WidgetPatch(patch) = env.payload
        {
            for d in patch.deltas {
                if d.widget_id == "tile_batt" && d.label.as_deref() == Some("82%") {
                    saw_batt_a = true;
                }
                if d.widget_id == "tile_wifi" && d.label.as_deref() == Some("-58 dBm") {
                    saw_wifi_a = true;
                }
            }
        }
    }
    assert!(saw_batt_a, "deck-a must receive its own battery_pct patch");
    assert!(saw_wifi_a, "deck-a must receive its own wifi_rssi patch");

    // Verify deck-b did NOT receive deck-a's battery/wifi patch!
    while let Ok(Some(Ok(bytes))) =
        tokio::time::timeout(Duration::from_millis(80), reader_b.next()).await
    {
        if let Ok(env) = decode_envelope(&bytes)
            && let Payload::WidgetPatch(patch) = env.payload
        {
            for d in patch.deltas {
                assert_ne!(
                    d.widget_id, "tile_batt",
                    "deck-a battery telemetry must NEVER leak to deck-b"
                );
                assert_ne!(
                    d.widget_id, "tile_wifi",
                    "deck-a wifi RSSI telemetry must NEVER leak to deck-b"
                );
            }
        }
    }

    // Verify `lua:pomo.time` fan-out via HubLuaBridge::ui_patch patches BOTH `tile_pomo_a` and `tile_pomo_b`!
    let lua_bridge = HubLuaBridge::new(Arc::clone(&state));
    lua_bridge
        .ui_patch("lua:pomo.time", serde_json::json!({ "label": "24:55" }))
        .await
        .expect("lua:<key> patch succeeds");

    let mut saw_pomo_a = false;
    let mut saw_pomo_b = false;
    let pomo_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < pomo_deadline && !(saw_pomo_a && saw_pomo_b) {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(100), reader_a.next()).await
            && let Ok(env) = decode_envelope(&bytes)
            && let Payload::WidgetPatch(patch) = env.payload
        {
            for d in patch.deltas {
                if d.widget_id == "tile_pomo_a" && d.label.as_deref() == Some("24:55") {
                    saw_pomo_a = true;
                }
                if d.widget_id == "tile_pomo_b" && d.label.as_deref() == Some("24:55") {
                    saw_pomo_b = true;
                }
            }
        }
    }
    assert!(
        saw_pomo_a && saw_pomo_b,
        "lua:pomo.time must fan out to both bound widgets"
    );

    // Stop playback -> verify EACH media.art restores its OWN distinct resolved default icon!
    let expected_art_1_hex = state.scene_snapshot().tabs[0].widgets[0]
        .nodes
        .iter()
        .find(|n| n.id.as_deref() == Some("media_art"))
        .and_then(|n| n.img_hash16.clone())
        .expect("media_art resolved icon");
    let expected_art_2_hex = state.scene_snapshot().tabs[0].widgets[3].nodes[1]
        .img_hash16
        .clone()
        .expect("media_art_2 resolved icon");
    assert_ne!(
        expected_art_1_hex, expected_art_2_hex,
        "player 1 (eighth-notes 40px) and player 2 (disc 64px) must have distinct fallback icons"
    );

    *agent.now_playing.lock().await = None;
    let mut restored_1 = None;
    let mut restored_2 = None;
    let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < stop_deadline
        && (restored_1.is_none() || restored_2.is_none())
    {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(120), reader_a.next()).await
            && let Ok(env) = decode_envelope(&bytes)
            && let Payload::WidgetPatch(patch) = env.payload
        {
            for d in patch.deltas {
                if d.widget_id == "media_art"
                    && let Some(h) = d.img_hash16
                    && hex::encode(h) == expected_art_1_hex
                {
                    restored_1 = Some(hex::encode(h));
                }
                if d.widget_id == "media_art_2"
                    && let Some(h) = d.img_hash16
                    && hex::encode(h) == expected_art_2_hex
                {
                    restored_2 = Some(hex::encode(h));
                }
            }
        }
    }
    assert_eq!(restored_1.as_deref(), Some(expected_art_1_hex.as_str()));
    assert_eq!(restored_2.as_deref(), Some(expected_art_2_hex.as_str()));

    cancel.cancel();
    let _ = tel_loop.await;
    let _ = sess_a.await;
    let _ = sess_b.await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sync_instances_updates_placed_widgets_remaps_ids_reconciles_actions_and_persists() {
    let tmp = std::env::temp_dir().join(format!(
        "openplaten_phase012_sync_instances_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let store = Arc::new(HubStore::new(tmp.clone()).expect("hub store"));

    let targets = Arc::new(TargetRegistry::new());
    let state =
        make_hub_state_with_store(targets, default_phase1b_scene(), Some(Arc::clone(&store)));
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Upsert user template v1 with 2 interactive buttons (`btn_a`, `btn_old`)
    let mut actions_v1 = BTreeMap::new();
    actions_v1.insert(
        "btn_a".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::Media(MediaCmd::PlayPause)),
    );
    actions_v1.insert(
        "btn_old".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::Media(MediaCmd::Stop)),
    );

    let tpl_v1 = MetaWidgetTemplate {
        id: "custom_deck_card".to_owned(),
        name: "Custom Card v1".to_owned(),
        description: "Test sync template".to_owned(),
        default_col_span: 2,
        default_row_span: 2,
        bg_rgb: Some(0x001E_293B),
        fg_rgb: Some(0x00F8_FAFC),
        nodes: vec![
            blank_node(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_a".to_owned()),
                text: Some("Play".to_owned()),
                icon: Some(IconSpec::new("play")),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
            CompositeNode {
                id: Some("btn_old".to_owned()),
                text: Some("Old".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
        ],
        default_actions: actions_v1,
        source: MetaWidgetSource::User,
        has_builtin_default: false,
        revision: 0,
        lua_code: None,
    };

    let (st1, body1) = api_json_request(
        &router,
        Method::PUT,
        "/api/v1/meta-widgets/custom_deck_card",
        Some(serde_json::to_string(&tpl_v1).unwrap()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "v1 upsert failed: {body1}");
    let saved_v1: serde_json::Value = serde_json::from_str(&body1).unwrap();
    assert_eq!(saved_v1["template"]["revision"], 1);

    // 2. Place TWO instances on a 6x4 scene:
    //    - inst_1 at (row=0, col=0) 2x2 with IDs `btn_a`, `btn_old`
    //    - inst_2 at (row=0, col=2) resized to 4x3 with remapped IDs `btn_a_2`, `btn_old_2`
    //      and a customized action on `btn_a_2` (CycleTarget).
    let mut inst_1 = instantiate_template(
        &serde_json::from_value::<MetaWidgetTemplate>(saved_v1["template"].clone()).unwrap(),
        "inst_1",
        0,
        0,
    );
    inst_1.template_revision = Some(1);

    let mut inst_2 = inst_1.clone();
    inst_2.id = "inst_2".to_owned();
    inst_2.row = 0;
    inst_2.col = 2;
    inst_2.col_span = 4;
    inst_2.row_span = 3;
    inst_2.nodes[1].id = Some("btn_a_2".to_owned());
    inst_2.nodes[2].id = Some("btn_old_2".to_owned());
    inst_2.template_node_ids.clear();
    inst_2
        .template_node_ids
        .insert("btn_a".to_owned(), "btn_a_2".to_owned());
    inst_2
        .template_node_ids
        .insert("btn_old".to_owned(), "btn_old_2".to_owned());

    let mut placed_actions = BTreeMap::new();
    placed_actions.insert(
        "btn_a".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::Media(MediaCmd::PlayPause)),
    );
    placed_actions.insert(
        "btn_old".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::Media(MediaCmd::Stop)),
    );
    placed_actions.insert("btn_a_2".to_owned(), ButtonAction::CycleTarget); // custom action!
    placed_actions.insert(
        "btn_old_2".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::Media(MediaCmd::Stop)),
    );

    let placed_scene = SceneDocument {
        revision: 1,
        name: "Sync Test Scene".to_owned(),
        screen_w: 1024,
        screen_h: 600,
        long_press_ms: 500,
        active_tab: "main".to_owned(),
        tabs: vec![TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: TabScope::Global,
            target_id: None,
            cols: 6,
            rows: 4,
            widgets: vec![inst_1, inst_2],
        }],
        actions: placed_actions,
        theme: None,
    };
    let (put_sc_status, _) = api_json_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&placed_scene).unwrap()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(put_sc_status, StatusCode::OK);

    // 3. Upsert template v2: drop `btn_old`, keep `btn_a`, add `btn_new` with VolumeStep action!
    let mut actions_v2 = BTreeMap::new();
    actions_v2.insert(
        "btn_a".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::Media(MediaCmd::PlayPause)),
    );
    actions_v2.insert(
        "btn_new".to_owned(),
        ButtonAction::Agent(openplaten_agent::AgentCommand::VolumeStep {
            target: VolumeTarget::Master,
            delta: 50,
        }),
    );

    let tpl_v2 = MetaWidgetTemplate {
        id: "custom_deck_card".to_owned(),
        name: "Custom Card v2".to_owned(),
        description: "Updated sync template".to_owned(),
        default_col_span: 2,
        default_row_span: 2,
        bg_rgb: Some(0x000F_172A),
        fg_rgb: Some(0x00F8_FAFC),
        nodes: vec![
            blank_node(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_a".to_owned()),
                text: Some("Play v2".to_owned()),
                icon: Some(IconSpec::new("pause")),
                scroll_text: Some(true),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
            CompositeNode {
                id: Some("btn_new".to_owned()),
                text: Some("Vol+".to_owned()),
                icon: Some(IconSpec::new("plus")),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
        ],
        default_actions: actions_v2,
        source: MetaWidgetSource::User,
        has_builtin_default: false,
        revision: 0,
        lua_code: None,
    };
    let (st2, body2) = api_json_request(
        &router,
        Method::PUT,
        "/api/v1/meta-widgets/custom_deck_card",
        Some(serde_json::to_string(&tpl_v2).unwrap()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "v2 upsert failed: {body2}");
    let saved_v2: serde_json::Value = serde_json::from_str(&body2).unwrap();
    assert_eq!(saved_v2["template"]["revision"], 2);

    // 4. Call POST /api/v1/meta-widgets/custom_deck_card/sync-instances
    let (sync_st, sync_body) = api_json_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/custom_deck_card/sync-instances",
        Some(r#"{"preserve_span":true,"preserve_custom_actions":true}"#.to_owned()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(
        sync_st,
        StatusCode::OK,
        "sync-instances failed: {sync_body}"
    );
    let sync_resp: SyncInstancesResponse = serde_json::from_str(&sync_body).expect("parse sync");
    assert_eq!(sync_resp.template_revision, 2);
    assert_eq!(sync_resp.updated_widget_ids, vec!["inst_1", "inst_2"]);

    let synced_scene = &sync_resp.scene;
    let w1 = &synced_scene.tabs[0].widgets[0];
    let w2 = &synced_scene.tabs[0].widgets[1];
    assert_eq!(w1.template_revision, Some(2));
    assert_eq!(w2.template_revision, Some(2));
    // Position & custom 4x3 span on inst_2 preserved!
    assert_eq!((w2.row, w2.col, w2.col_span, w2.row_span), (0, 2, 4, 3));
    // Surviving sub-node IDs preserved!
    assert_eq!(w1.nodes[1].id.as_deref(), Some("btn_a"));
    assert_eq!(w2.nodes[1].id.as_deref(), Some("btn_a_2"));
    // New sub-node got unique IDs (`btn_new` and `btn_new_2`) and resolved icons!
    assert_eq!(w1.nodes[2].id.as_deref(), Some("btn_new"));
    assert_eq!(w2.nodes[2].id.as_deref(), Some("btn_new_2"));
    assert!(w1.nodes[1].img_hash16.is_some());
    assert!(w2.nodes[2].img_hash16.is_some());
    // Orphan actions for removed `btn_old` / `btn_old_2` cleaned up!
    assert!(!synced_scene.actions.contains_key("btn_old"));
    assert!(!synced_scene.actions.contains_key("btn_old_2"));
    // Custom action on `btn_a_2` preserved!
    assert_eq!(
        synced_scene.actions.get("btn_a_2"),
        Some(&ButtonAction::CycleTarget)
    );
    // Default action wired for newly added `btn_new` and `btn_new_2`!
    assert!(synced_scene.actions.contains_key("btn_new"));
    assert!(synced_scene.actions.contains_key("btn_new_2"));

    // Persisted on disk in `scene.json`!
    let on_disk = store
        .load_scene()
        .expect("load persisted scene")
        .expect("scene.json exists");
    assert_eq!(on_disk.revision, synced_scene.revision);
    assert_eq!(on_disk.tabs[0].widgets[1].template_revision, Some(2));

    // Unknown template returns 404
    let (nf_st, _) = api_json_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/does_not_exist/sync-instances",
        Some("{}".to_owned()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(nf_st, StatusCode::NOT_FOUND);

    // Also verify Lua script `define_widget` preserves `default_actions` through `attach_lua_supervisor`!
    let lua_sup = Arc::new(
        LuaSupervisor::spawn(
            LuaRuntimeConfig::default(),
            Arc::new(HubLuaBridge::new(Arc::clone(&state))),
        )
        .expect("spawn lua"),
    );
    let lua_src = r#"
        deck:define_widget("lua_media_mini", {
            name = "Lua Mini",
            col_span = 2,
            row_span = 1,
        }, function()
            return ui.row({ gap_px = 6 }, {
                ui.button({
                    id = "lua_btn_pp",
                    icon = "play",
                    bind = "media.is_playing",
                    action = { action = "agent", type = "media", data = "play_pause" },
                }),
            })
        end)
    "#;
    let report = lua_sup
        .load_or_reload_script("mini_tpl", lua_src)
        .await
        .expect("load lua template");
    state.attach_lua_supervisor(Arc::clone(&lua_sup), &[report]);
    let found = state
        .find_meta_widget("lua_media_mini")
        .expect("lua template registered");
    assert_eq!(
        found.default_actions.get("lua_btn_pp"),
        Some(&ButtonAction::Agent(openplaten_agent::AgentCommand::Media(
            MediaCmd::PlayPause
        )))
    );

    state.detach_lua_supervisor();
    if let Ok(sup) = Arc::try_unwrap(lua_sup) {
        sup.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sync_instances_prevents_id_stealing_overlap_and_cleans_unmapped_actions() {
    let targets = Arc::new(TargetRegistry::new());
    let state = make_hub_state_with_store(targets, default_phase1b_scene(), None);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // 1. Register template v1 with 1 button (`btn_main`)
    let tpl_v1 = MetaWidgetTemplate {
        id: "collide_tpl".to_owned(),
        name: "Collide v1".to_owned(),
        description: "Multi-instance collision test".to_owned(),
        default_col_span: 2,
        default_row_span: 2,
        bg_rgb: Some(0x001E_293B),
        fg_rgb: Some(0x00F8_FAFC),
        nodes: vec![
            blank_node(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_main".to_owned()),
                text: Some("Main".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
        ],
        default_actions: BTreeMap::new(),
        source: MetaWidgetSource::User,
        has_builtin_default: false,
        revision: 0,
        lua_code: None,
    };
    let (st1, _) = api_json_request(
        &router,
        Method::PUT,
        "/api/v1/meta-widgets/collide_tpl",
        Some(serde_json::to_string(&tpl_v1).unwrap()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);

    // 2. Place two instances:
    //    - inst_a at (0,0) 2x2 has `btn_main`, plus a stale/bogus `template_node_ids` entry
    //      referencing `btn_aux` (which actually lives on `inst_b`!).
    //    - inst_b at (0,2) 2x2 has `btn_main_2` AND `btn_aux` (with custom action `CycleTarget`).
    let mut first_map = BTreeMap::new();
    first_map.insert("btn_main".to_owned(), "btn_main".to_owned());
    first_map.insert("btn_aux".to_owned(), "btn_aux".to_owned()); // NOT in inst_a's nodes!

    let mut second_map = BTreeMap::new();
    second_map.insert("btn_main".to_owned(), "btn_main_2".to_owned());
    second_map.insert("btn_aux".to_owned(), "btn_aux".to_owned());

    let inst_a = WidgetDef {
        id: "inst_a".to_owned(),
        kind: WidgetKind::Composite,
        label: "A".to_owned(),
        sublabel: None,
        row: 0,
        col: 0,
        row_span: 2,
        col_span: 2,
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
        nodes: vec![
            blank_node(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_main".to_owned()),
                text: Some("Main A".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
        ],
        template_id: Some("collide_tpl".to_owned()),
        template_revision: Some(1),
        template_node_ids: first_map,
    };
    let inst_b = WidgetDef {
        id: "inst_b".to_owned(),
        kind: WidgetKind::Composite,
        label: "B".to_owned(),
        sublabel: None,
        row: 0,
        col: 2,
        row_span: 2,
        col_span: 2,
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
        nodes: vec![
            blank_node(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_main_2".to_owned()),
                text: Some("Main B".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
            CompositeNode {
                id: Some("btn_aux".to_owned()),
                text: Some("Aux B".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
        ],
        template_id: Some("collide_tpl".to_owned()),
        template_revision: Some(1),
        template_node_ids: second_map,
    };

    let mut actions = BTreeMap::new();
    actions.insert("btn_aux".to_owned(), ButtonAction::CycleTarget);
    actions.insert(
        "btn_main".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Stop)),
    );

    let scene = SceneDocument {
        revision: 1,
        name: "Collide Scene".to_owned(),
        screen_w: 1024,
        screen_h: 600,
        long_press_ms: 500,
        active_tab: "main".to_owned(),
        tabs: vec![TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: TabScope::Global,
            target_id: None,
            cols: 6,
            rows: 4,
            widgets: vec![inst_a, inst_b],
        }],
        actions,
        theme: None,
    };
    let (put_st, _) = api_json_request(
        &router,
        Method::PUT,
        "/api/v1/scene",
        Some(serde_json::to_string(&scene).unwrap()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(put_st, StatusCode::OK);

    // 3. Upsert template v2 introducing `btn_aux` (colliding with inst_b's existing `btn_aux`!)
    //    and widening default_col_span to 4 (which would overlap inst_b if preserve_span == false!).
    let mut actions_v2 = BTreeMap::new();
    actions_v2.insert(
        "btn_aux".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Next)),
    );
    let tpl_v2 = MetaWidgetTemplate {
        id: "collide_tpl".to_owned(),
        name: "Collide v2".to_owned(),
        description: "Introduces colliding btn_aux and wider span".to_owned(),
        default_col_span: 4,
        default_row_span: 2,
        bg_rgb: Some(0x000F_172A),
        fg_rgb: Some(0x00F8_FAFC),
        nodes: vec![
            blank_node(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_main".to_owned()),
                text: Some("Main v2".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
            CompositeNode {
                id: Some("btn_aux".to_owned()),
                text: Some("Aux v2".to_owned()),
                ..blank_node(CompositeNodeKind::Button, Some(0))
            },
        ],
        default_actions: actions_v2,
        source: MetaWidgetSource::User,
        has_builtin_default: false,
        revision: 0,
        lua_code: None,
    };
    let (st2, _) = api_json_request(
        &router,
        Method::PUT,
        "/api/v1/meta-widgets/collide_tpl",
        Some(serde_json::to_string(&tpl_v2).unwrap()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);

    // 3a. Calling sync-instances with `preserve_span: false` must reject grid overlap with HTTP 400!
    let (overlap_status, overlap_body) = api_json_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/collide_tpl/sync-instances",
        Some(r#"{"preserve_span":false,"preserve_custom_actions":true}"#.to_owned()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(
        overlap_status,
        StatusCode::BAD_REQUEST,
        "expanding span into neighbor must fail 400: {overlap_body}"
    );

    // 3b. Calling sync-instances with `preserve_span: true` succeeds, preserves inst_b's `btn_aux`
    //     and its custom `CycleTarget` action, and allocates fresh `btn_aux_2` for inst_a!
    let (sync_ok_status, sync_ok_body) = api_json_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/collide_tpl/sync-instances",
        Some(r#"{"preserve_span":true,"preserve_custom_actions":true}"#.to_owned()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(
        sync_ok_status,
        StatusCode::OK,
        "sync failed: {sync_ok_body}"
    );
    let resp: SyncInstancesResponse = serde_json::from_str(&sync_ok_body).expect("parse sync");
    let wa = &resp.scene.tabs[0].widgets[0];
    let wb = &resp.scene.tabs[0].widgets[1];
    assert_eq!(wa.nodes[1].id.as_deref(), Some("btn_main"));
    assert_eq!(
        wa.nodes[2].id.as_deref(),
        Some("btn_aux_2"),
        "inst_a must NOT steal inst_b's pre-reserved btn_aux"
    );
    assert_eq!(wb.nodes[1].id.as_deref(), Some("btn_main_2"));
    assert_eq!(wb.nodes[2].id.as_deref(), Some("btn_aux"));
    assert_eq!(
        resp.scene.actions.get("btn_aux"),
        Some(&ButtonAction::CycleTarget),
        "inst_b's custom action on btn_aux must survive intact"
    );
    assert_eq!(
        resp.scene.actions.get("btn_aux_2"),
        Some(&ButtonAction::Agent(AgentCommand::Media(MediaCmd::Next))),
        "inst_a's newly added btn_aux_2 receives template default action"
    );
    assert_eq!(
        resp.scene.actions.get("btn_main"),
        Some(&ButtonAction::Agent(AgentCommand::Media(MediaCmd::Stop))),
        "preserve_custom_actions=true keeps custom action on btn_main"
    );

    // 3c. Syncing with `preserve_custom_actions: false` removes stale custom action on `btn_main`
    //     (which has no default action in tpl_v2) AND resets `btn_aux` to tpl_v2's default!
    let (rst_st, rst_body) = api_json_request(
        &router,
        Method::POST,
        "/api/v1/meta-widgets/collide_tpl/sync-instances",
        Some(r#"{"preserve_span":true,"preserve_custom_actions":false}"#.to_owned()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(rst_st, StatusCode::OK, "reset sync failed: {rst_body}");
    let rst_resp: SyncInstancesResponse = serde_json::from_str(&rst_body).expect("parse reset");
    assert!(
        !rst_resp.scene.actions.contains_key("btn_main"),
        "preserve_custom_actions=false must remove custom action not in template default_actions"
    );
    assert_eq!(
        rst_resp.scene.actions.get("btn_aux"),
        Some(&ButtonAction::Agent(AgentCommand::Media(MediaCmd::Next)))
    );

    // 4. Verify embedded NUL rejection in LogicalKey::Char('\0') and HubLuaBridge::ui_patch!
    let mut nul_key_scene = default_phase1b_scene();
    nul_key_scene.actions.insert(
        "btn_copy".to_owned(),
        ButtonAction::HoldKey {
            keys: vec![KeyCode::Logical(LogicalKey::Char('\0'))],
            mods: Vec::new(),
            ttl_ms: None,
        },
    );
    assert!(nul_key_scene.validate().is_err());

    let mut nul_hotkey_scene = default_phase1b_scene();
    nul_hotkey_scene.actions.insert(
        "btn_copy".to_owned(),
        ButtonAction::Agent(AgentCommand::Hotkey {
            physical_or_logical: KeyCode::Logical(LogicalKey::Char('\0')),
            mods: Vec::new(),
            press_or_tap: HotkeyMode::Tap,
        }),
    );
    assert!(nul_hotkey_scene.validate().is_err());

    let bridge = HubLuaBridge::new(Arc::clone(&state));
    assert!(
        bridge
            .ui_patch("bad\0id", serde_json::json!({ "label": "ok" }))
            .await
            .is_err()
    );
    assert!(
        bridge
            .ui_patch("btn_main", serde_json::json!({ "label": "bad\0lbl" }))
            .await
            .is_err()
    );
    assert!(
        bridge
            .ui_patch("btn_main", serde_json::json!({ "sublabel": "bad\0sub" }))
            .await
            .is_err()
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn target_switch_to_idle_pc_emits_nothing_playing_reset_patch() {
    let cover_svg = make_test_cover_svg(128, 128, "#38bdf8");
    let playing_pc = Arc::new(MockTelemetryAgent::new(
        "pc-playing",
        "Playing PC",
        Some(NowPlayingInfo {
            title: "Starlight".to_owned(),
            artist: "Muse".to_owned(),
            album: "Black Holes".to_owned(),
            is_playing: true,
            thumbnail_bytes: Some(cover_svg),
            position_ms: Some(30_000),
            duration_ms: Some(240_000),
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }),
    ));
    let idle_pc = Arc::new(MockTelemetryAgent::new("pc-idle", "Idle PC", None));

    let targets = Arc::new(TargetRegistry::new());
    targets.register(Arc::clone(&playing_pc) as Arc<dyn TargetAgent>);
    targets.register(Arc::clone(&idle_pc) as Arc<dyn TargetAgent>);
    targets
        .set_active_target("pc-playing")
        .expect("select playing pc");

    let state = make_hub_state_with_store(targets, default_phase1b_scene(), None);
    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    let cancel = CancellationToken::new();
    let (hub_stream, dev_stream) = tokio::io::duplex(64 * 1024);
    let sess = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.child_token(),
    ));

    let (mut reader, mut writer, mut seq) = perform_mock_deck_handshake("deck-a", dev_stream).await;
    let tel_loop = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        Duration::from_millis(60),
        cancel.child_token(),
    );

    // Wait for deck to display "Starlight" from pc-playing
    let mut saw_starlight = false;
    let deadline1 = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline1 && !saw_starlight {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(120), reader.next()).await
            && let Ok(env) = decode_envelope(&bytes)
        {
            if !env.msg_type().is_credit_exempt() {
                let grant = Envelope::new(
                    seq,
                    Some(env.seq),
                    Payload::CreditGrant(CreditGrant {
                        lane: env.msg_type().lane(),
                        credits: 1,
                    }),
                );
                seq += 1;
                let _ = writer.send(encode_envelope(&grant).expect("grant")).await;
            }
            match env.payload {
                Payload::AssetPutStart(st) => {
                    let ack = Envelope::new(
                        seq,
                        Some(env.seq),
                        Payload::AssetAck(openplaten_protocol::AssetAck {
                            hash16: st.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    );
                    seq += 1;
                    let _ = writer.send(encode_envelope(&ack).expect("ack")).await;
                }
                Payload::AssetPutCommit(cm) => {
                    let ack = Envelope::new(
                        seq,
                        Some(env.seq),
                        Payload::AssetAck(openplaten_protocol::AssetAck {
                            hash16: cm.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    );
                    seq += 1;
                    let _ = writer.send(encode_envelope(&ack).expect("ack")).await;
                }
                Payload::WidgetPatch(patch) => {
                    for d in patch.deltas {
                        if d.widget_id == "media_title" && d.label.as_deref() == Some("Starlight") {
                            saw_starlight = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    assert!(saw_starlight, "deck must receive Starlight from pc-playing");

    // Switch active target to idle PC (`NowPlaying(None)`)
    let (sw_st, _) = api_json_request(
        &router,
        Method::POST,
        "/api/v1/targets/active",
        Some(r#"{"target_id":"pc-idle"}"#.to_owned()),
        Some(TEST_API_TOKEN),
    )
    .await;
    assert_eq!(sw_st, StatusCode::OK);

    // Deck MUST receive `"Nothing Playing"` + fallback art reset patch!
    let expected_fallback_hex = state.scene_snapshot().tabs[0].widgets[0].nodes[3]
        .img_hash16
        .clone()
        .expect("default fallback icon hash");
    let mut saw_reset_title = false;
    let mut saw_reset_art = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline2 && !(saw_reset_title && saw_reset_art) {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(120), reader.next()).await
            && let Ok(env) = decode_envelope(&bytes)
        {
            if !env.msg_type().is_credit_exempt() {
                let grant = Envelope::new(
                    seq,
                    Some(env.seq),
                    Payload::CreditGrant(CreditGrant {
                        lane: env.msg_type().lane(),
                        credits: 1,
                    }),
                );
                seq += 1;
                let _ = writer.send(encode_envelope(&grant).expect("grant")).await;
            }
            if let Payload::WidgetPatch(patch) = env.payload {
                for d in patch.deltas {
                    if d.widget_id == "media_title" && d.label.as_deref() == Some("Nothing Playing")
                    {
                        saw_reset_title = true;
                    }
                    if d.widget_id == "media_art"
                        && let Some(h) = d.img_hash16
                        && hex::encode(h) == expected_fallback_hex
                    {
                        saw_reset_art = true;
                    }
                }
            }
        }
    }
    assert!(
        saw_reset_title,
        "switching to idle PC must emit Nothing Playing title reset"
    );
    assert!(
        saw_reset_art,
        "switching to idle PC must restore media_art placeholder icon"
    );

    cancel.cancel();
    let _ = tel_loop.await;
    let _ = sess.await;
}

#[test]
fn live_bindings_evaluate_windows_audio_mic_and_foreground_window() {
    use openplaten_hub::{LiveStateSnapshot, eval_binding, live_bindings};

    let snap = LiveStateSnapshot {
        clock_time: "09:41".to_owned(),
        clock_date: "Sat, Dec 26".to_owned(),
        cpu_pct: Some(25.0),
        ram_pct: Some(50),
        ram_used_gb: Some(16.0),
        volume_pct: Some(72),
        muted: Some(false),
        mic_muted: Some(true),
        foreground_app: Some("Code".to_owned()),
        foreground_title: Some("windows.rs — OpenPlaten".to_owned()),
        active_target: Some("local".to_owned()),
        ..LiveStateSnapshot::default()
    };

    let mic = eval_binding(&snap, "audio.mic_muted").expect("audio.mic_muted binding");
    assert_eq!(mic.active, Some(true));
    assert_eq!(mic.label.as_deref(), Some("Muted"));
    assert_eq!(mic.value, Some(1));

    let app = eval_binding(&snap, "window.app").expect("window.app binding");
    assert_eq!(app.label.as_deref(), Some("Code"));
    assert_eq!(app.sublabel.as_deref(), Some("windows.rs — OpenPlaten"));

    let title = eval_binding(&snap, "window.title").expect("window.title binding");
    assert_eq!(title.label.as_deref(), Some("windows.rs — OpenPlaten"));
    assert_eq!(title.sublabel.as_deref(), Some("Code"));

    let all = live_bindings(&snap);
    assert!(all.contains_key("audio.mic_muted"));
    assert!(all.contains_key("window.app"));
    assert!(all.contains_key("window.title"));
    assert!(eval_binding(&snap, "nonexistent.key").is_none());
}

#[tokio::test]
async fn system_windows_and_platform_endpoints_require_auth_and_report_live_state() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use openplaten_agent::{
        AgentExecutor, AudioAppInfo, Capability, CapabilityPolicy, MockOsBackend, TargetOs,
    };
    use openplaten_hub::api::{PlatformSystemResponse, WindowsSystemResponse};
    use openplaten_hub::{LocalAgentTarget, build_router};
    use tower::ServiceExt as _;

    let backend = MockOsBackend::new(TargetOs::Windows);
    backend.set_mic_muted(true);
    backend.set_audio_apps(vec![AudioAppInfo {
        app_name: "Discord.exe".to_owned(),
        pid: 8888,
        level_0_to_1000: 600,
        muted: false,
    }]);
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::WindowMetadata);
    policy.grant(Capability::VolumeControl);
    let executor = AgentExecutor::new(backend, policy);

    let targets = Arc::new(TargetRegistry::new());
    targets.register(Arc::new(LocalAgentTarget::new("local", executor)) as Arc<dyn TargetAgent>);

    let token = ApiToken::generate();
    let cfg = HubConfig::new(token.clone());
    let state = Arc::new(HubState::new(cfg, targets, default_phase1b_scene()).expect("hub state"));
    let router = build_router(state);

    // Unauthenticated request rejected.
    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/windows")
                .header(header::HOST, "127.0.0.1:4170")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticated GET /api/v1/system/windows returns live telemetry + audio sessions.
    let win_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/windows")
                .header(header::HOST, "127.0.0.1:4170")
                .header(header::AUTHORIZATION, format!("Bearer {}", token.as_str()))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(win_resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(win_resp.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: WindowsSystemResponse = serde_json::from_slice(&bytes).expect("parse json");
    assert_eq!(body.supported, cfg!(target_os = "windows"));
    assert_eq!(body.mic_muted, Some(true));
    assert_eq!(body.foreground_app.as_deref(), Some("Code"));
    assert_eq!(
        body.foreground_title.as_deref(),
        Some("OpenPlaten - Visual Studio Code")
    );
    assert_eq!(body.audio_apps.len(), 1);
    assert_eq!(body.audio_apps[0].app_name, "Discord.exe");

    // Authenticated GET /api/v1/system/platform returns cross-platform metadata.
    let plat_resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/platform")
                .header(header::HOST, "127.0.0.1:4170")
                .header(header::AUTHORIZATION, format!("Bearer {}", token.as_str()))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(plat_resp.status(), StatusCode::OK);
    let pbytes = axum::body::to_bytes(plat_resp.into_body(), 64 * 1024)
        .await
        .expect("body");
    let pbody: PlatformSystemResponse = serde_json::from_slice(&pbytes).expect("parse json");
    assert_eq!(pbody.os, std::env::consts::OS);
    assert!(pbody.autostart_supported);
    assert_eq!(pbody.mic_muted, Some(true));
    assert_eq!(pbody.foreground_app.as_deref(), Some("Code"));
    assert_eq!(pbody.audio_apps.len(), 1);
}
