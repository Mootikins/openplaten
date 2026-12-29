//! Hardened loopback Control API (`docs/ARCHITECTURE.md` §4.2 & §7.3).
//!
//! Security middleware enforced on ALL routes:
//! 1. Duplicate header rejection (`Host`, `Origin`, `Authorization`, `Content-Type`).
//! 2. Strict `Host` header validation (`127.0.0.1[:port]`, `localhost[:port]`, `[::1][:port]`,
//!    rejecting port `0` and enforcing exact bound port when configured) defeating DNS rebinding.
//! 3. Strict `Origin` header validation (loopback `http://...` globally; optional configured
//!    HTTPS `allowed_flasher_origins` + `OPTIONS` preflight ONLY for
//!    `/api/v1/devices/{id}/release-serial` and `/api/v1/devices/{id}/reclaim-serial`).
//! 4. Constant-time Bearer token authentication (`subtle::ConstantTimeEq`) on EVERY non-preflight
//!    endpoint.
//! 5. Unconditional `Content-Type: application/json` enforcement on ALL `POST`/`PUT`/`PATCH`/`DELETE`
//!    mutations (defeating HTML form-POST CSRF) + 64 KiB body limit.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use openplaten_agent::{AgentCommand, AgentResponse, AudioAppInfo};
use openplaten_assets::{
    AssetError, DEFAULT_ICON_SIZE_PX, DEFAULT_STROKE_WIDTH_X10, IconSearchResult, IconSpec,
    MAX_ICON_SIZE_PX, MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10, lucide_exists,
    normalize_icon_name, render_lucide_svg, search_icons,
};
use openplaten_protocol::{
    MAX_HUB_CERT_PEM_LEN, MAX_HUB_WSS_URL_LEN, MAX_WIFI_PASS_LEN, MAX_WIFI_SSID_LEN, OverlayItem,
    OverlayShow, ProvisionNet,
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::assets::{
    AssetMetadata, DEFAULT_ASSET_MAX_DIM, HubAssetError, IngestAssetOptions, parse_asset_format,
    parse_asset_target,
};
use crate::meta_widgets::{
    MetaWidgetError, MetaWidgetTemplate, from_lua_template, is_builtin_meta_widget_id,
};
use crate::router::TargetInfo;
use crate::scene::{ButtonAction, SceneDocument};
use crate::serial::{
    DEFAULT_RELEASE_TTL_SECS, MAX_RELEASE_TTL_SECS, MIN_RELEASE_TTL_SECS, SerialError,
};
use crate::session::{
    DeleteMetaWidgetOutcome, DeviceConfigError, DeviceSnapshot, HubPairingInfo, HubState,
    LiveStateSnapshot, MAX_TOAST_DURATION_MS, MIN_TOAST_DURATION_MS, PairDeviceError, ProfileError,
    ProfileSummary, SceneUpdateError, ScriptApiError, SessionControlError, SyncInstancesError,
    SyncInstancesRequest,
};
use crate::store::{DEFAULT_PROFILE_ID, DeviceDisplayPowerConfig, validate_profile_id};

/// Maximum allowed HTTP request body size on standard Control API routes (64 KiB).
pub const MAX_API_BODY_BYTES: usize = 64 * 1024;

/// Maximum allowed HTTP request body size on `POST /api/v1/assets` (2 MiB JSON ≈ 1.5 MiB raw image).
pub const MAX_ASSET_API_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
struct ApiMiddlewareState {
    hub: Arc<HubState>,
    expected_port: Option<u16>,
}

#[derive(Debug, Serialize)]
struct ApiErrorBody {
    error: &'static str,
    message: String,
}

fn json_error(status: StatusCode, error: &'static str, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiErrorBody {
            error,
            message: message.into(),
        }),
    )
        .into_response()
}

/// Build the hardened loopback Control API [`Router`] without binding a fixed port check
/// (convenient for in-memory `tower::ServiceExt::oneshot` tests).
pub fn build_router(state: Arc<HubState>) -> Router {
    build_router_with_port(state, None)
}

/// Build the hardened loopback Control API [`Router`] enforcing an exact bound port on `Host`
/// when `expected_port` is `Some(port)`.
pub fn build_router_with_port(state: Arc<HubState>, expected_port: Option<u16>) -> Router {
    let mw_state = ApiMiddlewareState {
        hub: Arc::clone(&state),
        expected_port,
    };

    let standard_api = Router::new()
        .route("/api/v1/health", get(handle_health))
        .route("/api/v1/devices", get(handle_list_devices))
        .route("/api/v1/devices/pair", post(handle_pair_device))
        .route(
            "/api/v1/devices/{id}/release-serial",
            post(handle_release_serial),
        )
        .route(
            "/api/v1/devices/{id}/reclaim-serial",
            post(handle_reclaim_serial),
        )
        .route(
            "/api/v1/devices/{id}/scene/resync",
            post(handle_scene_resync),
        )
        .route(
            "/api/v1/devices/{id}/provision-net",
            post(handle_provision_net),
        )
        .route(
            "/api/v1/devices/{id}/profile",
            put(handle_set_device_profile),
        )
        .route(
            "/api/v1/devices/{id}/display-power",
            put(handle_set_device_display_power),
        )
        .route("/api/v1/targets", get(handle_list_targets))
        .route("/api/v1/targets/active", post(handle_set_active_target))
        .route(
            "/api/v1/profiles",
            get(handle_list_profiles).post(handle_create_profile),
        )
        .route(
            "/api/v1/profiles/{id}",
            axum::routing::delete(handle_delete_profile),
        )
        .route(
            "/api/v1/profiles/{id}/scene",
            get(handle_get_profile_scene).put(handle_put_profile_scene),
        )
        .route("/api/v1/scene", get(handle_get_scene).put(handle_put_scene))
        .route("/api/v1/live-state", get(handle_get_live_state))
        .route("/api/v1/meta-widgets", get(handle_list_meta_widgets))
        .route(
            "/api/v1/meta-widgets/eval-lua",
            post(handle_eval_meta_widget_lua),
        )
        .route(
            "/api/v1/meta-widgets/{id}",
            put(handle_put_meta_widget).delete(handle_delete_meta_widget),
        )
        .route(
            "/api/v1/meta-widgets/{id}/sync-instances",
            post(handle_sync_meta_widget_instances),
        )
        .route("/api/v1/toast", post(handle_toast))
        .route(
            "/api/v1/overlay",
            post(handle_overlay_show).delete(handle_overlay_dismiss),
        )
        .route("/api/v1/actions/test", post(handle_test_action))
        .route("/api/v1/hub/pairing", get(handle_hub_pairing))
        .route("/api/v1/system/windows", get(handle_get_windows_status))
        .route("/api/v1/system/platform", get(handle_get_platform_status))
        .route("/api/v1/system/autostart", post(handle_set_autostart))
        .route("/api/v1/icons", get(handle_search_icons))
        .route("/api/v1/icons/render", post(handle_render_icon))
        .route("/api/v1/icons/{name}", get(handle_get_icon_svg))
        .route("/api/v1/scripts", get(handle_list_scripts))
        .route("/api/v1/scripts/reload", post(handle_reload_scripts))
        .route(
            "/api/v1/scripts/{*path}",
            get(handle_get_script)
                .put(handle_put_script)
                .delete(handle_delete_script),
        )
        .layer(DefaultBodyLimit::max(MAX_API_BODY_BYTES));

    let asset_api = Router::new()
        .route(
            "/api/v1/assets",
            get(handle_list_assets).post(handle_upload_asset),
        )
        .layer(DefaultBodyLimit::max(MAX_ASSET_API_BODY_BYTES));

    standard_api
        .merge(asset_api)
        .layer(middleware::from_fn_with_state(
            mw_state,
            security_middleware,
        ))
        .with_state(state)
}

async fn security_middleware(
    State(mw): State<ApiMiddlewareState>,
    req: Request,
    next: Next,
) -> Response {
    let headers = req.headers();
    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    // 1. Reject duplicate security-sensitive headers to prevent parser/proxy smuggling.
    if has_duplicate_header(headers, header::HOST) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_host",
            "duplicate Host header",
        );
    }
    if has_duplicate_header(headers, header::ORIGIN) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_origin",
            "duplicate Origin header",
        );
    }
    if has_duplicate_header(headers, header::AUTHORIZATION) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "duplicate_authorization",
            "duplicate Authorization header",
        );
    }
    if has_duplicate_header(headers, header::CONTENT_TYPE) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "duplicate_content_type",
            "duplicate Content-Type header",
        );
    }

    // 2. Strict `Host` validation (loopback + non-zero port + exact bound port if configured).
    if let Err(msg) = validate_host_header(headers, mw.expected_port) {
        return json_error(StatusCode::FORBIDDEN, "invalid_host", msg);
    }

    // 3. Strict `Origin` validation (loopback http:// globally; configured HTTPS flasher origins
    //    STRICTLY scoped to `/api/v1/devices/{id}/release-serial` and `/reclaim-serial`).
    let cors_flasher_origin =
        match validate_origin_header(headers, &path, &mw.hub.config().allowed_flasher_origins) {
            Ok(matched) => matched,
            Err(msg) => return json_error(StatusCode::FORBIDDEN, "invalid_origin", msg),
        };

    // Handle CORS preflight `OPTIONS` ONLY for configured HTTPS flasher origins on serial routes.
    if method == Method::OPTIONS {
        if let Some(origin_val) = cors_flasher_origin {
            return build_cors_preflight_response(&origin_val);
        }
        return json_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "OPTIONS preflight is only permitted for configured flasher origins on serial endpoints",
        );
    }

    // 4. Mandatory constant-time Bearer token auth on ALL endpoints.
    if !validate_bearer_auth(headers, &mw.hub) {
        let mut resp = json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        );
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"openplaten-hub\""),
        );
        return resp;
    }

    // 5. Unconditional `Content-Type: application/json` enforcement on ALL mutation methods.
    if let Err(msg) = validate_mutation_content_type(&method, headers) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            msg,
        );
    }

    let mut response = next.run(req).await;

    if let Some(origin_val) = cors_flasher_origin
        && let Ok(hv) = HeaderValue::from_str(&origin_val)
    {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }

    response
}

fn has_duplicate_header(headers: &HeaderMap, name: header::HeaderName) -> bool {
    headers.get_all(name).iter().count() > 1
}

fn build_cors_preflight_response(origin: &str) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Ok(hv) = HeaderValue::from_str(origin) {
        resp.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
    }
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, OPTIONS"),
    );
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type"),
    );
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Origin"));
    resp
}

fn is_flasher_serial_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/devices/") else {
        return false;
    };
    let Some((device_seg, action)) = rest.split_once('/') else {
        return false;
    };
    !device_seg.is_empty()
        && !device_seg.contains('/')
        && matches!(action, "release-serial" | "reclaim-serial")
}

fn validate_host_header(
    headers: &HeaderMap,
    expected_port: Option<u16>,
) -> Result<(), &'static str> {
    let Some(raw) = headers.get(header::HOST) else {
        return Err("missing Host header");
    };
    let host = raw
        .to_str()
        .map_err(|_| "Host header is not valid UTF-8")?
        .trim();
    if is_loopback_authority(host, expected_port) {
        Ok(())
    } else {
        Err("Host header must be a valid loopback address matching the bound port")
    }
}

/// Returns `Ok(Some(origin))` when the request carries an explicitly allowed HTTPS flasher
/// origin on a serial-release/reclaim route, `Ok(None)` for absent or loopback `http://` origin,
/// and `Err(...)` for any disallowed origin.
fn validate_origin_header(
    headers: &HeaderMap,
    path: &str,
    allowed_flasher_origins: &[String],
) -> Result<Option<String>, &'static str> {
    let Some(raw) = headers.get(header::ORIGIN) else {
        return Ok(None);
    };
    let origin = raw
        .to_str()
        .map_err(|_| "Origin header is not valid UTF-8")?
        .trim();

    if let Some(authority) = origin.strip_prefix("http://") {
        if is_loopback_authority(authority, None) {
            return Ok(None);
        }
        return Err("Origin header must be http://127.0.0.1, http://localhost, or http://[::1]");
    }

    if is_flasher_serial_path(path)
        && allowed_flasher_origins
            .iter()
            .any(|allowed| allowed == origin)
    {
        return Ok(Some(origin.to_owned()));
    }

    Err("Origin header is not permitted for this endpoint")
}

/// Validates that `authority` is strictly `127.0.0.1[:port]`, `localhost[:port]`,
/// or `[::1][:port]` with non-zero port and matching `expected_port` when specified.
fn is_loopback_authority(authority: &str, expected_port: Option<u16>) -> bool {
    if authority.is_empty() {
        return false;
    }

    let port = if let Some(rest) = authority.strip_prefix("[::1]") {
        if rest.is_empty() {
            None
        } else {
            let Some(p) = parse_nonzero_port_suffix(rest) else {
                return false;
            };
            Some(p)
        }
    } else {
        let (host, port_str) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        let is_loopback_host = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost");
        if !is_loopback_host {
            return false;
        }
        match port_str {
            None => None,
            Some(p) => {
                let Some(parsed) = parse_nonzero_port(p) else {
                    return false;
                };
                Some(parsed)
            }
        }
    };

    match expected_port {
        None => true,
        Some(exp) => match port {
            Some(actual) => actual == exp,
            None => exp == 80,
        },
    }
}

fn parse_nonzero_port_suffix(rest: &str) -> Option<u16> {
    let port_str = rest.strip_prefix(':')?;
    parse_nonzero_port(port_str)
}

fn parse_nonzero_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port_str.parse::<u16>().ok()?;
    (port != 0).then_some(port)
}

fn validate_bearer_auth(headers: &HeaderMap, state: &HubState) -> bool {
    let Some(raw) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(value) = raw.to_str() else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    state.config().api_token.verify(token)
}

fn validate_mutation_content_type(
    method: &Method,
    headers: &HeaderMap,
) -> Result<(), &'static str> {
    if !matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return Ok(());
    }

    let Some(raw_ct) = headers.get(header::CONTENT_TYPE) else {
        return Err("mutation requests must specify Content-Type: application/json");
    };
    let ct = raw_ct
        .to_str()
        .map_err(|_| "Content-Type header is not valid UTF-8")?;
    let media_type = ct.split(';').next().unwrap_or("").trim();
    if media_type.eq_ignore_ascii_case("application/json") {
        Ok(())
    } else {
        Err("mutation requests must use Content-Type: application/json")
    }
}

// --- Route Handlers ---

#[derive(Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub hub_id: String,
    pub active_devices: usize,
    pub target_count: usize,
    pub active_target: Option<String>,
    pub scene_revision: u64,
}

async fn handle_health(State(state): State<Arc<HubState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_owned(),
        hub_id: state.config().hub_id.clone(),
        active_devices: state.active_device_count(),
        target_count: state.targets().target_count(),
        active_target: state.targets().active_target_id(),
        scene_revision: state.scene_snapshot().revision,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DevicesResponse {
    pub devices: Vec<DeviceSnapshot>,
}

async fn handle_list_devices(State(state): State<Arc<HubState>>) -> Json<DevicesResponse> {
    Json(DevicesResponse {
        devices: state.device_snapshots(),
    })
}

/// Request payload for `POST /api/v1/devices/pair`.
#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct PairDeviceRequest {
    pub device_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub psk_hex: Option<String>,
}

impl std::fmt::Debug for PairDeviceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairDeviceRequest")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("psk_hex", &self.psk_hex.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Response payload for `POST /api/v1/devices/pair`.
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct PairDeviceResponse {
    pub device_id: String,
    pub name: String,
    pub psk_hex: String,
    #[zeroize(skip)]
    pub already_paired: bool,
}

impl std::fmt::Debug for PairDeviceResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairDeviceResponse")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("psk_hex", &"[REDACTED]")
            .field("already_paired", &self.already_paired)
            .finish()
    }
}

async fn handle_pair_device(
    State(state): State<Arc<HubState>>,
    Json(body): Json<PairDeviceRequest>,
) -> Response {
    let join_res = tokio::task::spawn_blocking(move || {
        let mut body = body;
        let res = state.pair_device(
            &body.device_id,
            body.name.as_deref(),
            body.psk_hex.as_deref(),
        );
        body.zeroize();
        res
    })
    .await;

    match join_res {
        Ok(Ok(mut outcome)) => {
            let resp = PairDeviceResponse {
                device_id: std::mem::take(&mut outcome.device_id),
                name: std::mem::take(&mut outcome.name),
                psk_hex: std::mem::take(&mut outcome.psk_hex),
                already_paired: outcome.already_paired,
            };
            (StatusCode::OK, Json(resp)).into_response()
        }
        Ok(Err(PairDeviceError::InvalidDeviceId(msg))) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_device_id", msg)
        }
        Ok(Err(PairDeviceError::InvalidName(msg))) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_device_name", msg)
        }
        Ok(Err(PairDeviceError::InvalidPsk(msg))) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_psk", msg)
        }
        Ok(Err(PairDeviceError::Persist(err))) => {
            tracing::error!(error = %err, "failed persisting paired device keys");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "persist_failed",
                "failed to persist paired device keys",
            )
        }
        Ok(Err(PairDeviceError::LockPoisoned)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "pair_device_failed",
            "paired device registry temporarily unavailable",
        ),
        Err(err) => {
            tracing::error!(error = %err, "pair device task failed");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "pair_device_failed",
                "pair device task failed",
            )
        }
    }
}

const fn default_ttl_secs() -> u64 {
    DEFAULT_RELEASE_TTL_SECS
}

#[derive(Debug, Deserialize)]
pub struct ReleaseSerialRequest {
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReleaseSerialResponse {
    pub device_id: String,
    pub released: bool,
    pub ttl_secs: u64,
    pub closed_sessions: usize,
    pub all_handles_closed: bool,
}

async fn handle_release_serial(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ReleaseSerialRequest>,
) -> Response {
    let clamped = body
        .ttl_secs
        .clamp(MIN_RELEASE_TTL_SECS, MAX_RELEASE_TTL_SECS);
    match state
        .release_serial_and_wait(&id, Duration::from_secs(clamped))
        .await
    {
        Ok(outcome) => (
            StatusCode::OK,
            Json(ReleaseSerialResponse {
                device_id: id,
                released: true,
                ttl_secs: outcome.ttl_secs,
                closed_sessions: outcome.closed_sessions,
                all_handles_closed: outcome.all_handles_closed,
            }),
        )
            .into_response(),
        Err(SerialError::TooManyLeases) => json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_leases",
            "active serial release lease table is full",
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "serial_release_failed",
            err.to_string(),
        ),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReclaimSerialResponse {
    pub device_id: String,
    pub reclaimed: bool,
    pub had_lease: bool,
}

async fn handle_reclaim_serial(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Json<ReclaimSerialResponse> {
    let had_lease = state.reclaim_serial(&id);
    Json(ReclaimSerialResponse {
        device_id: id,
        reclaimed: true,
        had_lease,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TargetsResponse {
    pub active_target: Option<String>,
    pub targets: Vec<TargetInfo>,
}

async fn handle_list_targets(State(state): State<Arc<HubState>>) -> Json<TargetsResponse> {
    let targets = state.targets().list_targets().await;
    Json(TargetsResponse {
        active_target: state.targets().active_target_id(),
        targets,
    })
}

#[derive(Debug, Deserialize)]
pub struct SetActiveTargetRequest {
    pub target_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetActiveTargetResponse {
    pub active_target: String,
}

async fn handle_set_active_target(
    State(state): State<Arc<HubState>>,
    Json(body): Json<SetActiveTargetRequest>,
) -> Response {
    match state.targets().set_active_target(&body.target_id) {
        Ok(active_target) => {
            state.notify_active_target_changed();
            let _ = state.sync_target_bound_tab(&active_target);
            (
                StatusCode::OK,
                Json(SetActiveTargetResponse { active_target }),
            )
                .into_response()
        }
        Err(err) => json_error(StatusCode::NOT_FOUND, "unknown_target", err.to_string()),
    }
}

async fn handle_get_live_state(State(state): State<Arc<HubState>>) -> Json<LiveStateSnapshot> {
    Json(state.live_state_snapshot())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SceneResyncResponse {
    pub device_id: String,
    pub scene_revision: u64,
    pub queued: bool,
}

async fn handle_scene_resync(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.trigger_scene_resync(&id) {
        Ok(scene_revision) => (
            StatusCode::OK,
            Json(SceneResyncResponse {
                device_id: id,
                scene_revision,
                queued: true,
            }),
        )
            .into_response(),
        Err(SessionControlError::DeviceOffline(dev)) => json_error(
            StatusCode::NOT_FOUND,
            "device_offline",
            format!("device `{dev}` is not currently connected"),
        ),
        Err(err) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_busy",
            err.to_string(),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct SceneProfileQuery {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProfilesListResponse {
    pub profiles: Vec<ProfileSummary>,
}

#[derive(Debug, Deserialize)]
pub struct CreateProfileRequest {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub clone_from: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteProfileResponse {
    pub deleted: bool,
    pub id: String,
    pub reassigned_devices: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct SetDeviceProfileRequest {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetDeviceProfileResponse {
    pub device_id: String,
    pub scene_profile: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetDeviceDisplayPowerResponse {
    pub device_id: String,
    pub display_power: DeviceDisplayPowerConfig,
    pub pushed: bool,
}

fn profile_error_response(err: ProfileError) -> Response {
    match err {
        ProfileError::InvalidId(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_profile_id", msg)
        }
        ProfileError::InvalidName(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_profile_name", msg)
        }
        ProfileError::CannotModifyDefault(msg) => {
            json_error(StatusCode::BAD_REQUEST, "cannot_modify_default", msg)
        }
        ProfileError::AlreadyExists(id) => json_error(
            StatusCode::CONFLICT,
            "profile_exists",
            format!("profile `{id}` already exists"),
        ),
        ProfileError::NotFound(id) => json_error(
            StatusCode::NOT_FOUND,
            "profile_not_found",
            format!("profile `{id}` not found"),
        ),
        ProfileError::TooManyProfiles => json_error(
            StatusCode::BAD_REQUEST,
            "too_many_profiles",
            err.to_string(),
        ),
        ProfileError::InvalidScene(err) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_scene", err.to_string())
        }
        ProfileError::Persist(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persist_failed",
            err.to_string(),
        ),
    }
}

fn device_config_error_response(err: DeviceConfigError) -> Response {
    match err {
        DeviceConfigError::DeviceNotFound(id) => json_error(
            StatusCode::NOT_FOUND,
            "device_not_found",
            format!("device `{id}` not found"),
        ),
        DeviceConfigError::InvalidProfileId(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_profile_id", msg)
        }
        DeviceConfigError::ProfileNotFound(id) => json_error(
            StatusCode::NOT_FOUND,
            "profile_not_found",
            format!("profile `{id}` not found"),
        ),
        DeviceConfigError::InvalidDisplayPower(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_display_power", msg)
        }
        DeviceConfigError::Persist(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persist_failed",
            err.to_string(),
        ),
    }
}

async fn handle_list_profiles(State(state): State<Arc<HubState>>) -> Json<ProfilesListResponse> {
    Json(ProfilesListResponse {
        profiles: state.list_profiles(),
    })
}

async fn handle_create_profile(
    State(state): State<Arc<HubState>>,
    Json(body): Json<CreateProfileRequest>,
) -> Response {
    match state
        .create_profile(&body.id, body.name.as_deref(), body.clone_from.as_deref())
        .await
    {
        Ok(summary) => (StatusCode::CREATED, Json(summary)).into_response(),
        Err(err) => profile_error_response(err),
    }
}

async fn handle_delete_profile(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.delete_profile(&id).await {
        Ok(reassigned_devices) => (
            StatusCode::OK,
            Json(DeleteProfileResponse {
                deleted: true,
                id,
                reassigned_devices,
            }),
        )
            .into_response(),
        Err(err) => profile_error_response(err),
    }
}

async fn handle_get_profile_scene(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(err) = validate_profile_id(&id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_profile_id",
            err.to_string(),
        );
    }
    match state.profile_scene_snapshot(&id) {
        Some(scene) => (StatusCode::OK, Json((*scene).clone())).into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            "profile_not_found",
            format!("profile `{id}` not found"),
        ),
    }
}

async fn handle_put_profile_scene(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(scene): Json<SceneDocument>,
) -> Response {
    match state.update_profile_scene_and_broadcast(&id, scene).await {
        Ok(updated) => (StatusCode::OK, Json((*updated).clone())).into_response(),
        Err(err) => profile_error_response(err),
    }
}

async fn handle_set_device_profile(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<SetDeviceProfileRequest>,
) -> Response {
    let dev_id = id.clone();
    let profile = body.profile;
    match tokio::task::spawn_blocking(move || state.set_device_profile(&dev_id, profile.as_deref()))
        .await
    {
        Ok(Ok(scene_profile)) => (
            StatusCode::OK,
            Json(SetDeviceProfileResponse {
                device_id: id,
                scene_profile,
            }),
        )
            .into_response(),
        Ok(Err(err)) => device_config_error_response(err),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "device_profile_task_failed",
            err.to_string(),
        ),
    }
}

async fn handle_set_device_display_power(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<DeviceDisplayPowerConfig>,
) -> Response {
    let dev_id = id.clone();
    match tokio::task::spawn_blocking(move || state.set_device_display_power(&dev_id, body)).await {
        Ok(Ok(pushed)) => (
            StatusCode::OK,
            Json(SetDeviceDisplayPowerResponse {
                device_id: id,
                display_power: body,
                pushed,
            }),
        )
            .into_response(),
        Ok(Err(err)) => device_config_error_response(err),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "display_power_task_failed",
            err.to_string(),
        ),
    }
}

async fn handle_get_scene(
    State(state): State<Arc<HubState>>,
    Query(query): Query<SceneProfileQuery>,
) -> Response {
    let profile_id = query.profile.as_deref().unwrap_or(DEFAULT_PROFILE_ID);
    if let Err(err) = validate_profile_id(profile_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_profile_id",
            err.to_string(),
        );
    }
    match state.profile_scene_snapshot(profile_id) {
        Some(scene) => (StatusCode::OK, Json((*scene).clone())).into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            "profile_not_found",
            format!("profile `{profile_id}` not found"),
        ),
    }
}

async fn handle_put_scene(
    State(state): State<Arc<HubState>>,
    Query(query): Query<SceneProfileQuery>,
    Json(scene): Json<SceneDocument>,
) -> Response {
    if let Some(ref pid) = query.profile {
        return match state.update_profile_scene_and_broadcast(pid, scene).await {
            Ok(updated) => (StatusCode::OK, Json((*updated).clone())).into_response(),
            Err(err) => profile_error_response(err),
        };
    }
    match state.update_scene_and_broadcast(scene).await {
        Ok(updated) => (StatusCode::OK, Json((*updated).clone())).into_response(),
        Err(SceneUpdateError::Invalid(err)) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_scene", err.to_string())
        }
        Err(SceneUpdateError::Persist(err)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persist_failed",
            err.to_string(),
        ),
    }
}

const fn default_asset_max_dim() -> u16 {
    DEFAULT_ASSET_MAX_DIM
}

#[derive(Debug, Deserialize)]
pub struct UploadAssetRequest {
    pub data_base64: String,
    #[serde(default = "default_asset_max_dim")]
    pub max_width: u16,
    #[serde(default = "default_asset_max_dim")]
    pub max_height: u16,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AssetsListResponse {
    pub assets: Vec<AssetMetadata>,
}

async fn handle_list_assets(State(state): State<Arc<HubState>>) -> Json<AssetsListResponse> {
    Json(AssetsListResponse {
        assets: state.assets().list_metadata(),
    })
}

async fn handle_upload_asset(
    State(state): State<Arc<HubState>>,
    Json(body): Json<UploadAssetRequest>,
) -> Response {
    let format = match body.format.as_deref() {
        Some(raw) => match parse_asset_format(raw) {
            Ok(fmt) => Some(fmt),
            Err(err) => {
                return json_error(StatusCode::BAD_REQUEST, "invalid_asset", err.to_string());
            }
        },
        None => None,
    };
    let target = match body.target.as_deref() {
        Some(raw) => match parse_asset_target(raw) {
            Ok(t) => t,
            Err(err) => {
                return json_error(StatusCode::BAD_REQUEST, "invalid_asset", err.to_string());
            }
        },
        None => openplaten_protocol::AssetTarget::Flash,
    };

    let raw_bytes = match base64::engine::general_purpose::STANDARD.decode(body.data_base64.trim())
    {
        Ok(bytes) => bytes,
        Err(err) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_base64",
                format!("invalid data_base64 payload: {err}"),
            );
        }
    };

    let opts = IngestAssetOptions {
        max_width: body.max_width,
        max_height: body.max_height,
        mime: body.mime,
        format,
        target,
        ..IngestAssetOptions::default()
    };

    let Ok(permit) = state.acquire_transcode_permit().await else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "transcoder_unavailable",
            "asset transcoder unavailable",
        );
    };

    let assets = Arc::clone(state.assets());
    let disk_store = state.store().cloned();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let meta = assets.ingest(&raw_bytes, &opts)?;
        if let Some(ref store) = disk_store
            && let Ok(hash16) = crate::assets::parse_hash16_hex(&meta.hash16_hex)
            && let Some(encoded) = assets.get_by_hash16(&hash16)
            && let Err(err) = store.save_asset_blob(&encoded)
        {
            tracing::warn!(
                hash16 = %meta.hash16_hex,
                error = %err,
                "failed persisting uploaded LVGL asset blob to disk"
            );
        }
        Ok::<AssetMetadata, HubAssetError>(meta)
    })
    .await;

    match result {
        Ok(Ok(meta)) => (StatusCode::OK, Json(meta)).into_response(),
        Ok(Err(err @ HubAssetError::UploadTooLarge { .. })) => json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "asset_too_large",
            err.to_string(),
        ),
        Ok(Err(err)) => json_error(StatusCode::BAD_REQUEST, "invalid_asset", err.to_string()),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "transcode_task_failed",
            err.to_string(),
        ),
    }
}

const fn default_toast_duration_ms() -> u32 {
    2000
}

#[derive(Debug, Deserialize)]
pub struct ToastRequest {
    pub message: String,
    #[serde(default = "default_toast_duration_ms")]
    pub duration_ms: u32,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ToastResponse {
    pub sent: bool,
    pub delivered_devices: usize,
}

async fn handle_toast(
    State(state): State<Arc<HubState>>,
    Json(body): Json<ToastRequest>,
) -> Response {
    if body.message.trim().is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_toast",
            "toast message cannot be empty",
        );
    }
    if body.message.len() > openplaten_protocol::MAX_MESSAGE_LEN {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_toast",
            format!(
                "toast message length {} exceeds maximum {} bytes",
                body.message.len(),
                openplaten_protocol::MAX_MESSAGE_LEN
            ),
        );
    }
    if body.message.chars().any(char::is_control) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_toast",
            "toast message cannot contain control characters",
        );
    }
    if !(MIN_TOAST_DURATION_MS..=MAX_TOAST_DURATION_MS).contains(&body.duration_ms) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_toast",
            format!(
                "toast duration_ms must be in {MIN_TOAST_DURATION_MS}..={MAX_TOAST_DURATION_MS}"
            ),
        );
    }

    if let Some(ref device_id) = body.device_id {
        match state.send_toast_to_device(device_id, body.message, body.duration_ms) {
            Ok(()) => (
                StatusCode::OK,
                Json(ToastResponse {
                    sent: true,
                    delivered_devices: 1,
                }),
            )
                .into_response(),
            Err(SessionControlError::DeviceOffline(dev)) => json_error(
                StatusCode::NOT_FOUND,
                "device_offline",
                format!("device `{dev}` is not currently connected"),
            ),
            Err(err) => json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "session_busy",
                err.to_string(),
            ),
        }
    } else {
        let delivered = state.broadcast_toast(body.message, body.duration_ms);
        (
            StatusCode::OK,
            Json(ToastResponse {
                sent: delivered > 0,
                delivered_devices: delivered,
            }),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize)]
pub struct OverlayShowRequest {
    pub overlay_id: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    pub items: Vec<OverlayItem>,
    #[serde(default)]
    pub timeout_ms: Option<u32>,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct OverlayDismissQuery {
    #[serde(default)]
    pub overlay_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct OverlayDismissBody {
    #[serde(default)]
    pub overlay_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OverlayActionResponse {
    pub sent: usize,
}

fn overlay_session_err_response(err: SessionControlError) -> Response {
    match err {
        SessionControlError::DeviceOffline(dev) => json_error(
            StatusCode::NOT_FOUND,
            "device_offline",
            format!("device `{dev}` is not currently connected"),
        ),
        SessionControlError::InvalidOverlay(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_overlay", msg)
        }
        SessionControlError::Unsupported(dev) => json_error(
            StatusCode::NOT_IMPLEMENTED,
            "overlay_unsupported",
            format!("device `{dev}` does not support overlay modals"),
        ),
        SessionControlError::RateLimited(dev) => json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!("overlay rate limit exceeded for `{dev}`"),
        ),
        other => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_busy",
            other.to_string(),
        ),
    }
}

async fn handle_overlay_show(
    State(state): State<Arc<HubState>>,
    Json(body): Json<OverlayShowRequest>,
) -> Response {
    let raw = OverlayShow {
        overlay_id: body.overlay_id,
        title: body.title,
        subtitle: body.subtitle,
        items: body.items,
        timeout_ms: body.timeout_ms,
    };
    let overlay = match HubState::sanitize_overlay_show(raw) {
        Ok(ov) => ov,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, "invalid_overlay", msg),
    };

    if let Some(ref device_id) = body.device_id {
        match state.send_overlay_show_to_device(device_id, overlay) {
            Ok(()) => (StatusCode::OK, Json(OverlayActionResponse { sent: 1 })).into_response(),
            Err(err) => overlay_session_err_response(err),
        }
    } else {
        match state.broadcast_overlay_show(overlay) {
            Ok(sent) => (StatusCode::OK, Json(OverlayActionResponse { sent })).into_response(),
            Err(msg) => json_error(StatusCode::BAD_REQUEST, "invalid_overlay", msg),
        }
    }
}

async fn handle_overlay_dismiss(
    State(state): State<Arc<HubState>>,
    Query(query): Query<OverlayDismissQuery>,
    body: Bytes,
) -> Response {
    let body_parsed = if body.iter().all(u8::is_ascii_whitespace) {
        OverlayDismissBody::default()
    } else {
        match serde_json::from_slice::<OverlayDismissBody>(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_overlay",
                    format!("invalid JSON body: {err}"),
                );
            }
        }
    };
    let candidate = query.overlay_id.or(body_parsed.overlay_id);
    let device_id = query.device_id.or(body_parsed.device_id);
    let overlay_id = match HubState::validate_overlay_dismiss_id(candidate) {
        Ok(id) => id,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, "invalid_overlay", msg),
    };

    if let Some(ref dev_id) = device_id {
        match state.send_overlay_dismiss_to_device(dev_id, overlay_id) {
            Ok(()) => (StatusCode::OK, Json(OverlayActionResponse { sent: 1 })).into_response(),
            Err(err) => overlay_session_err_response(err),
        }
    } else {
        let sent = state.broadcast_overlay_dismiss(overlay_id);
        (StatusCode::OK, Json(OverlayActionResponse { sent })).into_response()
    }
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct ProvisionNetRequest {
    #[serde(default)]
    pub wifi_ssid: Option<String>,
    #[serde(default)]
    pub wifi_pass: Option<String>,
    #[serde(default)]
    pub hub_wss_url: Option<String>,
}

impl std::fmt::Debug for ProvisionNetRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvisionNetRequest")
            .field("wifi_ssid", &self.wifi_ssid)
            .field("wifi_pass", &self.wifi_pass.as_ref().map(|_| "[REDACTED]"))
            .field("hub_wss_url", &self.hub_wss_url)
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvisionNetResponse {
    pub ok: bool,
    pub wifi_configured: bool,
    pub wss_configured: bool,
    pub hub_wss_url: Option<String>,
    pub wifi_ip: Option<String>,
    pub err: Option<String>,
}

fn validate_hub_wss_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > MAX_HUB_WSS_URL_LEN {
        return Err("hub_wss_url must be 1..=192 bytes");
    }
    let Some(rest) = url.strip_prefix("wss://") else {
        return Err("hub_wss_url must start with wss://");
    };
    if url
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7F || matches!(b, b'#' | b'@'))
    {
        return Err("hub_wss_url must be printable ASCII without #, @, whitespace, or controls");
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return Err("hub_wss_url must contain a valid host");
    }
    Ok(())
}

fn validate_provision_net_fields(body: &ProvisionNetRequest) -> Result<(), String> {
    if body.wifi_pass.is_some() && body.wifi_ssid.is_none() {
        return Err("wifi_pass requires wifi_ssid".to_owned());
    }
    if let Some(ref ssid) = body.wifi_ssid {
        if ssid.is_empty() || ssid.len() > MAX_WIFI_SSID_LEN {
            return Err(format!("wifi_ssid must be 1..={MAX_WIFI_SSID_LEN} bytes"));
        }
        if ssid.as_bytes().contains(&0) {
            return Err("wifi_ssid cannot contain NUL bytes".to_owned());
        }
    }
    if let Some(ref pass) = body.wifi_pass {
        if pass.len() > MAX_WIFI_PASS_LEN {
            return Err(format!("wifi_pass must be 0..={MAX_WIFI_PASS_LEN} bytes"));
        }
        if pass.as_bytes().contains(&0) {
            return Err("wifi_pass cannot contain NUL bytes".to_owned());
        }
    }
    if let Some(ref explicit_url) = body.hub_wss_url {
        validate_hub_wss_url(explicit_url).map_err(str::to_owned)?;
    }
    Ok(())
}

async fn handle_provision_net(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<ProvisionNetRequest>,
) -> Response {
    if let Err(msg) = validate_provision_net_fields(&body) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_provision_request", msg);
    }

    let pairing = state.pairing_info();
    let (Some(_wss_port), Some(cert_pem), Some(cert_sha256_hex)) = (
        pairing.wss_port,
        pairing.cert_pem.as_deref(),
        pairing.cert_sha256_hex.as_deref(),
    ) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "wss_not_configured",
            "Hub wss:// listener is not active (start openplaten-hub with --wss-bind)",
        );
    };

    let resolved_wss_url = match body.hub_wss_url.take() {
        Some(url) => url,
        None => match pairing.suggested_wss_urls.first() {
            Some(url) => url.clone(),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "wss_not_configured",
                    "no LAN wss:// URL detected; pass hub_wss_url explicitly or configure --wss-bind / --wss-san",
                );
            }
        },
    };
    if let Err(msg) = validate_hub_wss_url(&resolved_wss_url) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_provision_request", msg);
    }
    if cert_pem.is_empty() || cert_pem.len() > MAX_HUB_CERT_PEM_LEN {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_hub_cert",
            "Hub TLS leaf certificate PEM exceeds protocol bounds",
        );
    }
    let cert_sha256 = match crate::tls::parse_fingerprint_hex(cert_sha256_hex) {
        Ok(digest) => digest,
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid_hub_cert",
                format!("invalid Hub TLS certificate fingerprint: {err}"),
            );
        }
    };

    let req = ProvisionNet {
        wifi_ssid: body.wifi_ssid.take(),
        wifi_pass: body.wifi_pass.take(),
        hub_wss_url: Some(resolved_wss_url.clone()),
        hub_cert_pem: Some(cert_pem.to_owned()),
        hub_cert_sha256: Some(cert_sha256),
        psk: None,
    };
    // Explicitly zeroize and drop request container immediately before awaiting.
    body.zeroize();
    drop(body);

    match state.provision_device_net(&id, req).await {
        Ok(ack) => (
            StatusCode::OK,
            Json(ProvisionNetResponse {
                ok: ack.ok,
                wifi_configured: ack.wifi_configured,
                wss_configured: ack.wss_configured,
                hub_wss_url: Some(resolved_wss_url),
                wifi_ip: ack.wifi_ip,
                err: ack.err,
            }),
        )
            .into_response(),
        Err(SessionControlError::DeviceOffline(dev)) => json_error(
            StatusCode::NOT_FOUND,
            "device_offline",
            format!("device `{dev}` is not currently connected"),
        ),
        Err(SessionControlError::UsbRequired(_)) => json_error(
            StatusCode::CONFLICT,
            "usb_required",
            "Wi-Fi & WSS provisioning requires an active USB connection",
        ),
        Err(SessionControlError::ProvisionBusy(dev)) => json_error(
            StatusCode::CONFLICT,
            "provision_in_progress",
            format!("provisioning is already in progress for `{dev}`"),
        ),
        Err(SessionControlError::ProvisionTimeout(dev)) => json_error(
            StatusCode::GATEWAY_TIMEOUT,
            "provision_timeout",
            format!("timed out waiting for provisioning acknowledgement from `{dev}`"),
        ),
        Err(err) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_unavailable",
            err.to_string(),
        ),
    }
}

async fn handle_hub_pairing(State(state): State<Arc<HubState>>) -> Json<HubPairingInfo> {
    Json(state.pairing_info())
}

/// Windows OS integration status snapshot returned by `GET /api/v1/system/windows`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSystemResponse {
    pub supported: bool,
    pub autostart_enabled: bool,
    pub foreground_app: Option<String>,
    pub foreground_title: Option<String>,
    pub mic_muted: Option<bool>,
    pub audio_apps: Vec<AudioAppInfo>,
}

/// Cross-platform OS integration snapshot returned by `GET /api/v1/system/platform`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSystemResponse {
    pub os: String,
    pub autostart_supported: bool,
    pub autostart_enabled: bool,
    pub autostart_mechanism: String,
    pub tray_supported: bool,
    pub foreground_app: Option<String>,
    pub foreground_title: Option<String>,
    pub mic_muted: Option<bool>,
    pub audio_apps: Vec<AudioAppInfo>,
}

async fn collect_system_telemetry_snapshot(
    state: &Arc<HubState>,
) -> (
    bool,
    Option<String>,
    Option<String>,
    Option<bool>,
    Vec<AudioAppInfo>,
) {
    let autostart_enabled =
        tokio::task::spawn_blocking(crate::platform_integration::is_autostart_enabled)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);

    let cached = state.live_state_snapshot();
    let mut foreground_app = cached.foreground_app;
    let mut foreground_title = cached.foreground_title;
    let mut mic_muted = cached.mic_muted;
    let mut audio_apps = Vec::new();

    let scene_rev = state.scene_snapshot().revision;
    let deadline = std::time::SystemTime::now() + Duration::from_secs(1);
    if let Ok(ctx) =
        state
            .targets()
            .resolve_action_context("hub-system-status", scene_rev, None, Some(deadline))
    {
        if let Ok(AgentResponse::Stats(stats)) =
            state.targets().dispatch(&ctx, AgentCommand::GetStats).await
        {
            mic_muted = stats.mic_muted;
            foreground_app.clone_from(&stats.foreground_app);
            foreground_title.clone_from(&stats.foreground_title);
            state.update_live_state(|st| {
                st.mic_muted = stats.mic_muted;
                st.foreground_app = stats.foreground_app;
                st.foreground_title = stats.foreground_title;
            });
        }
        if let Ok(apps) = state.targets().list_audio_apps_for(&ctx.target_id).await {
            audio_apps = apps;
        }
    }

    (
        autostart_enabled,
        foreground_app,
        foreground_title,
        mic_muted,
        audio_apps,
    )
}

async fn handle_get_windows_status(
    State(state): State<Arc<HubState>>,
) -> Json<WindowsSystemResponse> {
    let (autostart_enabled, foreground_app, foreground_title, mic_muted, audio_apps) =
        collect_system_telemetry_snapshot(&state).await;

    Json(WindowsSystemResponse {
        supported: cfg!(target_os = "windows"),
        autostart_enabled: cfg!(target_os = "windows") && autostart_enabled,
        foreground_app,
        foreground_title,
        mic_muted,
        audio_apps,
    })
}

async fn handle_get_platform_status(
    State(state): State<Arc<HubState>>,
) -> Json<PlatformSystemResponse> {
    let (autostart_enabled, foreground_app, foreground_title, mic_muted, audio_apps) =
        collect_system_telemetry_snapshot(&state).await;

    Json(PlatformSystemResponse {
        os: crate::platform_integration::current_os_name().to_owned(),
        autostart_supported: crate::platform_integration::autostart_supported(),
        autostart_enabled,
        autostart_mechanism: crate::platform_integration::autostart_mechanism().to_owned(),
        tray_supported: crate::platform_integration::tray_supported(),
        foreground_app,
        foreground_title,
        mic_muted,
        audio_apps,
    })
}

/// Request payload for `POST /api/v1/system/autostart`.
#[derive(Debug, Clone, Deserialize)]
pub struct SetAutostartRequest {
    pub enabled: bool,
}

/// Response payload for `POST /api/v1/system/autostart`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAutostartResponse {
    pub supported: bool,
    pub enabled: bool,
}

async fn handle_set_autostart(Json(body): Json<SetAutostartRequest>) -> Response {
    if !crate::platform_integration::autostart_supported() {
        return json_error(
            StatusCode::NOT_IMPLEMENTED,
            "autostart_unsupported",
            "login auto-start integration is not supported on this platform",
        );
    }
    let enabled = body.enabled;
    match tokio::task::spawn_blocking(move || {
        crate::platform_integration::set_autostart_enabled(enabled)
    })
    .await
    {
        Ok(Ok(actual)) => (
            StatusCode::OK,
            Json(SetAutostartResponse {
                supported: true,
                enabled: actual,
            }),
        )
            .into_response(),
        Ok(Err(err)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "autostart_failed", err),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "autostart_task_failed",
            err.to_string(),
        ),
    }
}

const fn default_icon_search_limit() -> usize {
    100
}

#[derive(Debug, Deserialize)]
pub struct IconSearchQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default = "default_icon_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

async fn handle_search_icons(Query(query): Query<IconSearchQuery>) -> Json<IconSearchResult> {
    Json(search_icons(
        query.q.as_deref(),
        query.category.as_deref(),
        query.limit,
        query.offset,
    ))
}

#[derive(Debug, Deserialize)]
pub struct IconSvgQuery {
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub stroke_width: Option<f32>,
}

fn parse_hex_color_param(raw: &str) -> Result<u32, &'static str> {
    let trimmed = raw.trim();
    let hex_str = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex_str.len() != 6 || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("color query parameter must be 6 hex digits (RRGGBB)");
    }
    u32::from_str_radix(hex_str, 16)
        .map_err(|_| "color query parameter must be 6 hex digits (RRGGBB)")
}

async fn handle_get_icon_svg(
    AxumPath(raw_name): AxumPath<String>,
    Query(query): Query<IconSvgQuery>,
) -> Response {
    let stripped = raw_name.strip_suffix(".svg").unwrap_or(&raw_name);
    let Some(norm) = normalize_icon_name(stripped) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_icon_name",
            "icon name must be 1..=64 ASCII [a-z0-9-] (with optional .svg suffix)",
        );
    };

    let color_rgb = match query.color.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match parse_hex_color_param(raw) {
            Ok(rgb) => Some(rgb),
            Err(msg) => return json_error(StatusCode::BAD_REQUEST, "invalid_color", msg),
        },
        _ => None,
    };

    let stroke_width_x10 = match query.stroke_width {
        Some(sw) => {
            if !sw.is_finite() || !(1.0..=3.0).contains(&sw) {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_stroke_width",
                    "stroke_width must be a finite number in 1.0..=3.0",
                );
            }
            Some(((sw * 10.0).round() as u8).clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10))
        }
        None => None,
    };

    match render_lucide_svg(norm, color_rgb, stroke_width_x10) {
        Ok(svg) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")
            .header(header::CACHE_CONTROL, "private, max-age=86400, immutable")
            .header("content-security-policy", "default-src 'none'; sandbox")
            .header("x-content-type-options", "nosniff")
            .body(Body::from(svg))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(AssetError::UnknownIcon(name)) => json_error(
            StatusCode::NOT_FOUND,
            "unknown_icon",
            format!("unknown Lucide icon `{name}`"),
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "icon_render_failed",
            err.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RenderIconRequest {
    pub name: String,
    #[serde(default)]
    pub color_rgb: Option<u32>,
    #[serde(default)]
    pub size_px: Option<u16>,
    #[serde(default)]
    pub stroke_width_x10: Option<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RenderIconResponse {
    pub hash16_hex: String,
    pub width: u16,
    pub height: u16,
    pub format: String,
    pub byte_len: usize,
    pub icon: IconSpec,
}

async fn handle_render_icon(
    State(state): State<Arc<HubState>>,
    Json(body): Json<RenderIconRequest>,
) -> Response {
    let Some(norm) = normalize_icon_name(&body.name) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_icon_name",
            "icon name must be 1..=64 ASCII [a-z0-9-]",
        );
    };
    if !lucide_exists(norm) {
        return json_error(
            StatusCode::NOT_FOUND,
            "unknown_icon",
            format!("unknown Lucide icon `{norm}`"),
        );
    }

    let color_rgb = body.color_rgb.unwrap_or(0x00F1_F5F9) & crate::scene::MAX_RGB_COLOR;
    let size_px = body
        .size_px
        .unwrap_or(DEFAULT_ICON_SIZE_PX)
        .clamp(MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX);
    let stroke_width_x10 = body
        .stroke_width_x10
        .unwrap_or(DEFAULT_STROKE_WIDTH_X10)
        .clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10);

    match state
        .resolve_icon_async(norm, color_rgb, size_px, stroke_width_x10)
        .await
    {
        Ok(meta) => (
            StatusCode::OK,
            Json(RenderIconResponse {
                hash16_hex: meta.hash16_hex,
                width: meta.width,
                height: meta.height,
                format: meta.format,
                byte_len: meta.byte_len,
                icon: IconSpec {
                    name: norm.to_owned(),
                    color_rgb: Some(color_rgb),
                    size_px: Some(size_px),
                    stroke_width_x10: Some(stroke_width_x10),
                },
            }),
        )
            .into_response(),
        Err(HubAssetError::Transcode(AssetError::UnknownIcon(name))) => json_error(
            StatusCode::NOT_FOUND,
            "unknown_icon",
            format!("unknown Lucide icon `{name}`"),
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "icon_render_failed",
            err.to_string(),
        ),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MetaWidgetsListResponse {
    pub templates: Vec<MetaWidgetTemplate>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MetaWidgetUpsertResponse {
    pub template: MetaWidgetTemplate,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MetaWidgetDeleteResponse {
    pub deleted: bool,
    pub reset_to_default: bool,
    pub id: String,
    pub template: Option<MetaWidgetTemplate>,
}

#[derive(Debug, Deserialize)]
pub struct EvalMetaWidgetLuaRequest {
    pub lua_code: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EvalMetaWidgetLuaOkResponse {
    pub ok: bool,
    pub template: MetaWidgetTemplate,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EvalMetaWidgetLuaErrResponse {
    pub ok: bool,
    pub error: String,
}

async fn handle_list_meta_widgets(
    State(state): State<Arc<HubState>>,
) -> Json<MetaWidgetsListResponse> {
    Json(MetaWidgetsListResponse {
        templates: state.list_meta_widgets(),
    })
}

fn meta_widget_error_response(err: MetaWidgetError) -> Response {
    match err {
        MetaWidgetError::Validation(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_meta_widget", msg)
        }
        MetaWidgetError::TooManyTemplates => json_error(
            StatusCode::BAD_REQUEST,
            "too_many_meta_widgets",
            "user meta-widget library capacity exceeded",
        ),
        MetaWidgetError::Persist(crate::store::StoreError::FileTooLarge { max, .. }) => json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "meta_widgets_too_large",
            format!("meta-widget library exceeds maximum persisted size of {max} bytes"),
        ),
        MetaWidgetError::Persist(err) => {
            tracing::error!(error = %err, "failed persisting meta-widget library");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "persist_failed",
                "failed to persist meta-widget templates",
            )
        }
    }
}

async fn handle_put_meta_widget(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(template): Json<MetaWidgetTemplate>,
) -> Response {
    match state.upsert_user_meta_widget(&id, template).await {
        Ok(saved) => (
            StatusCode::OK,
            Json(MetaWidgetUpsertResponse { template: saved }),
        )
            .into_response(),
        Err(err) => meta_widget_error_response(err),
    }
}

async fn handle_delete_meta_widget(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.delete_user_meta_widget(&id).await {
        Ok(DeleteMetaWidgetOutcome::Deleted) => (
            StatusCode::OK,
            Json(MetaWidgetDeleteResponse {
                deleted: true,
                reset_to_default: false,
                id,
                template: None,
            }),
        )
            .into_response(),
        Ok(DeleteMetaWidgetOutcome::ResetToDefault(factory_default)) => (
            StatusCode::OK,
            Json(MetaWidgetDeleteResponse {
                deleted: false,
                reset_to_default: true,
                id,
                template: Some(factory_default),
            }),
        )
            .into_response(),
        Ok(DeleteMetaWidgetOutcome::NotFound) => json_error(
            StatusCode::NOT_FOUND,
            "meta_widget_not_found",
            format!("user meta-widget template `{id}` not found"),
        ),
        Err(err) => meta_widget_error_response(err),
    }
}

async fn handle_eval_meta_widget_lua(
    State(state): State<Arc<HubState>>,
    Json(req): Json<EvalMetaWidgetLuaRequest>,
) -> Response {
    let Ok(permit) = state.acquire_transcode_permit().await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(EvalMetaWidgetLuaErrResponse {
                ok: false,
                error: "Lua evaluator temporarily unavailable".to_owned(),
            }),
        )
            .into_response();
    };

    let source_for_eval = req.lua_code.clone();
    let eval_join = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        openplaten_lua::eval_meta_widget_lua(&source_for_eval)
    })
    .await;

    let def = match eval_join {
        Ok(Ok(def)) => def,
        Ok(Err(msg)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(EvalMetaWidgetLuaErrResponse {
                    ok: false,
                    error: msg,
                }),
            )
                .into_response();
        }
        Err(join_err) => {
            tracing::error!(error = %join_err, "ephemeral Lua evaluator task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(EvalMetaWidgetLuaErrResponse {
                    ok: false,
                    error: "Lua evaluator task failed".to_owned(),
                }),
            )
                .into_response();
        }
    };

    match from_lua_template(&def) {
        Ok(mut tpl) => {
            tpl.has_builtin_default = is_builtin_meta_widget_id(&tpl.id);
            tpl.lua_code = Some(req.lua_code);
            (
                StatusCode::OK,
                Json(EvalMetaWidgetLuaOkResponse {
                    ok: true,
                    template: tpl,
                }),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(EvalMetaWidgetLuaErrResponse {
                ok: false,
                error: err.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn handle_sync_meta_widget_instances(
    State(state): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<SyncInstancesRequest>,
) -> Response {
    match state.sync_meta_widget_instances(&id, body).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(SyncInstancesError::TemplateNotFound(tpl_id)) => json_error(
            StatusCode::NOT_FOUND,
            "meta_widget_not_found",
            format!("meta-widget template `{tpl_id}` not found"),
        ),
        Err(SyncInstancesError::Invalid(err)) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_scene", err.to_string())
        }
        Err(SyncInstancesError::Persist(err)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persist_failed",
            err.to_string(),
        ),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScriptContentResponse {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct PutScriptRequest {
    pub content: String,
}

#[derive(Debug, Serialize)]
struct LuaReloadErrorBody {
    error: &'static str,
    message: String,
    line: Option<u32>,
    saved: bool,
    previous_generation_kept: bool,
}

fn script_api_error_response(err: ScriptApiError) -> Response {
    match err {
        ScriptApiError::ScriptsDirNotConfigured => json_error(
            StatusCode::BAD_REQUEST,
            "scripts_dir_not_configured",
            "Hub was started without --scripts-dir",
        ),
        ScriptApiError::LuaNotConfigured => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "lua_not_configured",
            "Lua supervisor is not attached",
        ),
        ScriptApiError::InvalidPath(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_script_path", msg)
        }
        ScriptApiError::PathEscape(msg) => json_error(StatusCode::FORBIDDEN, "path_escape", msg),
        ScriptApiError::NotFound(msg) => json_error(StatusCode::NOT_FOUND, "script_not_found", msg),
        ScriptApiError::CannotDeleteEntry => json_error(
            StatusCode::BAD_REQUEST,
            "cannot_delete_entry",
            "init.lua cannot be deleted",
        ),
        ScriptApiError::InvalidContent(msg) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_script_content", msg)
        }
        ScriptApiError::BinaryBytecodeForbidden(msg) => {
            json_error(StatusCode::BAD_REQUEST, "binary_bytecode_forbidden", msg)
        }
        ScriptApiError::ContentTooLarge(msg) => {
            json_error(StatusCode::PAYLOAD_TOO_LARGE, "script_too_large", msg)
        }
        ScriptApiError::ReloadFailed {
            message,
            line,
            saved,
            previous_generation_kept,
        } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(LuaReloadErrorBody {
                error: "lua_reload_failed",
                message,
                line,
                saved,
                previous_generation_kept,
            }),
        )
            .into_response(),
        ScriptApiError::Io(msg) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "script_io_error", msg)
        }
    }
}

async fn handle_list_scripts(State(state): State<Arc<HubState>>) -> Response {
    match state.list_scripts() {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => script_api_error_response(err),
    }
}

async fn handle_get_script(
    State(state): State<Arc<HubState>>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    match state.read_script(&path) {
        Ok((rel_path, content)) => (
            StatusCode::OK,
            Json(ScriptContentResponse {
                path: rel_path,
                content,
            }),
        )
            .into_response(),
        Err(err) => script_api_error_response(err),
    }
}

async fn handle_put_script(
    State(state): State<Arc<HubState>>,
    AxumPath(path): AxumPath<String>,
    Json(body): Json<PutScriptRequest>,
) -> Response {
    match state.put_and_reload_script(&path, body.content).await {
        Ok(outcome) => (StatusCode::OK, Json(outcome)).into_response(),
        Err(err) => script_api_error_response(err),
    }
}

async fn handle_delete_script(
    State(state): State<Arc<HubState>>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    match state.delete_and_reload_script(&path).await {
        Ok(outcome) => (StatusCode::OK, Json(outcome)).into_response(),
        Err(err) => script_api_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
struct TestActionRequest {
    action: ButtonAction,
}

async fn handle_test_action(
    State(state): State<Arc<HubState>>,
    Json(body): Json<TestActionRequest>,
) -> Response {
    match state.test_action(&body.action).await {
        Ok(outcome) => (StatusCode::OK, Json(outcome)).into_response(),
        Err(msg) => json_error(StatusCode::UNPROCESSABLE_ENTITY, "action_test_failed", msg),
    }
}

async fn handle_reload_scripts(State(state): State<Arc<HubState>>) -> Response {
    match state.reload_all_scripts().await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => script_api_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_authority_validation_enforces_nonzero_and_expected_port() {
        assert!(is_loopback_authority("127.0.0.1", None));
        assert!(is_loopback_authority("127.0.0.1:4170", Some(4170)));
        assert!(is_loopback_authority("LOCALHOST:4170", Some(4170)));
        assert!(is_loopback_authority("[::1]:4170", Some(4170)));

        // Port 0 rejected unconditionally
        assert!(!is_loopback_authority("127.0.0.1:0", None));
        assert!(!is_loopback_authority("localhost:0", None));
        assert!(!is_loopback_authority("[::1]:0", None));

        // Wrong port rejected when expected_port is set
        assert!(!is_loopback_authority("127.0.0.1:4171", Some(4170)));
        assert!(!is_loopback_authority("127.0.0.1", Some(4170)));

        // DNS rebinding and tricks rejected
        assert!(!is_loopback_authority("", None));
        assert!(!is_loopback_authority("evil.com", None));
        assert!(!is_loopback_authority("127.0.0.1.evil.com", None));
        assert!(!is_loopback_authority("localhost.evil.com:4170", None));
        assert!(!is_loopback_authority("127.0.0.1/path", None));
        assert!(!is_loopback_authority("user@127.0.0.1:4170", None));
        assert!(!is_loopback_authority("0.0.0.0:4170", None));
        assert!(!is_loopback_authority("127.0.0.1:99999", None));
    }

    #[test]
    fn flasher_serial_path_matches_only_serial_release_and_reclaim() {
        assert!(is_flasher_serial_path(
            "/api/v1/devices/deck-1/release-serial"
        ));
        assert!(is_flasher_serial_path(
            "/api/v1/devices/deck-1/reclaim-serial"
        ));
        assert!(!is_flasher_serial_path(
            "/api/v1/devices/deck-1/scene/resync"
        ));
        assert!(!is_flasher_serial_path(
            "/api/v1/devices/deck-1/provision-net"
        ));
        assert!(!is_flasher_serial_path("/api/v1/devices//release-serial"));
        assert!(!is_flasher_serial_path("/api/v1/health"));
        assert!(!is_flasher_serial_path("/api/v1/targets/active"));
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn overlay_control_api_post_and_delete_validate_auth_and_payload() {
        use tower::ServiceExt;

        let token = "test-overlay-api-token-0123456789abcdef";
        let api_tok = crate::config::ApiToken::new(token).expect("tok");
        let cfg = crate::config::HubConfig::new(api_tok);
        let state = Arc::new(
            HubState::new(
                cfg,
                Arc::new(crate::router::TargetRegistry::new()),
                crate::scene::default_phase1b_scene(),
            )
            .expect("hub state"),
        );
        let app = build_router_with_port(Arc::clone(&state), Some(4170));

        let payload = serde_json::json!({
            "overlay_id": "rex_picker",
            "title": "Rex Agents",
            "subtitle": "1 waiting",
            "timeout_ms": 20000,
            "items": [
                { "id": "block:1", "label": "codex", "badge": "WAIT", "accent_rgb": 0x00F5_9E0B_u32 }
            ]
        });

        // Missing auth -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/overlay")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Invalid payload (empty items) -> 400
        let bad_payload = serde_json::json!({
            "overlay_id": "rex_picker",
            "title": "Rex Agents",
            "items": []
        });
        let bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/overlay")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_payload.to_string()))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        // Valid broadcast with 0 devices -> 200 { sent: 0 }
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/overlay")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(ok_resp.into_body(), 4096)
            .await
            .expect("body");
        let parsed: OverlayActionResponse = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(parsed.sent, 0);

        // Offline targeted device -> 404
        let mut targeted = payload;
        targeted["device_id"] = serde_json::json!("missing-deck");
        let off_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/overlay")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(targeted.to_string()))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(off_resp.status(), StatusCode::NOT_FOUND);

        // DELETE via query string with empty JSON body -> 200 { sent: 0 }
        let del_q = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/overlay?overlay_id=rex_picker")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(del_q.status(), StatusCode::OK);

        // DELETE via JSON body -> 200 { sent: 0 }
        let del_b = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/overlay")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"overlay_id":"rex_picker"}"#))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(del_b.status(), StatusCode::OK);

        // DELETE invalid overlay_id -> 400
        let del_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/overlay?overlay_id=")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(del_bad.status(), StatusCode::BAD_REQUEST);

        // DELETE targeting offline device_id -> 404
        let del_off = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/overlay?overlay_id=rex_picker&device_id=missing-deck")
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(del_off.status(), StatusCode::NOT_FOUND);
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn profiles_and_device_display_power_api_routes_work_end_to_end() {
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!(
            "openplaten-hub-api-profiles-{}",
            uuid::Uuid::new_v4()
        ));
        let store = Arc::new(crate::store::HubStore::new(dir.clone()).expect("store"));
        let token = "test-profiles-api-token-0123456789abcdef";
        let mut cfg = crate::config::HubConfig::new(crate::config::ApiToken::new(token).unwrap());
        cfg.paired_devices.push(
            crate::config::PairedDevice::new(
                "deck-1",
                openplaten_protocol::Psk::new(vec![0x55u8; 32]).unwrap(),
                "Deck One",
            )
            .unwrap(),
        );
        let state = Arc::new(
            HubState::with_store(
                cfg,
                Arc::new(crate::router::TargetRegistry::new()),
                crate::scene::default_phase1b_scene(),
                Some(store),
            )
            .expect("hub state"),
        );
        let app = build_router_with_port(state, Some(4170));

        let send_json = |method: Method, uri: &str, body: Option<String>| {
            let app = app.clone();
            let uri = uri.to_owned();
            async move {
                let mut builder = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:4170")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"));
                let req = if let Some(payload) = body {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                    builder.body(Body::from(payload)).unwrap()
                } else {
                    builder.body(Body::empty()).unwrap()
                };
                app.oneshot(req).await.unwrap()
            }
        };

        // 1. GET /api/v1/profiles starts with built-in default
        let list_resp = send_json(Method::GET, "/api/v1/profiles", None).await;
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body: ProfilesListResponse = serde_json::from_slice(
            &axum::body::to_bytes(list_resp.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_body.profiles.len(), 1);
        assert_eq!(list_body.profiles[0].id, "default");
        assert!(list_body.profiles[0].is_default);
        assert_eq!(list_body.profiles[0].assigned_devices, vec!["deck-1"]);

        // 2. Reject creating/deleting "default" and invalid slugs
        let bad_def = send_json(
            Method::POST,
            "/api/v1/profiles",
            Some(r#"{"id":"default"}"#.to_owned()),
        )
        .await;
        assert_eq!(bad_def.status(), StatusCode::BAD_REQUEST);

        let bad_slug = send_json(
            Method::POST,
            "/api/v1/profiles",
            Some(r#"{"id":"Bad Slug"}"#.to_owned()),
        )
        .await;
        assert_eq!(bad_slug.status(), StatusCode::BAD_REQUEST);

        let del_def = send_json(
            Method::DELETE,
            "/api/v1/profiles/default",
            Some("{}".to_owned()),
        )
        .await;
        assert_eq!(del_def.status(), StatusCode::BAD_REQUEST);

        // 3. Create "7b-studio"
        let create_resp = send_json(
            Method::POST,
            "/api/v1/profiles",
            Some(r#"{"id":"7b-studio","name":"7B Studio","clone_from":"default"}"#.to_owned()),
        )
        .await;
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let created: ProfileSummary = serde_json::from_slice(
            &axum::body::to_bytes(create_resp.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(created.id, "7b-studio");
        assert_eq!(created.name, "7B Studio");

        // Duplicate create -> 409
        let dup_resp = send_json(
            Method::POST,
            "/api/v1/profiles",
            Some(r#"{"id":"7b-studio"}"#.to_owned()),
        )
        .await;
        assert_eq!(dup_resp.status(), StatusCode::CONFLICT);

        // 4. PUT /api/v1/devices/deck-1/profile -> assigns "7b-studio"
        let assign_resp = send_json(
            Method::PUT,
            "/api/v1/devices/deck-1/profile",
            Some(r#"{"profile":"7b-studio"}"#.to_owned()),
        )
        .await;
        assert_eq!(assign_resp.status(), StatusCode::OK);

        // 5. PUT /api/v1/profiles/7b-studio/scene and GET /api/v1/scene?profile=7b-studio
        let mut studio_scene: SceneDocument = serde_json::from_slice(
            &axum::body::to_bytes(
                send_json(Method::GET, "/api/v1/profiles/7b-studio/scene", None)
                    .await
                    .into_body(),
                65536,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        studio_scene.name = "7B Custom".to_owned();
        let put_scene_resp = send_json(
            Method::PUT,
            "/api/v1/profiles/7b-studio/scene",
            Some(serde_json::to_string(&studio_scene).unwrap()),
        )
        .await;
        assert_eq!(put_scene_resp.status(), StatusCode::OK);

        let via_query: SceneDocument = serde_json::from_slice(
            &axum::body::to_bytes(
                send_json(Method::GET, "/api/v1/scene?profile=7b-studio", None)
                    .await
                    .into_body(),
                65536,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(via_query.name, "7B Custom");
        assert_eq!(via_query.revision, 2);

        // Default scene remains completely independent
        let def_scene: SceneDocument = serde_json::from_slice(
            &axum::body::to_bytes(
                send_json(Method::GET, "/api/v1/scene", None)
                    .await
                    .into_body(),
                65536,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(def_scene.revision, 1);

        // 6. PUT /api/v1/devices/deck-1/display-power validates bounds & persists
        let bad_power = send_json(
            Method::PUT,
            "/api/v1/devices/deck-1/display-power",
            Some(r#"{"mode":"always_on","brightness_pct":5}"#.to_owned()),
        )
        .await;
        assert_eq!(bad_power.status(), StatusCode::BAD_REQUEST);

        let ok_power = send_json(
            Method::PUT,
            "/api/v1/devices/deck-1/display-power",
            Some(
                r#"{"mode":"always_on","brightness_pct":80,"idle_dim_pct":30,"dim_timeout_s":15,"blank_timeout_s":90}"#
                    .to_owned(),
            ),
        )
        .await;
        assert_eq!(ok_power.status(), StatusCode::OK);

        // Verify GET /api/v1/devices includes scene_profile & display_power
        let devs_resp: DevicesResponse = serde_json::from_slice(
            &axum::body::to_bytes(
                send_json(Method::GET, "/api/v1/devices", None)
                    .await
                    .into_body(),
                16384,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(devs_resp.devices[0].scene_profile, "7b-studio");
        assert_eq!(
            devs_resp.devices[0].display_power.mode,
            crate::store::DisplaySleepMode::AlwaysOn
        );
        assert_eq!(devs_resp.devices[0].display_power.brightness_pct, 80);

        // 7. Reset via {"profile": null}
        let reset_resp = send_json(
            Method::PUT,
            "/api/v1/devices/deck-1/profile",
            Some(r#"{"profile":null}"#.to_owned()),
        )
        .await;
        assert_eq!(reset_resp.status(), StatusCode::OK);
        let reset_body: SetDeviceProfileResponse = serde_json::from_slice(
            &axum::body::to_bytes(reset_resp.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(reset_body.scene_profile, "default");

        // 8. Delete "7b-studio"
        let del_resp = send_json(
            Method::DELETE,
            "/api/v1/profiles/7b-studio",
            Some("{}".to_owned()),
        )
        .await;
        assert_eq!(del_resp.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
