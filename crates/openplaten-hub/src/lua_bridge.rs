//! Bridge connecting `crates/openplaten-lua` (`LuaSupervisor`) to `openplaten-hub`'s [`TargetRegistry`]
//! and connected deck sessions ([`HubState`]).
//!
//! Key guarantees:
//! - Resolves a **fresh** [`ActionContext`] via [`crate::TargetRegistry`] whenever
//!   `meta.target_session == 0` (e.g. `deck:every(...)` Lua timers) or when a script explicitly
//!   targets a host other than `meta.active_target_id`, avoiding false `StaleContext` errors.
//! - Retains immutable captured [`ActionContext`] for widget handlers targeting `"active"`.
//! - Validates `ui_patch` fields against protocol bounds before broadcasting `WidgetPatch` frames.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use openplaten_agent::{
    AgentCommand, HotkeyMode, KeyCode, LogicalKey, MAX_VOLUME_LEVEL, MediaCmd, Modifier,
    NamedLogicalKey, PhysicalKey, VolumeTarget,
};
use openplaten_assets::{
    DEFAULT_ICON_SIZE_PX, DEFAULT_STROKE_WIDTH_X10, IconSpec, MAX_ICON_SIZE_PX,
    MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10, lucide_exists,
    normalize_icon_name,
};
use openplaten_lua::{
    BoxFuture, DEFAULT_EXEC_MAX_OUTPUT_BYTES, DEFAULT_EXEC_TIMEOUT_MS, ExecRequest, ExecResponse,
    HostActionCmd, HttpRequestOpts, HttpResponse, InteractionMeta, LoadReport, LuaHostBridge,
    LuaHostErr, LuaSupervisor, MAX_EXEC_MAX_OUTPUT_BYTES, MAX_EXEC_TIMEOUT_MS,
};
use openplaten_protocol::{MAX_LABEL_LEN, MAX_WIDGET_ID_LEN, WidgetDelta};

use crate::assets::parse_hash16_hex;
use crate::scene::{CompositeNodeKind, DataBinding, MAX_RGB_COLOR};
use crate::session::{DEFAULT_ACTION_DEADLINE, HubState};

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

    fn resolve_widget_icon_defaults(
        &self,
        widget_id: &str,
        patch_fg_rgb: Option<u32>,
    ) -> (u32, u16) {
        const FALLBACK_FG: u32 = 0x00F1_F5F9;
        let scene = self.state.scene_snapshot();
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

    fn ui_patch<'a>(
        &'a self,
        widget_id: &'a str,
        patch_json: serde_json::Value,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            if widget_id.starts_with("lua:") {
                let binding =
                    DataBinding::parse_str(widget_id).map_err(LuaHostErr::script_error)?;
                let (template_delta, icon_spec) = parse_widget_delta_fields(&patch_json)?;
                self.state.update_lua_binding(
                    widget_id,
                    template_delta.label.as_deref(),
                    template_delta.sublabel.as_deref(),
                    template_delta.active,
                    template_delta.value,
                );
                let target_ids: Vec<String> = {
                    let scene = self.state.scene_snapshot();
                    scene
                        .targets_for_binding(&binding)
                        .into_iter()
                        .map(|t| t.id.to_owned())
                        .collect()
                };
                if target_ids.is_empty() {
                    return Ok(());
                }
                let mut deltas = Vec::with_capacity(target_ids.len());
                for tid in target_ids {
                    let mut delta = template_delta.clone();
                    delta.widget_id = tid.clone();
                    if let Some(ref spec) = icon_spec {
                        let (default_color, default_size) =
                            self.resolve_widget_icon_defaults(&tid, delta.fg_rgb);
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
                    deltas.push(delta);
                }
                let _ = self.state.broadcast_widget_patch(&deltas);
                return Ok(());
            }

            let (mut delta, icon_spec) = parse_widget_delta(widget_id, &patch_json)?;
            if let Some(spec) = icon_spec {
                let (default_color, default_size) =
                    self.resolve_widget_icon_defaults(widget_id, delta.fg_rgb);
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
            let _ = self.state.broadcast_widget_patch(&[delta]);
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
            let scene = self.state.scene_snapshot();
            if !scene.has_tab(tab_id) {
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

    fn http_request(
        &self,
        _opts: HttpRequestOpts,
    ) -> BoxFuture<'_, Result<HttpResponse, LuaHostErr>> {
        Box::pin(async {
            Err(LuaHostErr::unsupported(
                "outbound HTTP requests are disabled in this Hub build",
            ))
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

/// Load all top-level `*.lua` scripts inside `dir` into `supervisor` in deterministic filename
/// order, logging individual script errors without aborting the Hub.
pub async fn load_scripts_from_dir(
    supervisor: &LuaSupervisor,
    dir: &Path,
) -> Result<Vec<LoadReport>, std::io::Error> {
    let mut entries: Vec<_> = fs::read_dir(dir)?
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

    let mut reports = Vec::new();
    for path in entries {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        match fs::read_to_string(&path) {
            Ok(source) => match supervisor.load_or_reload_script(stem, source).await {
                Ok(report) => {
                    tracing::info!(
                        script_id = %report.script_id,
                        handlers = report.handlers.len(),
                        timers = report.timer_count,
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
                }
            },
            Err(err) => {
                tracing::error!(
                    script = %path.display(),
                    error = %err,
                    "failed to read Lua script file"
                );
            }
        }
    }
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

    Ok((
        WidgetDelta {
            widget_id: String::new(),
            label: parse_opt_str("label")?,
            sublabel: parse_opt_str("sublabel")?,
            bg_rgb: parse_opt_rgb("bg_rgb")?,
            fg_rgb: parse_opt_rgb("fg_rgb")?,
            value: parse_opt_i32("value")?,
            sparkline_push: parse_opt_i32("sparkline_push")?,
            img_hash16: None,
            active: parse_opt_bool("active")?,
            visible: parse_opt_bool("visible")?,
            enabled: parse_opt_bool("enabled")?,
        },
        icon_spec,
    ))
}
