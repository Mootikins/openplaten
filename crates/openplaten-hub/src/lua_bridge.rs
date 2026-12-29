//! Bridge connecting `crates/openplaten-lua` (`LuaSupervisor`) to `openplaten-hub`'s [`TargetRegistry`]
//! and connected deck sessions ([`HubState`]).
//!
//! Key guarantees:
//! - Resolves a **fresh** [`ActionContext`] via [`crate::TargetRegistry`] whenever
//!   `meta.target_session == 0` (e.g. `deck:every(...)` Lua timers) or when a script explicitly
//!   targets a host other than `meta.active_target_id`, avoiding false `StaleContext` errors.
//! - Retains immutable captured [`ActionContext`] for widget handlers targeting `"active"`.
//! - Validates `ui_patch` fields against protocol bounds before broadcasting `WidgetPatch` frames.

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use openplaten_agent::{
    AgentCommand, HotkeyMode, KeyCode, LogicalKey, MAX_VOLUME_LEVEL, MediaCmd, Modifier,
    NamedLogicalKey, PhysicalKey, VolumeTarget,
};
use openplaten_assets::{
    DEFAULT_ICON_SIZE_PX, DEFAULT_STROKE_WIDTH_X10, IconSpec, MAX_ICON_SIZE_PX,
    MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10, ResizeMode, lucide_exists,
    normalize_icon_name,
};
use openplaten_lua::{
    BoxFuture, DEFAULT_EXEC_MAX_OUTPUT_BYTES, DEFAULT_EXEC_TIMEOUT_MS,
    DEFAULT_HTTP_DEFAULT_TIMEOUT_MS, DEFAULT_HTTP_MAX_HEADER_KEY_BYTES,
    DEFAULT_HTTP_MAX_HEADER_VALUE_BYTES, DEFAULT_HTTP_MAX_HEADERS,
    DEFAULT_HTTP_MAX_HEADERS_TOTAL_BYTES, DEFAULT_HTTP_MAX_RESPONSE_BYTES,
    DEFAULT_UPLOAD_IMAGE_DIM, ExecRequest, ExecResponse, HostActionCmd, HttpPolicy,
    HttpRequestOpts, HttpResponse, InteractionMeta, LoadReport, LuaHostBridge, LuaHostErr,
    LuaMediaSnapshot, LuaSupervisor, MAX_EXEC_MAX_OUTPUT_BYTES, MAX_EXEC_TIMEOUT_MS,
    MAX_UPLOAD_IMAGE_DIM, UploadImageOpts, UploadedImageInfo,
};
use openplaten_protocol::{
    AssetFormat, AssetTarget, MAX_LABEL_LEN, MAX_WIDGET_ID_LEN, OverlayShow, WidgetDelta,
};

use crate::assets::{IngestAssetOptions, MAX_HUB_ASSET_UPLOAD_BYTES, parse_hash16_hex};
use crate::scene::{CompositeNodeKind, DataBinding, MAX_RGB_COLOR};
use crate::session::{DEFAULT_ACTION_DEADLINE, HubState};

/// Maximum timeout accepted by Hub SSRF-safe Lua HTTP and image-fetch requests (15 seconds).
pub const MAX_LUA_HTTP_TIMEOUT_MS: u64 = 15_000;

/// All-zero clear-image sentinel matching `lib.rs::CLEAR_IMG_HASH16`.
const CLEAR_IMG_HASH16: [u8; 16] = [0u8; 16];

/// [`LuaHostBridge`] implementation wired directly into [`HubState`].
#[derive(Debug, Clone)]
pub struct HubLuaBridge {
    state: Arc<HubState>,
}

impl HubLuaBridge {
    /// Construct a new [`HubLuaBridge`] backed by `state`.
    #[must_use]
    pub const fn new(state: Arc<HubState>) -> Self {
        Self { state }
    }

    /// Dispatch a device `OverlaySelect` event to Lua `deck:on_modal(...)` handlers via [`HubState`].
    pub fn dispatch_overlay_select(
        &self,
        device_id: &str,
        overlay_id: String,
        item_id: String,
        index: u16,
    ) {
        self.state
            .dispatch_lua_overlay_select(device_id, overlay_id, item_id, index);
    }

    fn resolve_widget_icon_defaults(
        scene: &crate::scene::SceneDocument,
        widget_id: &str,
        patch_fg_rgb: Option<u32>,
    ) -> (u32, u16) {
        const FALLBACK_FG: u32 = 0x00F1_F5F9;
        for tab in &scene.tabs {
            for w in &tab.widgets {
                if w.id == widget_id {
                    let color = patch_fg_rgb
                        .or(w.icon.as_ref().and_then(|i| i.color_rgb))
                        .or(w.fg_rgb)
                        .unwrap_or(FALLBACK_FG);
                    let size = w
                        .icon
                        .as_ref()
                        .and_then(|i| i.size_px)
                        .unwrap_or(DEFAULT_ICON_SIZE_PX);
                    return (color, size);
                }
                for n in &w.nodes {
                    if n.id.as_deref() == Some(widget_id) {
                        let color = patch_fg_rgb
                            .or(n.icon.as_ref().and_then(|i| i.color_rgb))
                            .or(n.fg_rgb)
                            .or(w.fg_rgb)
                            .unwrap_or(FALLBACK_FG);
                        let fallback_size = match n.kind {
                            CompositeNodeKind::Image => 32,
                            _ => 24,
                        };
                        let size = n
                            .icon
                            .as_ref()
                            .and_then(|i| i.size_px)
                            .unwrap_or(fallback_size);
                        return (color, size);
                    }
                }
            }
        }
        (patch_fg_rgb.unwrap_or(FALLBACK_FG), DEFAULT_ICON_SIZE_PX)
    }
}

impl LuaHostBridge for HubLuaBridge {
    fn host_action<'a>(
        &'a self,
        ctx_meta: &'a InteractionMeta,
        target_id: &'a str,
        cmd: HostActionCmd,
    ) -> BoxFuture<'a, Result<serde_json::Value, LuaHostErr>> {
        Box::pin(async move {
            let agent_cmd = map_host_action_cmd(cmd)?;
            let deadline = Some(SystemTime::now() + DEFAULT_ACTION_DEADLINE);

            // Resolve a fresh ActionContext whenever `target_session == 0` (e.g. Lua timers)
            // OR when targeting an explicit host other than the captured interaction target.
            let target_override = if target_id.is_empty() || target_id == "active" {
                if ctx_meta.target_session != 0 && !ctx_meta.active_target_id.is_empty() {
                    Some(ctx_meta.active_target_id.as_str())
                } else {
                    None
                }
            } else {
                Some(target_id)
            };

            let ctx = if ctx_meta.target_session != 0
                && target_override == Some(ctx_meta.active_target_id.as_str())
            {
                let mut captured = ctx_meta.to_action_context(&ctx_meta.active_target_id);
                if captured.deadline.is_none() {
                    captured.deadline = deadline;
                }
                captured
            } else {
                let scene_rev = if ctx_meta.scene_revision > 0 {
                    ctx_meta.scene_revision
                } else {
                    self.state.scene_snapshot().revision
                };
                self.state
                    .targets()
                    .resolve_action_context(&ctx_meta.deck_id, scene_rev, target_override, deadline)
                    .map_err(LuaHostErr::from)?
            };

            let resp = self
                .state
                .targets()
                .dispatch(&ctx, agent_cmd)
                .await
                .map_err(LuaHostErr::from)?;

            serde_json::to_value(&resp)
                .map_err(|err| LuaHostErr::outcome_unknown(format!("JSON encode error: {err}")))
        })
    }

    #[allow(clippy::too_many_lines)]
    fn ui_patch<'a>(
        &'a self,
        widget_id: &'a str,
        patch_json: serde_json::Value,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            let parsed_binding = match DataBinding::parse_str(widget_id) {
                Ok(b) => Some(b),
                Err(err) if widget_id.starts_with("lua:") => {
                    return Err(LuaHostErr::script_error(err));
                }
                Err(_) => None,
            };

            if let Some(binding) = parsed_binding {
                let (template_delta, icon_spec) = parse_widget_delta_fields(&patch_json)?;
                if icon_spec.is_none()
                    && let Some(hash16) = template_delta.img_hash16
                    && hash16 != CLEAR_IMG_HASH16
                    && self.state.assets().get_by_hash16(&hash16).is_none()
                {
                    return Err(LuaHostErr::script_error(format!(
                        "img_hash16 `{}` not found in asset store",
                        hex::encode(hash16)
                    )));
                }
                if widget_id.starts_with("lua:") {
                    self.state.update_lua_binding(
                        widget_id,
                        template_delta.label.as_deref(),
                        template_delta.sublabel.as_deref(),
                        template_delta.active,
                        template_delta.value,
                    );
                }
                if matches!(binding, DataBinding::MediaArt)
                    && icon_spec.is_none()
                    && let Some(hash16) = template_delta.img_hash16
                {
                    let next_hex = (hash16 != CLEAR_IMG_HASH16).then(|| hex::encode(hash16));
                    self.state.update_live_state(|st| {
                        st.media.art_hash16_hex = next_hex;
                    });
                }
                let active_profiles = self.state.active_profile_ids();
                for profile_id in active_profiles {
                    let Some(scene) = self.state.profile_scene_snapshot(&profile_id) else {
                        continue;
                    };
                    let target_ids: Vec<String> = scene
                        .targets_for_binding(&binding)
                        .into_iter()
                        .map(|t| t.id.to_owned())
                        .collect();
                    if target_ids.is_empty() {
                        continue;
                    }
                    let mut deltas = Vec::with_capacity(target_ids.len());
                    for tid in target_ids {
                        let mut delta = template_delta.clone();
                        delta.widget_id = tid.clone();
                        if let Some(ref spec) = icon_spec {
                            let (default_color, default_size) =
                                Self::resolve_widget_icon_defaults(&scene, &tid, delta.fg_rgb);
                            let color = spec.color_rgb.unwrap_or(default_color) & MAX_RGB_COLOR;
                            let size = spec.size_px.unwrap_or(default_size);
                            let stroke = spec.stroke_width_x10.unwrap_or(DEFAULT_STROKE_WIDTH_X10);
                            let meta = self
                                .state
                                .resolve_icon_async(&spec.name, color, size, stroke)
                                .await
                                .map_err(|err| {
                                    LuaHostErr::script_error(format!(
                                        "failed to resolve icon `{}`: {err}",
                                        spec.name
                                    ))
                                })?;
                            let hash16 = parse_hash16_hex(&meta.hash16_hex).map_err(|err| {
                                LuaHostErr::script_error(format!(
                                    "invalid resolved icon hash: {err}"
                                ))
                            })?;
                            delta.img_hash16 = Some(hash16);
                        }
                        deltas.push(delta);
                    }
                    let _ = self
                        .state
                        .broadcast_widget_patch_for_profile(&profile_id, &deltas);
                }
                return Ok(());
            }

            let (template_delta, icon_spec) = parse_widget_delta(widget_id, &patch_json)?;
            if icon_spec.is_none()
                && let Some(hash16) = template_delta.img_hash16
                && hash16 != CLEAR_IMG_HASH16
                && self.state.assets().get_by_hash16(&hash16).is_none()
            {
                return Err(LuaHostErr::script_error(format!(
                    "img_hash16 `{}` not found in asset store",
                    hex::encode(hash16)
                )));
            }
            let active_profiles = self.state.active_profile_ids();
            if active_profiles.is_empty() {
                if let Some(spec) = icon_spec {
                    let scene = self.state.scene_snapshot();
                    let (default_color, default_size) = Self::resolve_widget_icon_defaults(
                        &scene,
                        widget_id,
                        template_delta.fg_rgb,
                    );
                    let color = spec.color_rgb.unwrap_or(default_color) & MAX_RGB_COLOR;
                    let size = spec.size_px.unwrap_or(default_size);
                    let stroke = spec.stroke_width_x10.unwrap_or(DEFAULT_STROKE_WIDTH_X10);
                    let _ = self
                        .state
                        .resolve_icon_async(&spec.name, color, size, stroke)
                        .await
                        .map_err(|err| {
                            LuaHostErr::script_error(format!(
                                "failed to resolve icon `{}`: {err}",
                                spec.name
                            ))
                        })?;
                }
                return Ok(());
            }
            for profile_id in active_profiles {
                let Some(scene) = self.state.profile_scene_snapshot(&profile_id) else {
                    continue;
                };
                let mut delta = template_delta.clone();
                if let Some(ref spec) = icon_spec {
                    let (default_color, default_size) =
                        Self::resolve_widget_icon_defaults(&scene, widget_id, delta.fg_rgb);
                    let color = spec.color_rgb.unwrap_or(default_color) & MAX_RGB_COLOR;
                    let size = spec.size_px.unwrap_or(default_size);
                    let stroke = spec.stroke_width_x10.unwrap_or(DEFAULT_STROKE_WIDTH_X10);
                    let meta = self
                        .state
                        .resolve_icon_async(&spec.name, color, size, stroke)
                        .await
                        .map_err(|err| {
                            LuaHostErr::script_error(format!(
                                "failed to resolve icon `{}`: {err}",
                                spec.name
                            ))
                        })?;
                    let hash16 = parse_hash16_hex(&meta.hash16_hex).map_err(|err| {
                        LuaHostErr::script_error(format!("invalid resolved icon hash: {err}"))
                    })?;
                    delta.img_hash16 = Some(hash16);
                }
                let _ = self
                    .state
                    .broadcast_widget_patch_for_profile(&profile_id, &[delta]);
            }
            Ok(())
        })
    }

    fn ui_toast<'a>(
        &'a self,
        message: &'a str,
        duration_ms: u32,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            let _ = self.state.broadcast_toast(message, duration_ms);
            Ok(())
        })
    }

    fn ui_switch_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            if !self.state.any_profile_has_tab(tab_id) {
                return Err(LuaHostErr::script_error(format!(
                    "unknown tab_id `{tab_id}`"
                )));
            }
            let _ = self.state.broadcast_switch_tab(tab_id);
            Ok(())
        })
    }

    fn ui_push_layer(
        &self,
        _layer_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "ui.push_layer is not yet supported in Phase 1B wire transport",
            ))
        })
    }

    fn ui_pop_layer<'a>(&'a self, _tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "ui.pop_layer is not yet supported in Phase 1B wire transport",
            ))
        })
    }

    fn ui_push_overlay(
        &self,
        _overlay_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "ui.push_overlay is not yet supported in Phase 1B wire transport",
            ))
        })
    }

    fn show_overlay<'a>(
        &'a self,
        deck_id: Option<&'a str>,
        broadcast: bool,
        overlay: OverlayShow,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            if !broadcast && let Some(did) = deck_id.filter(|s| !s.is_empty()) {
                return self
                    .state
                    .send_overlay_show_to_device(did, overlay)
                    .map_err(|err| match err {
                        crate::session::SessionControlError::DeviceOffline(d) => {
                            LuaHostErr::host_offline(format!("device `{d}` is offline"))
                        }
                        crate::session::SessionControlError::Unsupported(d) => {
                            LuaHostErr::unsupported(format!(
                                "device `{d}` does not support overlay modals"
                            ))
                        }
                        crate::session::SessionControlError::RateLimited(d) => {
                            LuaHostErr::budget_exceeded(format!(
                                "overlay rate limit exceeded for `{d}`"
                            ))
                        }
                        crate::session::SessionControlError::InvalidOverlay(m) => {
                            LuaHostErr::script_error(m)
                        }
                        other => LuaHostErr::outcome_unknown(other.to_string()),
                    });
            }
            match self.state.broadcast_overlay_show(overlay) {
                Ok(0) => Err(LuaHostErr::host_offline(
                    "no connected decks supporting overlay modals",
                )),
                Ok(_) => Ok(()),
                Err(msg) => Err(LuaHostErr::script_error(msg)),
            }
        })
    }

    fn dismiss_overlay<'a>(
        &'a self,
        deck_id: Option<&'a str>,
        broadcast: bool,
        overlay_id: Option<String>,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            if !broadcast && let Some(did) = deck_id.filter(|s| !s.is_empty()) {
                return self
                    .state
                    .send_overlay_dismiss_to_device(did, overlay_id)
                    .map_err(|err| match err {
                        crate::session::SessionControlError::DeviceOffline(d) => {
                            LuaHostErr::host_offline(format!("device `{d}` is offline"))
                        }
                        crate::session::SessionControlError::Unsupported(d) => {
                            LuaHostErr::unsupported(format!(
                                "device `{d}` does not support overlay modals"
                            ))
                        }
                        crate::session::SessionControlError::InvalidOverlay(m) => {
                            LuaHostErr::script_error(m)
                        }
                        other => LuaHostErr::outcome_unknown(other.to_string()),
                    });
            }
            let _ = self.state.broadcast_overlay_dismiss(overlay_id);
            Ok(())
        })
    }

    fn http_request(
        &self,
        opts: HttpRequestOpts,
    ) -> BoxFuture<'_, Result<HttpResponse, LuaHostErr>> {
        Box::pin(async move {
            let max_bytes = opts
                .max_response_bytes
                .unwrap_or(DEFAULT_HTTP_MAX_RESPONSE_BYTES)
                .clamp(1, DEFAULT_HTTP_MAX_RESPONSE_BYTES);
            let allow_private = &self.state.config().lua_allowed_http_hosts;
            let (status, headers, raw_body) =
                fetch_url_ssrf_safe_bytes(opts, allow_private, max_bytes).await?;
            let body = String::from_utf8(raw_body)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }

    fn upload_image(
        &self,
        opts: UploadImageOpts,
    ) -> BoxFuture<'_, Result<UploadedImageInfo, LuaHostErr>> {
        Box::pin(async move {
            let (width, height, resize_mode, format) = parse_upload_params(
                opts.fit.as_deref(),
                opts.format.as_deref(),
                opts.width,
                opts.height,
            )?;
            let allow_private = &self.state.config().lua_allowed_http_hosts;
            let raw_bytes =
                resolve_upload_image_bytes(opts.url, opts.bytes, opts.timeout_ms, allow_private)
                    .await?;

            let _permit = self
                .state
                .acquire_transcode_permit()
                .await
                .map_err(|_| LuaHostErr::outcome_unknown("transcode semaphore closed"))?;
            let assets = Arc::clone(self.state.assets());
            let meta = tokio::task::spawn_blocking(move || {
                assets.ingest(
                    &raw_bytes,
                    &IngestAssetOptions {
                        max_width: width,
                        max_height: height,
                        mime: None,
                        format: Some(format),
                        target: AssetTarget::Psram,
                        resize_mode,
                    },
                )
            })
            .await
            .map_err(|err| {
                LuaHostErr::outcome_unknown(format!("image transcode task failed: {err}"))
            })?
            .map_err(|err| LuaHostErr::script_error(format!("image transcode failed: {err}")))?;

            Ok(UploadedImageInfo {
                hash16: meta.hash16_hex,
                width: meta.width,
                height: meta.height,
                byte_len: meta.byte_len,
            })
        })
    }

    fn get_media(&self) -> BoxFuture<'_, Result<Option<LuaMediaSnapshot>, LuaHostErr>> {
        Box::pin(async move {
            let snap = self.state.live_state_snapshot();
            if snap.media.title.is_empty()
                && snap.media.artist.is_empty()
                && snap.media.album.is_empty()
            {
                return Ok(None);
            }
            let active_profiles = self.state.active_profile_ids();
            let mut art_target_dim = 0u16;
            for pid in active_profiles {
                if let Some(scene) = self.state.profile_scene_snapshot(&pid) {
                    art_target_dim =
                        art_target_dim.max(crate::optimal_album_art_dim_for_scene(&scene));
                }
            }
            if art_target_dim == 0 {
                let scene = self.state.scene_snapshot();
                art_target_dim = crate::optimal_album_art_dim_for_scene(&scene);
            }
            Ok(Some(LuaMediaSnapshot {
                title: snap.media.title,
                artist: snap.media.artist,
                album: snap.media.album,
                is_playing: snap.media.is_playing,
                source_id: snap.media.source_id,
                source_app: snap.media.source_app,
                source_label: snap.media.source_label.unwrap_or_default(),
                art_hash16: snap.media.art_hash16_hex,
                art_src_w: snap.media.art_src_w,
                art_src_h: snap.media.art_src_h,
                art_target_dim,
            }))
        })
    }

    fn exec_process(&self, req: ExecRequest) -> BoxFuture<'_, Result<ExecResponse, LuaHostErr>> {
        Box::pin(async move {
            let allowed = &self.state.config().lua_allowed_exec;
            let is_allowed = allowed.iter().any(|entry| {
                let trimmed = entry.trim();
                if cfg!(windows) {
                    trimmed.eq_ignore_ascii_case(&req.program)
                } else {
                    trimmed == req.program
                }
            });
            if !is_allowed {
                return Err(LuaHostErr::permission_denied(format!(
                    "executable `{}` is not in lua_allowed_exec",
                    req.program
                )));
            }

            let timeout_ms = req
                .timeout_ms
                .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
                .clamp(100, MAX_EXEC_TIMEOUT_MS);
            let max_bytes = req
                .max_output_bytes
                .unwrap_or(DEFAULT_EXEC_MAX_OUTPUT_BYTES)
                .clamp(1024, MAX_EXEC_MAX_OUTPUT_BYTES);

            let mut cmd = tokio::process::Command::new(&req.program);
            cmd.args(&req.args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            let output =
                match tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output()).await {
                    Ok(Ok(out)) => out,
                    Ok(Err(err)) => {
                        return Err(LuaHostErr::script_error(format!(
                            "failed to execute `{}`: {err}",
                            req.program
                        )));
                    }
                    Err(_) => {
                        return Err(LuaHostErr::timeout(format!(
                            "command `{}` timed out after {timeout_ms}ms",
                            req.program
                        )));
                    }
                };

            let stdout_slice = &output.stdout[..output.stdout.len().min(max_bytes)];
            let stderr_slice = &output.stderr[..output.stderr.len().min(max_bytes)];
            Ok(ExecResponse {
                ok: output.status.success(),
                exit_code: output.status.code(),
                stdout: String::from_utf8_lossy(stdout_slice).into_owned(),
                stderr: String::from_utf8_lossy(stderr_slice).into_owned(),
            })
        })
    }
}

/// Maximum relative script path byte length accepted by the Scripts Control API.
pub const MAX_SCRIPT_REL_PATH_LEN: usize = 128;

/// Maximum nesting depth of segments in a relative script path (e.g. `components/a/b/c.lua`).
const MAX_SCRIPT_PATH_SEGMENTS: usize = 4;

/// Classification of a Lua file discovered inside `--scripts-dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptKind {
    /// Neovim-style modular entrypoint (`init.lua`).
    Entry,
    /// Modular component required by `init.lua` (`components/*.lua`).
    Component,
    /// Shared helper library (`lib/*.lua`).
    Lib,
    /// Standalone top-level `*.lua` script (other than `init.lua`).
    Standalone,
}

/// Metadata for a single Lua script file returned by `GET /api/v1/scripts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptEntry {
    pub path: String,
    pub kind: ScriptKind,
    pub size_bytes: u64,
    pub loaded: bool,
    pub handlers: Vec<String>,
    pub timers: usize,
    pub error: Option<String>,
}

/// Response payload for `GET /api/v1/scripts` and `POST /api/v1/scripts/reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptsListResponse {
    pub scripts_dir_configured: bool,
    pub has_init_lua: bool,
    pub scripts: Vec<ScriptEntry>,
}

/// Validation or filesystem containment error for a Scripts Control API relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptPathError {
    Invalid(String),
    Escape(String),
    NotFound(String),
    Io(String),
}

/// Strictly validated relative `.lua` script path inside `<scripts_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedScriptPath {
    pub rel_path: String,
    pub kind: ScriptKind,
    pub segments: Vec<String>,
    pub stem: String,
}

/// Discovered Lua file on disk inside `<scripts_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredScriptFile {
    pub rel_path: String,
    pub kind: ScriptKind,
    pub canonical_path: PathBuf,
    pub size_bytes: u64,
}

fn is_valid_script_ident(seg: &str) -> bool {
    !seg.is_empty()
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Strictly validates a Scripts Control API relative path (`init.lua`, `components/.../*.lua`,
/// `lib/.../*.lua`, or top-level `<stem>.lua`).
pub fn validate_script_rel_path(raw: &str) -> Result<ValidatedScriptPath, ScriptPathError> {
    if raw.is_empty() || raw.len() > MAX_SCRIPT_REL_PATH_LEN {
        return Err(ScriptPathError::Invalid(format!(
            "script path must be 1..={MAX_SCRIPT_REL_PATH_LEN} bytes"
        )));
    }
    if raw
        .bytes()
        .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-')))
    {
        return Err(ScriptPathError::Invalid(
            "script path may only contain ASCII [a-zA-Z0-9._/-]".to_owned(),
        ));
    }
    if raw.starts_with('/') || raw.starts_with('.') || raw.contains("..") || raw.contains("//") {
        return Err(ScriptPathError::Invalid(
            "script path must be a clean relative path without `..` or leading `/`".to_owned(),
        ));
    }
    if Path::new(raw).extension().is_none_or(|ext| ext != "lua") {
        return Err(ScriptPathError::Invalid(
            "script path must end with `.lua`".to_owned(),
        ));
    }

    let parts: Vec<&str> = raw.split('/').collect();
    if parts.is_empty() || parts.len() > MAX_SCRIPT_PATH_SEGMENTS {
        return Err(ScriptPathError::Invalid(format!(
            "script path depth exceeds maximum of {MAX_SCRIPT_PATH_SEGMENTS} segments"
        )));
    }

    let file_seg = *parts.last().unwrap_or(&"");
    let Some(stem) = file_seg.strip_suffix(".lua") else {
        return Err(ScriptPathError::Invalid(
            "script path must end with `.lua`".to_owned(),
        ));
    };
    if !is_valid_script_ident(stem) {
        return Err(ScriptPathError::Invalid(format!(
            "invalid Lua filename `{file_seg}`; stem must match [a-zA-Z0-9_-]+"
        )));
    }

    for &dir_seg in &parts[..parts.len() - 1] {
        if !is_valid_script_ident(dir_seg) {
            return Err(ScriptPathError::Invalid(format!(
                "invalid directory segment `{dir_seg}`"
            )));
        }
    }

    let kind = match parts.as_slice() {
        ["init.lua"] => ScriptKind::Entry,
        [_single] => ScriptKind::Standalone,
        ["components", ..] => ScriptKind::Component,
        ["lib", ..] => ScriptKind::Lib,
        [other, ..] => {
            return Err(ScriptPathError::Invalid(format!(
                "unsupported script subdirectory `{other}`; only `components/` and `lib/` are allowed"
            )));
        }
        [] => unreachable!(),
    };

    Ok(ValidatedScriptPath {
        rel_path: raw.to_owned(),
        kind,
        segments: parts.into_iter().map(str::to_owned).collect(),
        stem: stem.to_owned(),
    })
}

/// Resolves an existing regular script file strictly contained inside `scripts_dir`.
pub fn resolve_existing_script_file(
    scripts_dir: &Path,
    validated: &ValidatedScriptPath,
) -> Result<PathBuf, ScriptPathError> {
    let canon_root = fs::canonicalize(scripts_dir)
        .map_err(|err| ScriptPathError::Io(format!("failed to access scripts_dir: {err}")))?;
    let mut candidate = canon_root.clone();
    for seg in &validated.segments {
        candidate.push(seg);
    }

    let sym_meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ScriptPathError::NotFound(format!(
                "script `{}` not found",
                validated.rel_path
            )));
        }
        Err(err) => {
            return Err(ScriptPathError::Io(format!(
                "failed to stat `{}`: {err}",
                validated.rel_path
            )));
        }
    };

    let canon_target = fs::canonicalize(&candidate).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ScriptPathError::NotFound(format!("script `{}` not found", validated.rel_path))
        } else {
            ScriptPathError::Io(format!(
                "failed to canonicalize `{}`: {err}",
                validated.rel_path
            ))
        }
    })?;

    if !canon_target.starts_with(&canon_root) {
        return Err(ScriptPathError::Escape(format!(
            "script `{}` resolves outside scripts_dir",
            validated.rel_path
        )));
    }
    if !canon_target.is_file() || sym_meta.is_dir() {
        return Err(ScriptPathError::Invalid(format!(
            "script `{}` is not a regular file",
            validated.rel_path
        )));
    }

    Ok(canon_target)
}

/// Validates ancestor containment, creates missing `components/` or `lib/` subdirectories if needed,
/// and returns the verified write destination path strictly inside `scripts_dir`.
pub fn prepare_script_write_target(
    scripts_dir: &Path,
    validated: &ValidatedScriptPath,
) -> Result<PathBuf, ScriptPathError> {
    let canon_root = fs::canonicalize(scripts_dir)
        .map_err(|err| ScriptPathError::Io(format!("failed to access scripts_dir: {err}")))?;

    let mut cur = canon_root.clone();
    let dir_count = validated.segments.len().saturating_sub(1);
    for seg in &validated.segments[..dir_count] {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ScriptPathError::Escape(format!(
                        "refusing to traverse symlinked directory `{seg}`"
                    )));
                }
                if !meta.is_dir() {
                    return Err(ScriptPathError::Invalid(format!(
                        "path segment `{seg}` is not a directory"
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| {
                    ScriptPathError::Io(format!("failed to create directory `{seg}`: {e}"))
                })?;
            }
            Err(err) => {
                return Err(ScriptPathError::Io(format!(
                    "failed to inspect directory `{seg}`: {err}"
                )));
            }
        }
        let canon_cur = fs::canonicalize(&cur).map_err(|e| {
            ScriptPathError::Io(format!("failed to canonicalize directory `{seg}`: {e}"))
        })?;
        if !canon_cur.starts_with(&canon_root) {
            return Err(ScriptPathError::Escape(format!(
                "directory `{seg}` resolves outside scripts_dir"
            )));
        }
        cur = canon_cur;
    }

    let file_name = validated
        .segments
        .last()
        .ok_or_else(|| ScriptPathError::Invalid("missing filename".to_owned()))?;
    let dest = cur.join(file_name);

    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(ScriptPathError::Escape(format!(
                "refusing to overwrite symlink `{}`",
                validated.rel_path
            )));
        }
        if !meta.is_file() {
            return Err(ScriptPathError::Invalid(format!(
                "target `{}` is not a regular file",
                validated.rel_path
            )));
        }
        let canon_dest = fs::canonicalize(&dest).map_err(|e| {
            ScriptPathError::Io(format!(
                "failed to canonicalize target `{}`: {e}",
                validated.rel_path
            ))
        })?;
        if !canon_dest.starts_with(&canon_root) {
            return Err(ScriptPathError::Escape(format!(
                "target `{}` resolves outside scripts_dir",
                validated.rel_path
            )));
        }
    }

    Ok(dest)
}

fn collect_subdir_lua_files(
    canon_root: &Path,
    dir: &Path,
    rel_prefix: &str,
    kind: ScriptKind,
    depth: usize,
    out: &mut Vec<DiscoveredScriptFile>,
) {
    if depth >= MAX_SCRIPT_PATH_SEGMENTS {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for path in entries {
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if sym_meta.is_dir() {
            if !is_valid_script_ident(name) {
                continue;
            }
            let Ok(canon_sub) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon_sub.starts_with(canon_root) {
                continue;
            }
            let next_prefix = format!("{rel_prefix}/{name}");
            collect_subdir_lua_files(canon_root, &canon_sub, &next_prefix, kind, depth + 1, out);
        } else if sym_meta.is_file() && Path::new(name).extension().is_some_and(|ext| ext == "lua")
        {
            let rel_path = format!("{rel_prefix}/{name}");
            if validate_script_rel_path(&rel_path).is_err() {
                continue;
            }
            let Ok(canon_file) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon_file.starts_with(canon_root) || !canon_file.is_file() {
                continue;
            }
            out.push(DiscoveredScriptFile {
                rel_path,
                kind,
                canonical_path: canon_file,
                size_bytes: sym_meta.len(),
            });
        }
    }
}

/// Enumerates all valid `.lua` files inside `scripts_dir` (`init.lua`, `components/**`, `lib/**`,
/// and top-level standalone `*.lua`), returning `(has_init_lua, sorted_files)`.
pub fn enumerate_script_files(
    scripts_dir: &Path,
) -> Result<(bool, Vec<DiscoveredScriptFile>), std::io::Error> {
    let canon_root = fs::canonicalize(scripts_dir)?;
    let mut files = Vec::new();
    let mut has_init_lua = false;

    let mut top_entries: Vec<PathBuf> = fs::read_dir(&canon_root)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    top_entries.sort();

    for path in top_entries {
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if Path::new(name).extension().is_none_or(|ext| ext != "lua") {
            continue;
        }
        let Ok(validated) = validate_script_rel_path(name) else {
            continue;
        };
        let Ok(canon_file) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
            continue;
        }
        if validated.kind == ScriptKind::Entry {
            has_init_lua = true;
        }
        files.push(DiscoveredScriptFile {
            rel_path: validated.rel_path,
            kind: validated.kind,
            canonical_path: canon_file,
            size_bytes: sym_meta.len(),
        });
    }

    for (subdir, kind) in [
        ("components", ScriptKind::Component),
        ("lib", ScriptKind::Lib),
    ] {
        let sub_path = canon_root.join(subdir);
        if let Ok(meta) = fs::symlink_metadata(&sub_path)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Ok(canon_sub) = fs::canonicalize(&sub_path)
            && canon_sub.starts_with(&canon_root)
        {
            collect_subdir_lua_files(&canon_root, &canon_sub, subdir, kind, 1, &mut files);
        }
    }

    files.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    Ok((has_init_lua, files))
}

/// Discovers top-level `*.lua` scripts to load into `LuaSupervisor`.
///
/// If `<dir>/init.lua` exists, returns `("init", init_path)` first followed by any extra
/// standalone top-level `*.lua` files sorted alphabetically. Otherwise returns all top-level
/// `*.lua` files sorted alphabetically (preserving legacy behavior).
pub fn discover_top_level_scripts(dir: &Path) -> Result<Vec<(String, PathBuf)>, std::io::Error> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
        })
        .collect();
    entries.sort();

    let mut init_entry: Option<(String, PathBuf)> = None;
    let mut others: Vec<(String, PathBuf)> = Vec::new();
    for path in entries {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == "init" {
            init_entry = Some((stem.to_owned(), path));
        } else {
            others.push((stem.to_owned(), path));
        }
    }

    let mut ordered = Vec::with_capacity(others.len() + usize::from(init_entry.is_some()));
    if let Some(init) = init_entry {
        ordered.push(init);
    }
    ordered.extend(others);
    Ok(ordered)
}

/// Load top-level `*.lua` scripts inside `dir` into `supervisor` (`init.lua` first when present,
/// plus any extra standalone top-level `*.lua` files in deterministic alphabetical order),
/// returning both successful [`LoadReport`]s and per-file error diagnostics.
pub async fn load_scripts_from_dir_with_errors(
    supervisor: &LuaSupervisor,
    dir: &Path,
) -> Result<(Vec<LoadReport>, BTreeMap<String, String>), std::io::Error> {
    let entries = discover_top_level_scripts(dir)?;
    let mut reports = Vec::new();
    let mut errors = BTreeMap::new();

    for (stem, path) in entries {
        let rel_name = format!("{stem}.lua");
        match fs::read_to_string(&path) {
            Ok(source) => match supervisor.load_or_reload_script(&stem, source).await {
                Ok(report) => {
                    tracing::info!(
                        script_id = %report.script_id,
                        handlers = report.handlers.len(),
                        timers = report.timer_count,
                        dependencies = report.dependencies.len(),
                        "loaded Lua script"
                    );
                    reports.push(report);
                }
                Err(err) => {
                    tracing::error!(
                        script = %path.display(),
                        error = %err,
                        "failed to load Lua script"
                    );
                    errors.insert(rel_name, err.to_string());
                }
            },
            Err(err) => {
                tracing::error!(
                    script = %path.display(),
                    error = %err,
                    "failed to read Lua script file"
                );
                errors.insert(rel_name, err.to_string());
            }
        }
    }
    Ok((reports, errors))
}

/// Load top-level `*.lua` scripts inside `dir` into `supervisor` (`init.lua` first when present,
/// plus any extra standalone top-level `*.lua` files alphabetically), logging individual script
/// errors without aborting the Hub.
pub async fn load_scripts_from_dir(
    supervisor: &LuaSupervisor,
    dir: &Path,
) -> Result<Vec<LoadReport>, std::io::Error> {
    let (reports, _) = load_scripts_from_dir_with_errors(supervisor, dir).await?;
    Ok(reports)
}

fn map_host_action_cmd(cmd: HostActionCmd) -> Result<AgentCommand, LuaHostErr> {
    match cmd {
        HostActionCmd::Media { cmd } => {
            let parsed = match cmd.trim().to_ascii_lowercase().as_str() {
                "play_pause" | "playpause" => MediaCmd::PlayPause,
                "play" => MediaCmd::Play,
                "pause" => MediaCmd::Pause,
                "stop" => MediaCmd::Stop,
                "next" => MediaCmd::Next,
                "previous" | "prev" => MediaCmd::Previous,
                "mute" | "mute_toggle" => MediaCmd::MuteToggle,
                other => {
                    return Err(LuaHostErr::script_error(format!(
                        "unknown media command `{other}`"
                    )));
                }
            };
            Ok(AgentCommand::Media(parsed))
        }
        HostActionCmd::VolumeSet { level, target } => {
            if !level.is_finite() || level < 0.0 {
                return Err(LuaHostErr::script_error(
                    "volume level must be a non-negative finite number",
                ));
            }
            let scaled = if level <= 1.0 {
                (level * f64::from(MAX_VOLUME_LEVEL)).round()
            } else {
                level.min(f64::from(MAX_VOLUME_LEVEL)).round()
            };
            let level_0_to_1000 = (scaled as u16).min(MAX_VOLUME_LEVEL);
            let vol_target = match target.as_deref() {
                None | Some("" | "master") => VolumeTarget::Master,
                Some(app) => VolumeTarget::App(app.to_owned()),
            };
            Ok(AgentCommand::VolumeSet {
                target: vol_target,
                level_0_to_1000,
            })
        }
        HostActionCmd::Hotkey { key, mods } => {
            let parsed_key = parse_key_code(&key)?;
            let mut parsed_mods = Vec::with_capacity(mods.len());
            for m in &mods {
                parsed_mods.push(parse_modifier(m)?);
            }
            Ok(AgentCommand::Hotkey {
                physical_or_logical: parsed_key,
                mods: parsed_mods,
                press_or_tap: HotkeyMode::Tap,
            })
        }
        HostActionCmd::TypeText { text } => Ok(AgentCommand::TypeText { text }),
        HostActionCmd::Launch { app } => Ok(AgentCommand::LaunchApp { id_or_name: app }),
        HostActionCmd::Stats => Ok(AgentCommand::GetStats),
        HostActionCmd::AudioOutputs => Err(LuaHostErr::unsupported(
            "audio_outputs enumeration is not supported in Phase 1B",
        )),
        HostActionCmd::Custom { action, .. } => Err(LuaHostErr::unsupported(format!(
            "custom host action `{action}` is not supported"
        ))),
    }
}

fn parse_modifier(raw: &str) -> Result<Modifier, LuaHostErr> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Ok(Modifier::Ctrl),
        "shift" => Ok(Modifier::Shift),
        "alt" | "option" => Ok(Modifier::Alt),
        "meta" | "cmd" | "command" | "win" | "super" => Ok(Modifier::Meta),
        "mod" => Ok(Modifier::Mod),
        other => Err(LuaHostErr::script_error(format!(
            "unknown hotkey modifier `{other}`"
        ))),
    }
}

fn parse_key_code(raw: &str) -> Result<KeyCode, LuaHostErr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LuaHostErr::script_error("hotkey key cannot be empty"));
    }
    let lower = trimmed.to_ascii_lowercase();
    let named = match lower.as_str() {
        "escape" | "esc" => Some(NamedLogicalKey::Escape),
        "tab" => Some(NamedLogicalKey::Tab),
        "enter" | "return" => Some(NamedLogicalKey::Enter),
        "backspace" => Some(NamedLogicalKey::Backspace),
        "space" => Some(NamedLogicalKey::Space),
        "insert" => Some(NamedLogicalKey::Insert),
        "delete" | "del" => Some(NamedLogicalKey::Delete),
        "home" => Some(NamedLogicalKey::Home),
        "end" => Some(NamedLogicalKey::End),
        "pageup" | "page_up" => Some(NamedLogicalKey::PageUp),
        "pagedown" | "page_down" => Some(NamedLogicalKey::PageDown),
        "up" | "arrowup" | "arrow_up" => Some(NamedLogicalKey::ArrowUp),
        "down" | "arrowdown" | "arrow_down" => Some(NamedLogicalKey::ArrowDown),
        "left" | "arrowleft" | "arrow_left" => Some(NamedLogicalKey::ArrowLeft),
        "right" | "arrowright" | "arrow_right" => Some(NamedLogicalKey::ArrowRight),
        "f1" => Some(NamedLogicalKey::F1),
        "f2" => Some(NamedLogicalKey::F2),
        "f3" => Some(NamedLogicalKey::F3),
        "f4" => Some(NamedLogicalKey::F4),
        "f5" => Some(NamedLogicalKey::F5),
        "f6" => Some(NamedLogicalKey::F6),
        "f7" => Some(NamedLogicalKey::F7),
        "f8" => Some(NamedLogicalKey::F8),
        "f9" => Some(NamedLogicalKey::F9),
        "f10" => Some(NamedLogicalKey::F10),
        "f11" => Some(NamedLogicalKey::F11),
        "f12" => Some(NamedLogicalKey::F12),
        "f13" => Some(NamedLogicalKey::F13),
        "f14" => Some(NamedLogicalKey::F14),
        "f15" => Some(NamedLogicalKey::F15),
        "f16" => Some(NamedLogicalKey::F16),
        "f17" => Some(NamedLogicalKey::F17),
        "f18" => Some(NamedLogicalKey::F18),
        "f19" => Some(NamedLogicalKey::F19),
        "f20" => Some(NamedLogicalKey::F20),
        "f21" => Some(NamedLogicalKey::F21),
        "f22" => Some(NamedLogicalKey::F22),
        "f23" => Some(NamedLogicalKey::F23),
        "f24" => Some(NamedLogicalKey::F24),
        _ => None,
    };
    if let Some(nk) = named {
        return Ok(KeyCode::Physical(nk.to_physical_key()));
    }
    let mut chars = trimmed.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if let Some(pk) = ascii_alnum_to_physical(ch) {
            return Ok(KeyCode::Physical(pk));
        }
        return Ok(KeyCode::Logical(LogicalKey::Char(ch)));
    }
    Err(LuaHostErr::script_error(format!(
        "unsupported hotkey key `{trimmed}`"
    )))
}

const fn ascii_alnum_to_physical(ch: char) -> Option<PhysicalKey> {
    match ch.to_ascii_lowercase() {
        'a' => Some(PhysicalKey::KeyA),
        'b' => Some(PhysicalKey::KeyB),
        'c' => Some(PhysicalKey::KeyC),
        'd' => Some(PhysicalKey::KeyD),
        'e' => Some(PhysicalKey::KeyE),
        'f' => Some(PhysicalKey::KeyF),
        'g' => Some(PhysicalKey::KeyG),
        'h' => Some(PhysicalKey::KeyH),
        'i' => Some(PhysicalKey::KeyI),
        'j' => Some(PhysicalKey::KeyJ),
        'k' => Some(PhysicalKey::KeyK),
        'l' => Some(PhysicalKey::KeyL),
        'm' => Some(PhysicalKey::KeyM),
        'n' => Some(PhysicalKey::KeyN),
        'o' => Some(PhysicalKey::KeyO),
        'p' => Some(PhysicalKey::KeyP),
        'q' => Some(PhysicalKey::KeyQ),
        'r' => Some(PhysicalKey::KeyR),
        's' => Some(PhysicalKey::KeyS),
        't' => Some(PhysicalKey::KeyT),
        'u' => Some(PhysicalKey::KeyU),
        'v' => Some(PhysicalKey::KeyV),
        'w' => Some(PhysicalKey::KeyW),
        'x' => Some(PhysicalKey::KeyX),
        'y' => Some(PhysicalKey::KeyY),
        'z' => Some(PhysicalKey::KeyZ),
        '0' => Some(PhysicalKey::Digit0),
        '1' => Some(PhysicalKey::Digit1),
        '2' => Some(PhysicalKey::Digit2),
        '3' => Some(PhysicalKey::Digit3),
        '4' => Some(PhysicalKey::Digit4),
        '5' => Some(PhysicalKey::Digit5),
        '6' => Some(PhysicalKey::Digit6),
        '7' => Some(PhysicalKey::Digit7),
        '8' => Some(PhysicalKey::Digit8),
        '9' => Some(PhysicalKey::Digit9),
        _ => None,
    }
}

fn parse_patch_icon(val: &serde_json::Value) -> Result<Option<IconSpec>, LuaHostErr> {
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => {
            let norm = normalize_icon_name(s).ok_or_else(|| {
                LuaHostErr::script_error(format!("invalid Lucide icon name `{s}`"))
            })?;
            if !lucide_exists(norm) {
                return Err(LuaHostErr::script_error(format!(
                    "unknown Lucide icon `{norm}`"
                )));
            }
            Ok(Some(IconSpec::new(norm)))
        }
        serde_json::Value::Object(map) => {
            let raw_name = map
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    LuaHostErr::script_error("`icon` object must contain a `name` string")
                })?;
            let norm = normalize_icon_name(raw_name).ok_or_else(|| {
                LuaHostErr::script_error(format!("invalid Lucide icon name `{raw_name}`"))
            })?;
            if !lucide_exists(norm) {
                return Err(LuaHostErr::script_error(format!(
                    "unknown Lucide icon `{norm}`"
                )));
            }

            let parse_rgb = |key: &str| -> Result<Option<u32>, LuaHostErr> {
                match map.get(key) {
                    None | Some(serde_json::Value::Null) => Ok(None),
                    Some(v) => {
                        let raw = v.as_u64().ok_or_else(|| {
                            LuaHostErr::script_error(format!("`icon.{key}` must be an RGB int"))
                        })?;
                        if raw > u64::from(MAX_RGB_COLOR) {
                            return Err(LuaHostErr::script_error(format!(
                                "`icon.{key}` exceeds 0x00FFFFFF"
                            )));
                        }
                        Ok(Some(raw as u32))
                    }
                }
            };
            let parse_size = |key: &str| -> Result<Option<u16>, LuaHostErr> {
                match map.get(key) {
                    None | Some(serde_json::Value::Null) => Ok(None),
                    Some(v) => {
                        let raw = v
                            .as_u64()
                            .and_then(|n| u16::try_from(n).ok())
                            .ok_or_else(|| {
                                LuaHostErr::script_error(format!(
                                    "`icon.{key}` must be an integer in {MIN_ICON_SIZE_PX}..={MAX_ICON_SIZE_PX}"
                                ))
                            })?;
                        if !(MIN_ICON_SIZE_PX..=MAX_ICON_SIZE_PX).contains(&raw) {
                            return Err(LuaHostErr::script_error(format!(
                                "`icon.{key}` ({raw}) must be in {MIN_ICON_SIZE_PX}..={MAX_ICON_SIZE_PX}"
                            )));
                        }
                        Ok(Some(raw))
                    }
                }
            };
            let color_rgb = parse_rgb("color_rgb")?.or(parse_rgb("color")?);
            let size_px = parse_size("size_px")?.or(parse_size("size")?);
            let stroke_width_x10 = parse_patch_icon_stroke_width(map)?;

            Ok(Some(IconSpec {
                name: norm.to_owned(),
                color_rgb,
                size_px,
                stroke_width_x10,
            }))
        }
        _ => Err(LuaHostErr::script_error(
            "`icon` must be a string or object",
        )),
    }
}

fn parse_patch_icon_stroke_width(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<u8>, LuaHostErr> {
    if let Some(v) = map.get("stroke_width_x10")
        && !v.is_null()
    {
        let raw = v
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| {
                LuaHostErr::script_error("`icon.stroke_width_x10` must be an integer in 10..=30")
            })?;
        if !(MIN_STROKE_WIDTH_X10..=MAX_STROKE_WIDTH_X10).contains(&raw) {
            return Err(LuaHostErr::script_error(
                "`icon.stroke_width_x10` must be in 10..=30",
            ));
        }
        return Ok(Some(raw));
    }
    match map.get("stroke_width") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let f = v.as_f64().ok_or_else(|| {
                LuaHostErr::script_error("`icon.stroke_width` must be in 1.0..=3.0")
            })?;
            if !f.is_finite() || !(1.0..=3.0).contains(&f) {
                return Err(LuaHostErr::script_error(
                    "`icon.stroke_width` must be in 1.0..=3.0",
                ));
            }
            let scaled = (f * 10.0).round() as u8;
            Ok(Some(
                scaled.clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10),
            ))
        }
    }
}

fn parse_widget_delta(
    widget_id: &str,
    patch_json: &serde_json::Value,
) -> Result<(WidgetDelta, Option<IconSpec>), LuaHostErr> {
    if widget_id.is_empty() || widget_id.len() > MAX_WIDGET_ID_LEN || widget_id.contains('\0') {
        return Err(LuaHostErr::script_error(
            "widget_id invalid, out of bounds, or contains embedded NUL bytes",
        ));
    }
    let (mut delta, icon_spec) = parse_widget_delta_fields(patch_json)?;
    widget_id.clone_into(&mut delta.widget_id);
    Ok((delta, icon_spec))
}

fn parse_widget_delta_fields(
    patch_json: &serde_json::Value,
) -> Result<(WidgetDelta, Option<IconSpec>), LuaHostErr> {
    let Some(obj) = patch_json.as_object() else {
        return Err(LuaHostErr::script_error(
            "ui:patch payload must be a table/object",
        ));
    };

    let parse_opt_str = |key: &str| -> Result<Option<String>, LuaHostErr> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => {
                if s.len() > MAX_LABEL_LEN {
                    return Err(LuaHostErr::script_error(format!(
                        "`{key}` exceeds MAX_LABEL_LEN ({MAX_LABEL_LEN})"
                    )));
                }
                if s.contains('\0') {
                    return Err(LuaHostErr::script_error(format!(
                        "`{key}` cannot contain embedded NUL bytes"
                    )));
                }
                Ok(Some(s.clone()))
            }
            Some(_) => Err(LuaHostErr::script_error(format!(
                "`{key}` must be a string"
            ))),
        }
    };

    let parse_opt_rgb = |key: &str| -> Result<Option<u32>, LuaHostErr> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(v) => {
                let raw = v.as_u64().ok_or_else(|| {
                    LuaHostErr::script_error(format!("`{key}` must be an RGB int"))
                })?;
                if raw > u64::from(MAX_RGB_COLOR) {
                    return Err(LuaHostErr::script_error(format!(
                        "`{key}` exceeds 0x00FFFFFF"
                    )));
                }
                Ok(Some(raw as u32))
            }
        }
    };

    let parse_opt_i32 = |key: &str| -> Result<Option<i32>, LuaHostErr> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(v) => {
                let n = v
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| LuaHostErr::script_error(format!("`{key}` must be an int32")))?;
                Ok(Some(n))
            }
        }
    };

    let parse_opt_bool = |key: &str| -> Result<Option<bool>, LuaHostErr> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(LuaHostErr::script_error(format!("`{key}` must be a bool"))),
        }
    };

    let icon_spec = match obj.get("icon") {
        None => None,
        Some(v) => parse_patch_icon(v)?,
    };

    let img_hash16 = match obj.get("img_hash16") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(parse_hash16_hex(s).map_err(|err| {
            LuaHostErr::script_error(format!("invalid `img_hash16` hex string: {err}"))
        })?),
        Some(_) => {
            return Err(LuaHostErr::script_error(
                "`img_hash16` must be a 32-char hex string",
            ));
        }
    };

    Ok((
        WidgetDelta {
            widget_id: String::new(),
            label: parse_opt_str("label")?,
            sublabel: parse_opt_str("sublabel")?,
            bg_rgb: parse_opt_rgb("bg_rgb")?,
            fg_rgb: parse_opt_rgb("fg_rgb")?,
            value: parse_opt_i32("value")?,
            sparkline_push: parse_opt_i32("sparkline_push")?,
            img_hash16,
            active: parse_opt_bool("active")?,
            visible: parse_opt_bool("visible")?,
            enabled: parse_opt_bool("enabled")?,
        },
        icon_spec,
    ))
}

fn build_lua_http_policy(allow_private_hosts: &[String], max_response_bytes: usize) -> HttpPolicy {
    HttpPolicy {
        allow_private_networks: false,
        follow_redirects: false,
        allowed_hosts: Vec::new(),
        allow_private_hosts: allow_private_hosts.to_vec(),
        max_response_bytes,
        max_timeout_ms: MAX_LUA_HTTP_TIMEOUT_MS,
        ..HttpPolicy::default()
    }
}

fn is_host_in_allowlist(allow_private_hosts: &[String], host_canonical: &str) -> bool {
    allow_private_hosts.iter().any(|h| {
        let trimmed = h.trim().trim_start_matches('[').trim_end_matches(']');
        trimmed.eq_ignore_ascii_case(host_canonical)
    })
}

fn collect_bounded_response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut total_bytes: usize = 0;
    for (name, val) in headers {
        if out.len() >= DEFAULT_HTTP_MAX_HEADERS {
            break;
        }
        let k = name.as_str();
        let Ok(v) = val.to_str() else {
            continue;
        };
        if k.is_empty()
            || k.len() > DEFAULT_HTTP_MAX_HEADER_KEY_BYTES
            || v.len() > DEFAULT_HTTP_MAX_HEADER_VALUE_BYTES
            || k.bytes().any(|b| b <= 0x20 || b == b':' || b >= 0x7F)
            || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            continue;
        }
        let next_total = total_bytes.saturating_add(k.len()).saturating_add(v.len());
        if next_total > DEFAULT_HTTP_MAX_HEADERS_TOTAL_BYTES {
            continue;
        }
        if !out.contains_key(k) {
            total_bytes = next_total;
            out.insert(k.to_owned(), v.to_owned());
        }
    }
    out
}

fn parse_upload_params(
    fit: Option<&str>,
    format: Option<&str>,
    width: Option<u16>,
    height: Option<u16>,
) -> Result<(u16, u16, ResizeMode, AssetFormat), LuaHostErr> {
    let w = width
        .unwrap_or(DEFAULT_UPLOAD_IMAGE_DIM)
        .clamp(1, MAX_UPLOAD_IMAGE_DIM);
    let h = height
        .unwrap_or(DEFAULT_UPLOAD_IMAGE_DIM)
        .clamp(1, MAX_UPLOAD_IMAGE_DIM);
    let resize_mode = match fit.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("contain") => ResizeMode::Contain,
        Some("cover") => ResizeMode::Cover,
        Some("stretch") => ResizeMode::Stretch,
        Some(other) => {
            return Err(LuaHostErr::script_error(format!(
                "unsupported upload_image `fit` `{other}` (expected cover, contain, or stretch)"
            )));
        }
    };
    let asset_fmt = match format.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("rgb565") => AssetFormat::Rgb565,
        Some("rgb565a8") => AssetFormat::Rgb565a8,
        Some(other) => {
            return Err(LuaHostErr::script_error(format!(
                "unsupported upload_image `format` `{other}` (expected rgb565 or rgb565a8)"
            )));
        }
    };
    Ok((w, h, resize_mode, asset_fmt))
}

async fn resolve_upload_image_bytes(
    url: Option<String>,
    bytes: Option<Vec<u8>>,
    timeout_ms: Option<u64>,
    allow_private: &[String],
) -> Result<Vec<u8>, LuaHostErr> {
    match (url, bytes) {
        (Some(_), Some(_)) => Err(LuaHostErr::script_error(
            "upload_image accepts either `url` or `bytes`, not both",
        )),
        (None, None) => Err(LuaHostErr::script_error(
            "upload_image requires either `url` or `bytes`",
        )),
        (Some(target_url), None) => {
            let req = HttpRequestOpts {
                method: "GET".to_owned(),
                url: target_url,
                headers: BTreeMap::new(),
                body: None,
                timeout_ms,
                max_response_bytes: Some(MAX_HUB_ASSET_UPLOAD_BYTES),
                follow_redirects: false,
            };
            let (status, _headers, body) =
                fetch_url_ssrf_safe_bytes(req, allow_private, MAX_HUB_ASSET_UPLOAD_BYTES).await?;
            if !(200..300).contains(&status) {
                return Err(LuaHostErr::script_error(format!(
                    "image fetch returned HTTP status {status}"
                )));
            }
            Ok(body)
        }
        (None, Some(raw)) => {
            if raw.is_empty() {
                return Err(LuaHostErr::script_error(
                    "upload_image `bytes` cannot be empty",
                ));
            }
            if raw.len() > MAX_HUB_ASSET_UPLOAD_BYTES {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "upload_image `bytes` ({} bytes) exceeds limit ({MAX_HUB_ASSET_UPLOAD_BYTES} bytes)",
                    raw.len()
                )));
            }
            Ok(raw)
        }
    }
}

async fn build_ssrf_safe_client(
    parsed: &Url,
    policy: &HttpPolicy,
    allow_private_hosts: &[String],
    deadline: tokio::time::Instant,
    timeout_ms: u64,
) -> Result<reqwest::Client, LuaHostErr> {
    let Some(host) = parsed.host().map(|h| h.to_owned()) else {
        return Err(LuaHostErr::script_error("URL is missing a host"));
    };
    let host_canonical = match &host {
        Host::Ipv4(v4) => v4.to_string(),
        Host::Ipv6(v6) => v6.to_string(),
        Host::Domain(d) => d.to_ascii_lowercase(),
    };
    let host_allowed = is_host_in_allowlist(allow_private_hosts, &host_canonical);
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });

    let mut client_builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(timeout_ms))
        .user_agent("OpenPlaten-Hub/0.1");

    match host {
        Host::Ipv4(v4) => {
            if !host_allowed {
                policy.validate_ip(std::net::IpAddr::V4(v4))?;
            }
        }
        Host::Ipv6(v6) => {
            if !host_allowed {
                policy.validate_ip(std::net::IpAddr::V6(v6))?;
            }
        }
        Host::Domain(domain) => {
            let lookup =
                tokio::time::timeout_at(deadline, tokio::net::lookup_host((domain.as_str(), port)))
                    .await
                    .map_err(|_| {
                        LuaHostErr::timeout(format!("DNS lookup timed out after {timeout_ms}ms"))
                    })?
                    .map_err(|err| {
                        LuaHostErr::script_error(format!(
                            "DNS resolution failed for `{domain}`: {err}"
                        ))
                    })?;

            let mut addrs: Vec<SocketAddr> = lookup.collect();
            if addrs.is_empty() {
                return Err(LuaHostErr::script_error(format!(
                    "DNS returned no addresses for `{domain}`"
                )));
            }
            for addr in &addrs {
                if !host_allowed {
                    policy.validate_ip(addr.ip())?;
                }
            }
            // Prefer IPv4 when both families pass validation, pinning strictly to validated addrs.
            addrs.sort_by_key(|a| u8::from(a.is_ipv6()));
            client_builder = client_builder.resolve_to_addrs(&domain, &addrs);
        }
    }

    client_builder
        .build()
        .map_err(|err| LuaHostErr::outcome_unknown(format!("failed to build HTTP client: {err}")))
}

/// Perform an SSRF-safe, DNS-pinned outbound HTTP request with strict timeout, redirect-disabled,
/// and streaming response-size enforcement.
async fn fetch_url_ssrf_safe_bytes(
    opts: HttpRequestOpts,
    allow_private_hosts: &[String],
    max_response_bytes: usize,
) -> Result<(u16, BTreeMap<String, String>, Vec<u8>), LuaHostErr> {
    let policy = build_lua_http_policy(allow_private_hosts, max_response_bytes);
    let validated = policy.validate_request(opts)?;
    let parsed = Url::parse(&validated.url)
        .map_err(|err| LuaHostErr::script_error(format!("invalid URL: {err}")))?;
    let timeout_ms = validated
        .timeout_ms
        .unwrap_or(DEFAULT_HTTP_DEFAULT_TIMEOUT_MS)
        .clamp(1, MAX_LUA_HTTP_TIMEOUT_MS);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let client =
        build_ssrf_safe_client(&parsed, &policy, allow_private_hosts, deadline, timeout_ms).await?;

    let method = reqwest::Method::from_bytes(validated.method.as_bytes())
        .map_err(|err| LuaHostErr::script_error(format!("invalid HTTP method: {err}")))?;
    let mut req_builder = client.request(method, parsed);
    for (k, v) in &validated.headers {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
            LuaHostErr::script_error(format!("invalid request header name: {err}"))
        })?;
        let val = HeaderValue::from_str(v).map_err(|err| {
            LuaHostErr::script_error(format!("invalid request header value: {err}"))
        })?;
        req_builder = req_builder.header(name, val);
    }
    if let Some(body) = validated.body {
        req_builder = req_builder.body(body);
    }

    let mut resp = tokio::time::timeout_at(deadline, req_builder.send())
        .await
        .map_err(|_| LuaHostErr::timeout(format!("HTTP request timed out after {timeout_ms}ms")))?
        .map_err(|err| {
            if err.is_timeout() {
                LuaHostErr::timeout(format!("HTTP request timed out after {timeout_ms}ms"))
            } else {
                LuaHostErr::script_error(format!("HTTP request failed: {err}"))
            }
        })?;

    let status = resp.status().as_u16();
    let headers = collect_bounded_response_headers(resp.headers());
    if let Some(cl) = resp.content_length()
        && cl > max_response_bytes as u64
    {
        return Err(LuaHostErr::budget_exceeded(format!(
            "HTTP response Content-Length ({cl} bytes) exceeds limit ({max_response_bytes} bytes)"
        )));
    }

    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout_at(deadline, resp.chunk())
        .await
        .map_err(|_| {
            LuaHostErr::timeout(format!("HTTP response read timed out after {timeout_ms}ms"))
        })?
        .map_err(|err| {
            if err.is_timeout() {
                LuaHostErr::timeout(format!("HTTP response read timed out after {timeout_ms}ms"))
            } else {
                LuaHostErr::script_error(format!("HTTP response read failed: {err}"))
            }
        })?
    {
        let next_len = body.len().saturating_add(chunk.len());
        if next_len > max_response_bytes {
            return Err(LuaHostErr::budget_exceeded(format!(
                "HTTP response body exceeded limit ({max_response_bytes} bytes)"
            )));
        }
        body.extend_from_slice(&chunk);
    }

    Ok((status, headers, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApiToken, HubConfig};
    use crate::session::LiveMediaState;
    use base64::Engine as _;
    use openplaten_lua::LuaErrorCode;

    fn make_bridge() -> (Arc<HubState>, HubLuaBridge) {
        let state = Arc::new(
            HubState::new(
                HubConfig::new(ApiToken::generate()),
                Arc::new(crate::router::TargetRegistry::new()),
                crate::scene::default_phase1b_scene(),
            )
            .expect("hub state"),
        );
        let bridge = HubLuaBridge::new(Arc::clone(&state));
        (state, bridge)
    }

    #[tokio::test]
    async fn http_request_rejects_ssrf_private_and_reserved_ips() {
        let (_state, bridge) = make_bridge();
        let blocked_urls = [
            "http://127.0.0.1:4170/api/v1/health",
            "http://10.0.0.1/internal",
            "http://172.16.0.5/internal",
            "http://192.168.1.10/status",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/cgnat",
            "http://0.0.0.0/zero",
            "http://[::1]:4170/",
            "http://[::ffff:127.0.0.1]:4170/",
            "http://[fc00::1]/ula",
            "http://localhost:4170/",
            "file:///etc/passwd",
        ];
        for url in blocked_urls {
            let err = bridge
                .http_request(HttpRequestOpts {
                    method: "GET".to_owned(),
                    url: url.to_owned(),
                    headers: BTreeMap::new(),
                    body: None,
                    timeout_ms: Some(1_000),
                    max_response_bytes: Some(1024),
                    follow_redirects: false,
                })
                .await
                .expect_err("SSRF URL must be rejected");
            assert_eq!(
                err.code,
                LuaErrorCode::PermissionDenied,
                "expected permission_denied for {url}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn upload_image_ingests_svg_and_png_bytes() {
        let (state, bridge) = make_bridge();

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#38bdf8"/></svg>"##;
        let svg_info = bridge
            .upload_image(UploadImageOpts {
                url: None,
                bytes: Some(svg.to_vec()),
                width: Some(64),
                height: Some(64),
                fit: Some("contain".to_owned()),
                format: Some("rgb565a8".to_owned()),
                timeout_ms: None,
            })
            .await
            .expect("upload svg");
        assert_eq!(svg_info.hash16.len(), 32);
        assert_eq!(svg_info.width, 64);
        assert_eq!(svg_info.height, 64);
        let svg_hash = parse_hash16_hex(&svg_info.hash16).expect("valid hash16");
        assert!(state.assets().get_by_hash16(&svg_hash).is_some());

        // 1x1 transparent PNG
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=")
            .expect("decode png b64");
        let png_info = bridge
            .upload_image(UploadImageOpts {
                url: None,
                bytes: Some(png),
                width: Some(96),
                height: Some(96),
                fit: Some("cover".to_owned()),
                format: Some("rgb565".to_owned()),
                timeout_ms: None,
            })
            .await
            .expect("upload png");
        assert_eq!(png_info.hash16.len(), 32);
        assert_eq!(png_info.width, 96);
        assert_eq!(png_info.height, 96);
        let png_hash = parse_hash16_hex(&png_info.hash16).expect("valid hash16");
        assert!(state.assets().get_by_hash16(&png_hash).is_some());

        // Reject missing or conflicting sources
        assert!(
            bridge
                .upload_image(UploadImageOpts {
                    url: None,
                    bytes: None,
                    width: None,
                    height: None,
                    fit: None,
                    format: None,
                    timeout_ms: None,
                })
                .await
                .is_err()
        );
        assert!(
            bridge
                .upload_image(UploadImageOpts {
                    url: Some("https://example.com/a.png".to_owned()),
                    bytes: Some(svg.to_vec()),
                    width: None,
                    height: None,
                    fit: None,
                    format: None,
                    timeout_ms: None,
                })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn get_media_returns_none_when_idle_and_snapshot_when_active() {
        let (state, bridge) = make_bridge();
        assert!(bridge.get_media().await.expect("idle media").is_none());

        state.update_live_state(|st| {
            st.media = LiveMediaState {
                title: "Midnight City".to_owned(),
                artist: "M83".to_owned(),
                album: "Hurry Up, We're Dreaming".to_owned(),
                is_playing: true,
                art_hash16_hex: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
                art_src_w: Some(80),
                art_src_h: Some(80),
                source_id: Some("TIDAL.exe#1".to_owned()),
                source_app: Some("TIDAL.exe".to_owned()),
                source_label: Some("TIDAL".to_owned()),
                ..LiveMediaState::default()
            };
        });

        let snap = bridge
            .get_media()
            .await
            .expect("active media")
            .expect("some media");
        assert_eq!(snap.title, "Midnight City");
        assert_eq!(snap.artist, "M83");
        assert_eq!(snap.art_src_w, Some(80));
        assert_eq!(snap.art_src_h, Some(80));
        assert_eq!(snap.source_label, "TIDAL");
        assert!(snap.art_target_dim >= 96);
    }

    #[tokio::test]
    async fn repo_scripts_dir_including_hi_res_art_loads_cleanly_in_sandbox() {
        let (_state, bridge) = make_bridge();
        let scripts_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
        let mut cfg = openplaten_lua::LuaRuntimeConfig::default();
        cfg.sandbox.scripts_dir = Some(scripts_dir.clone());
        cfg.http_policy.max_timeout_ms = MAX_LUA_HTTP_TIMEOUT_MS;
        let supervisor = LuaSupervisor::spawn(cfg, Arc::new(bridge)).expect("spawn lua supervisor");

        let (reports, errors) = load_scripts_from_dir_with_errors(&supervisor, &scripts_dir)
            .await
            .expect("load repo scripts");
        assert!(
            errors.is_empty(),
            "expected zero Lua script errors, got {errors:?}"
        );
        let init_report = reports
            .iter()
            .find(|r| r.script_id == "init")
            .expect("init.lua loaded");
        assert!(
            init_report
                .dependencies
                .iter()
                .any(|p| p.ends_with("hi_res_art.lua")),
            "expected init.lua dependencies to include hi_res_art.lua: {:?}",
            init_report.dependencies
        );
        assert!(
            init_report
                .timer_sources
                .keys()
                .any(|k| k.ends_with("hi_res_art.lua")),
            "expected hi_res_art.lua timer registered: {:?}",
            init_report.timer_sources
        );

        supervisor.shutdown().await;
    }
}
