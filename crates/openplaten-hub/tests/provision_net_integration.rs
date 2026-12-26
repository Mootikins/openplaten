//! End-to-end integration tests for 1-click authenticated USB-only Wi-Fi & WSS provisioning
//! (`POST /api/v1/devices/{id}/provision-net`, `GET /api/v1/hub/pairing` `suggested_wss_urls`,
//! `ProvisionNet` / `ProvisionNetAck` wire flow, and strict USB-only enforcement).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use openplaten_hub::api::ProvisionNetResponse;
use openplaten_hub::{
    ApiToken, HubConfig, HubPairingInfo, HubState, HubTlsIdentity, PairedDevice, TargetRegistry,
    WSS_DECK_PATH, build_pinned_client_config, build_router_with_port, default_phase1b_scene,
    run_deck_session, serve_wss_hub_listener,
};
use openplaten_protocol::{
    ActiveTransport, AssetAck, AuthResponse, CreditGrant, DOMAIN_DEVICE_TRANSCRIPT,
    DOMAIN_HUB_TRANSCRIPT, Envelope, HandshakeTranscript, Hello, HelloAck, Lane, PROTOCOL_VERSION,
    Payload, ProvisionNetAck, Psk, SceneApplied, UsbCobsCodec, compute_transcript_mac,
    decode_envelope, encode_envelope, verify_transcript_mac,
};
use rustls::pki_types::ServerName;
use tokio::io::DuplexStream;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TEST_DEVICE_ID: &str = "openplaten-lcd5-prov-01";
const TEST_HUB_ID: &str = "openplaten-hub-provision-test";
const TEST_DEVICE_PSK: &[u8] = b"openplaten-provision-test-psk-01";
const TEST_API_TOKEN: &str = "provision-hub-api-token-0123456789abcdef";

fn make_hub_state() -> Arc<HubState> {
    let device_psk = Psk::new(TEST_DEVICE_PSK.to_vec()).expect("valid psk");
    let token = ApiToken::new(TEST_API_TOKEN).expect("valid token");
    let mut config = HubConfig::new(token);
    TEST_HUB_ID.clone_into(&mut config.hub_id);
    config.serial_scan_enabled = false;
    config
        .allowed_flasher_origins
        .push("https://flash.openplaten.example".to_owned());
    config.paired_devices.push(
        PairedDevice::new(TEST_DEVICE_ID, device_psk, "Provision Deck").expect("paired device"),
    );
    let targets = Arc::new(TargetRegistry::new());
    Arc::new(HubState::new(config, targets, default_phase1b_scene()).expect("hub state"))
}

struct ApiReq<'a> {
    method: Method,
    path: &'a str,
    body: Option<String>,
    token: Option<&'a str>,
    host: &'a str,
    origin: Option<&'a str>,
    content_type: Option<&'a str>,
}

impl<'a> ApiReq<'a> {
    fn json_post(path: &'a str, payload: &serde_json::Value) -> Self {
        Self {
            method: Method::POST,
            path,
            body: Some(payload.to_string()),
            token: Some(TEST_API_TOKEN),
            host: "127.0.0.1:4170",
            origin: None,
            content_type: Some("application/json"),
        }
    }

    fn authed_get(path: &'a str) -> Self {
        Self {
            method: Method::GET,
            path,
            body: None,
            token: Some(TEST_API_TOKEN),
            host: "127.0.0.1:4170",
            origin: None,
            content_type: None,
        }
    }
}

async fn send_api(router: &axum::Router, spec: ApiReq<'_>) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(spec.method)
        .uri(spec.path)
        .header(header::HOST, spec.host);
    if let Some(tok) = spec.token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if let Some(orig) = spec.origin {
        builder = builder.header(header::ORIGIN, orig);
    }
    if let Some(ct) = spec.content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req = builder
        .body(Body::from(spec.body.unwrap_or_default()))
        .expect("build request");
    router.clone().oneshot(req).await.expect("oneshot")
}

async fn response_json(resp: axum::response::Response) -> (StatusCode, serde_json::Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let val: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
    (status, val)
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

struct MockUsbPeer {
    framed: Framed<DuplexStream, UsbCobsCodec>,
    next_seq: u64,
}

impl MockUsbPeer {
    fn new(stream: DuplexStream) -> Self {
        Self {
            framed: Framed::new(stream, UsbCobsCodec::new()),
            next_seq: 1,
        }
    }

    async fn send_payload(&mut self, ack: Option<u64>, payload: Payload) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let cbor = encode_envelope(&Envelope::new(seq, ack, payload)).expect("encode");
        self.framed.send(Bytes::from(cbor)).await.expect("send");
    }

    async fn recv_envelope(&mut self) -> Envelope {
        let raw = tokio::time::timeout(Duration::from_secs(3), self.framed.next())
            .await
            .expect("timeout waiting for usb frame")
            .expect("usb eof")
            .expect("cobs decode");
        decode_envelope(&raw).expect("cbor decode")
    }

    async fn recv_provision_net(&mut self) -> Envelope {
        loop {
            let env = self.recv_envelope().await;
            if matches!(env.payload, Payload::ProvisionNet(_)) {
                return env;
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn authenticate_and_apply_scene(&mut self, device_id: &str, psk: &[u8]) -> HelloAck {
        let nonce = [0x42u8; 32];
        let boot_id = 7001u64;
        let caps = 0x0007u64;
        self.send_payload(
            None,
            Payload::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                device_id: device_id.to_owned(),
                boot_id,
                fw_version: "0.3.0-usb".to_owned(),
                capabilities: caps,
                screen_w: 1024,
                screen_h: 600,
                scene_revision: 0,
                scene_hash: None,
                auth_nonce: Some(nonce),
                auth_mac: None,
            }),
        )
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
            .expect("verify hub mac");
        let device_mac =
            compute_transcript_mac(psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript).expect("device mac");
        self.send_payload(
            None,
            Payload::AuthResponse(AuthResponse {
                session_id: challenge.session_id,
                device_mac,
            }),
        )
        .await;

        let ack = match self.recv_envelope().await.payload {
            Payload::HelloAck(a) => a,
            other => panic!("expected HelloAck, got {other:?}"),
        };
        assert!(ack.authenticated);

        loop {
            let env = self.recv_envelope().await;
            let seq = env.seq;
            match env.payload {
                Payload::AssetPutStart(start) => {
                    self.send_payload(
                        Some(seq),
                        Payload::AssetAck(AssetAck {
                            hash16: start.hash16,
                            next_offset: start.total_len,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                    self.send_payload(
                        None,
                        Payload::CreditGrant(CreditGrant {
                            lane: Lane::Bulk,
                            credits: 2,
                        }),
                    )
                    .await;
                }
                Payload::AssetPutCommit(commit) => {
                    self.send_payload(
                        Some(seq),
                        Payload::AssetAck(AssetAck {
                            hash16: commit.hash16,
                            next_offset: 0,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                }
                Payload::SceneCommit(commit) => {
                    self.send_payload(
                        None,
                        Payload::SceneApplied(SceneApplied {
                            rev: commit.rev,
                            ok: true,
                            err: None,
                        }),
                    )
                    .await;
                    break;
                }
                _ => {}
            }
        }
        ack
    }
}

struct MockWssPeer {
    ws: WebSocketStream<TlsStream<TcpStream>>,
    next_seq: u64,
}

impl MockWssPeer {
    async fn connect(addr: std::net::SocketAddr, pinned_sha256: [u8; 32]) -> Self {
        let cfg = build_pinned_client_config(pinned_sha256).expect("pinned client cfg");
        let connector = TlsConnector::from(cfg);
        let tcp = TcpStream::connect(addr).await.expect("tcp connect");
        let server_name = ServerName::try_from("localhost").expect("server name");
        let tls = connector.connect(server_name, tcp).await.expect("tls");
        let url = format!("wss://{addr}{WSS_DECK_PATH}");
        let (ws, _) = tokio_tungstenite::client_async(url, tls)
            .await
            .expect("ws handshake");
        Self { ws, next_seq: 1 }
    }

    async fn send_payload(&mut self, payload: Payload) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let cbor = encode_envelope(&Envelope::new(seq, None, payload)).expect("encode");
        self.ws
            .send(Message::Binary(Bytes::from(cbor)))
            .await
            .expect("send ws");
    }

    async fn recv_envelope(&mut self) -> Envelope {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(3), self.ws.next())
                .await
                .expect("timeout")
                .expect("eof")
                .expect("ws msg");
            if let Message::Binary(bytes) = msg {
                return decode_envelope(&bytes).expect("decode");
            }
        }
    }

    async fn authenticate(&mut self, device_id: &str, psk: &[u8]) {
        let nonce = [0x77u8; 32];
        let boot_id = 8001u64;
        let caps = 0x0007u64;
        self.send_payload(Payload::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.to_owned(),
            boot_id,
            fw_version: "0.3.0-wifi".to_owned(),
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
            .expect("verify hub mac");
        let device_mac =
            compute_transcript_mac(psk, DOMAIN_DEVICE_TRANSCRIPT, &transcript).expect("device mac");
        self.send_payload(Payload::AuthResponse(AuthResponse {
            session_id: challenge.session_id,
            device_mac,
        }))
        .await;
        let ack = match self.recv_envelope().await.payload {
            Payload::HelloAck(a) => a,
            other => panic!("expected HelloAck, got {other:?}"),
        };
        assert!(ack.authenticated);
    }
}

#[tokio::test]
async fn provision_net_succeeds_over_usb_attaches_canonical_cert_and_correlates_seq() {
    let state = make_hub_state();
    let tls_id = HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &["192.168.0.121".to_owned()])
        .expect("gen tls");
    let expected_sha = tls_id.fingerprint_sha256();
    let expected_pem = tls_id.cert_pem().to_owned();
    let suggested_url = "wss://192.168.0.121:4171/ws/deck".to_owned();
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(4171),
        cert_sha256_hex: Some(hex::encode(expected_sha)),
        cert_pem: Some(expected_pem.clone()),
        suggested_wss_urls: vec![suggested_url.clone()],
    });

    let router = build_router_with_port(Arc::clone(&state), Some(4170));

    // Verify GET /api/v1/hub/pairing exposes suggested_wss_urls
    let (status, pairing_val) =
        response_json(send_api(&router, ApiReq::authed_get("/api/v1/hub/pairing")).await).await;
    assert_eq!(status, StatusCode::OK);
    let pairing: HubPairingInfo = serde_json::from_value(pairing_val).expect("pairing info");
    assert_eq!(pairing.suggested_wss_urls, vec![suggested_url.clone()]);

    let (hub_stream, deck_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut peer = MockUsbPeer::new(deck_stream);
    let _ = peer
        .authenticate_and_apply_scene(TEST_DEVICE_ID, TEST_DEVICE_PSK)
        .await;

    // Trigger 1-click provisioning with hub_wss_url = null (uses suggested_wss_urls[0])
    // and spoofed hub_cert_pem (must be ignored by Hub)
    let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");
    let api_router = router.clone();
    let path_clone = path.clone();
    let http_task = tokio::spawn(async move {
        let body = serde_json::json!({
            "wifi_ssid": "StudioLAN",
            "wifi_pass": "hunter2-super-secret",
            "hub_wss_url": null,
            "hub_cert_pem": "-----BEGIN CERTIFICATE-----\nSPOOFED\n-----END CERTIFICATE-----\n"
        });
        send_api(&api_router, ApiReq::json_post(&path_clone, &body)).await
    });

    let prov_env = peer.recv_provision_net().await;
    let Payload::ProvisionNet(ref prov) = prov_env.payload else {
        unreachable!();
    };
    assert_eq!(prov.wifi_ssid.as_deref(), Some("StudioLAN"));
    assert_eq!(prov.wifi_pass.as_deref(), Some("hunter2-super-secret"));
    assert_eq!(prov.hub_wss_url.as_deref(), Some(suggested_url.as_str()));
    assert_eq!(prov.hub_cert_pem.as_deref(), Some(expected_pem.as_str()));
    assert_eq!(prov.hub_cert_sha256, Some(expected_sha));
    assert!(prov.psk.is_none());

    // Stale/uncorrelated ProvisionNetAck (wrong ack seq) MUST be ignored
    peer.send_payload(
        Some(prov_env.seq.saturating_sub(1)),
        Payload::ProvisionNetAck(ProvisionNetAck {
            ok: false,
            wifi_configured: false,
            wss_configured: false,
            err: Some("stale ack".to_owned()),
            wifi_ip: None,
        }),
    )
    .await;

    // Matching ProvisionNetAck resolves the request
    peer.send_payload(
        Some(prov_env.seq),
        Payload::ProvisionNetAck(ProvisionNetAck {
            ok: true,
            wifi_configured: true,
            wss_configured: true,
            err: None,
            wifi_ip: Some("192.168.0.88".to_owned()),
        }),
    )
    .await;

    let (status, val) = response_json(http_task.await.expect("join http task")).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: ProvisionNetResponse = serde_json::from_value(val).expect("parse response");
    assert_eq!(
        parsed,
        ProvisionNetResponse {
            ok: true,
            wifi_configured: true,
            wss_configured: true,
            hub_wss_url: Some(suggested_url),
            wifi_ip: Some("192.168.0.88".to_owned()),
            err: None,
        }
    );

    cancel.cancel();
    let _ = session_task.await;
}

#[tokio::test]
async fn provision_net_supports_wss_only_update_with_explicit_url() {
    let state = make_hub_state();
    let tls_id = HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &[]).expect("gen tls");
    let expected_sha = tls_id.fingerprint_sha256();
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(4171),
        cert_sha256_hex: Some(hex::encode(expected_sha)),
        cert_pem: Some(tls_id.cert_pem().to_owned()),
        suggested_wss_urls: vec!["wss://192.168.0.121:4171/ws/deck".to_owned()],
    });

    let (hub_stream, deck_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));
    let mut peer = MockUsbPeer::new(deck_stream);
    let _ = peer
        .authenticate_and_apply_scene(TEST_DEVICE_ID, TEST_DEVICE_PSK)
        .await;

    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let explicit_url = "wss://10.0.1.99:4171/ws/deck".to_owned();
    let explicit_clone = explicit_url.clone();
    let http_task = tokio::spawn(async move {
        let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");
        let body = serde_json::json!({ "hub_wss_url": explicit_clone });
        send_api(&router, ApiReq::json_post(&path, &body)).await
    });

    let prov_env = peer.recv_provision_net().await;
    let Payload::ProvisionNet(ref prov) = prov_env.payload else {
        unreachable!();
    };
    assert!(prov.wifi_ssid.is_none());
    assert!(prov.wifi_pass.is_none());
    assert_eq!(prov.hub_wss_url.as_deref(), Some(explicit_url.as_str()));
    assert_eq!(prov.hub_cert_sha256, Some(expected_sha));

    peer.send_payload(
        Some(prov_env.seq),
        Payload::ProvisionNetAck(ProvisionNetAck {
            ok: true,
            wifi_configured: false,
            wss_configured: true,
            err: None,
            wifi_ip: None,
        }),
    )
    .await;

    let (status, val) = response_json(http_task.await.expect("join")).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: ProvisionNetResponse = serde_json::from_value(val).expect("parse");
    assert_eq!(
        parsed,
        ProvisionNetResponse {
            ok: true,
            wifi_configured: false,
            wss_configured: true,
            hub_wss_url: Some(explicit_url),
            wifi_ip: None,
            err: None,
        }
    );

    cancel.cancel();
    let _ = session_task.await;
}

#[tokio::test]
async fn provision_net_rejected_with_409_conflict_when_connected_over_wifi() {
    let state = make_hub_state();
    let tls_id = Arc::new(
        HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &["192.168.0.121".to_owned()])
            .expect("gen tls"),
    );
    let wss_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind wss");
    let wss_addr = wss_listener.local_addr().expect("local_addr");
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(wss_addr.port()),
        cert_sha256_hex: Some(hex::encode(tls_id.fingerprint_sha256())),
        cert_pem: Some(tls_id.cert_pem().to_owned()),
        suggested_wss_urls: vec![format!(
            "wss://192.168.0.121:{}{WSS_DECK_PATH}",
            wss_addr.port()
        )],
    });

    let cancel = CancellationToken::new();
    let wss_task = {
        let tls_clone = Arc::clone(&tls_id);
        let state_clone = Arc::clone(&state);
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            let _ =
                serve_wss_hub_listener(wss_listener, &tls_clone, state_clone, cancel_clone).await;
        })
    };

    let mut wifi_peer = MockWssPeer::connect(wss_addr, tls_id.fingerprint_sha256()).await;
    wifi_peer
        .authenticate(TEST_DEVICE_ID, TEST_DEVICE_PSK)
        .await;
    wait_until(Duration::from_secs(2), || state.active_device_count() == 1).await;

    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");
    let body = serde_json::json!({
        "wifi_ssid": "NewWiFi",
        "wifi_pass": "secret123",
        "hub_wss_url": null
    });
    let (status, resp_body) =
        response_json(send_api(&router, ApiReq::json_post(&path, &body)).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(resp_body["error"], "usb_required");
    assert_eq!(
        resp_body["message"],
        "Wi-Fi & WSS provisioning requires an active USB connection"
    );

    cancel.cancel();
    let _ = wss_task.await;
}

#[tokio::test]
async fn provision_net_rejects_ws_nuls_invalid_inputs_and_missing_wss_bind() {
    let state = make_hub_state();
    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");

    let bad_payloads = [
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "ws://192.168.0.121:4171/ws/deck" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss://" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss:///ws/deck" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss://192.168.0.121:4171/caf\u{00e9}" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss://user@192.168.0.121:4171/ws/deck" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss://192.168.0.121:4171/ws/deck#frag" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss://192.168.0.121:4171/ws/deck bad" }),
        serde_json::json!({ "wifi_ssid": "bad\x00ssid", "hub_wss_url": "wss://192.168.0.121:4171/ws/deck" }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "wifi_pass": "bad\x00pass" }),
        serde_json::json!({ "wifi_pass": "orphan-pass" }),
        serde_json::json!({ "wifi_ssid": "" }),
        serde_json::json!({ "wifi_ssid": "a".repeat(33) }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "wifi_pass": "p".repeat(65) }),
    ];
    for payload in bad_payloads {
        let (status, val) =
            response_json(send_api(&router, ApiReq::json_post(&path, &payload)).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "payload={payload}");
        assert_eq!(
            val["error"], "invalid_provision_request",
            "payload={payload}"
        );
    }

    // Missing --wss-bind (HubPairingInfo default) -> 400 wss_not_configured
    for payload in [
        serde_json::json!({ "wifi_ssid": "MyWiFi", "wifi_pass": "secret", "hub_wss_url": null }),
        serde_json::json!({ "wifi_ssid": "MyWiFi", "hub_wss_url": "wss://192.168.0.121:4171/ws/deck" }),
    ] {
        let (status, val) =
            response_json(send_api(&router, ApiReq::json_post(&path, &payload)).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "payload={payload}");
        assert_eq!(val["error"], "wss_not_configured", "payload={payload}");
    }

    // With --wss-bind active but device offline -> 404 device_offline
    let tls_id = HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &[]).expect("gen tls");
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(4171),
        cert_sha256_hex: Some(hex::encode(tls_id.fingerprint_sha256())),
        cert_pem: Some(tls_id.cert_pem().to_owned()),
        suggested_wss_urls: vec!["wss://192.168.0.121:4171/ws/deck".to_owned()],
    });
    let open_wifi = serde_json::json!({ "wifi_ssid": "MyWiFi", "wifi_pass": "" });
    let (status, val) =
        response_json(send_api(&router, ApiReq::json_post(&path, &open_wifi)).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(val["error"], "device_offline");
}

#[tokio::test]
async fn provision_net_enforces_auth_csrf_and_rejects_flasher_cors_origin() {
    let state = make_hub_state();
    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");

    let unauth = send_api(
        &router,
        ApiReq {
            token: None,
            ..ApiReq::json_post(&path, &serde_json::json!({}))
        },
    )
    .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let flasher_origin = send_api(
        &router,
        ApiReq {
            origin: Some("https://flash.openplaten.example"),
            ..ApiReq::json_post(&path, &serde_json::json!({}))
        },
    )
    .await;
    assert_eq!(flasher_origin.status(), StatusCode::FORBIDDEN);

    let wrong_ct = send_api(
        &router,
        ApiReq {
            body: Some("wifi_ssid=foo".to_owned()),
            content_type: Some("application/x-www-form-urlencoded"),
            ..ApiReq::json_post(&path, &serde_json::json!({}))
        },
    )
    .await;
    assert_eq!(wrong_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn provision_net_cleans_up_cleanly_on_usb_disconnect_before_ack() {
    let state = make_hub_state();
    let tls_id = HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &[]).expect("gen tls");
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(4171),
        cert_sha256_hex: Some(hex::encode(tls_id.fingerprint_sha256())),
        cert_pem: Some(tls_id.cert_pem().to_owned()),
        suggested_wss_urls: vec!["wss://192.168.0.121:4171/ws/deck".to_owned()],
    });

    let (hub_stream, deck_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut peer = MockUsbPeer::new(deck_stream);
    let _ = peer
        .authenticate_and_apply_scene(TEST_DEVICE_ID, TEST_DEVICE_PSK)
        .await;

    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let http_task = tokio::spawn(async move {
        let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");
        let body = serde_json::json!({ "wifi_ssid": "DropNet", "wifi_pass": "pw" });
        send_api(&router, ApiReq::json_post(&path, &body)).await
    });

    let _ = peer.recv_provision_net().await;
    drop(peer);

    let (status, val) = response_json(
        tokio::time::timeout(Duration::from_secs(3), http_task)
            .await
            .expect("http must resolve promptly on disconnect")
            .expect("join"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(val["error"], "session_unavailable");

    cancel.cancel();
    let _ = session_task.await;
}

#[tokio::test]
async fn provision_net_rejects_concurrent_request_with_409_provision_in_progress() {
    let state = make_hub_state();
    let tls_id = HubTlsIdentity::generate_ephemeral(TEST_HUB_ID, &[]).expect("gen tls");
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(4171),
        cert_sha256_hex: Some(hex::encode(tls_id.fingerprint_sha256())),
        cert_pem: Some(tls_id.cert_pem().to_owned()),
        suggested_wss_urls: vec!["wss://192.168.0.121:4171/ws/deck".to_owned()],
    });

    let (hub_stream, deck_stream) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_deck_session(
        hub_stream,
        ActiveTransport::Usb,
        Arc::clone(&state),
        cancel.clone(),
    ));

    let mut peer = MockUsbPeer::new(deck_stream);
    let _ = peer
        .authenticate_and_apply_scene(TEST_DEVICE_ID, TEST_DEVICE_PSK)
        .await;

    let router = build_router_with_port(Arc::clone(&state), Some(4170));
    let path = format!("/api/v1/devices/{TEST_DEVICE_ID}/provision-net");

    // Request #1 enters in-flight state
    let router1 = router.clone();
    let path1 = path.clone();
    let req1_task = tokio::spawn(async move {
        let body = serde_json::json!({ "wifi_ssid": "FirstNet", "wifi_pass": "pw1" });
        send_api(&router1, ApiReq::json_post(&path1, &body)).await
    });

    // Wait until ProvisionNet #1 has been received on the USB wire (in-flight awaiting ACK)
    let prov_env = peer.recv_provision_net().await;

    // Concurrent Request #2 MUST immediately fail with 409 provision_in_progress
    let body2 = serde_json::json!({ "wifi_ssid": "SecondNet", "wifi_pass": "pw2" });
    let (status2, val2) =
        response_json(send_api(&router, ApiReq::json_post(&path, &body2)).await).await;
    assert_eq!(status2, StatusCode::CONFLICT);
    assert_eq!(val2["error"], "provision_in_progress");

    // Complete Request #1 cleanly and verify 200 OK
    peer.send_payload(
        Some(prov_env.seq),
        Payload::ProvisionNetAck(ProvisionNetAck {
            ok: true,
            wifi_configured: true,
            wss_configured: true,
            err: None,
            wifi_ip: Some("192.168.0.91".to_owned()),
        }),
    )
    .await;

    let (status1, val1) = response_json(req1_task.await.expect("join req1")).await;
    assert_eq!(status1, StatusCode::OK);
    assert_eq!(val1["ok"], true);

    cancel.cancel();
    let _ = session_task.await;
}
