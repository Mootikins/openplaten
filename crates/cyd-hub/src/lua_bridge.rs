//! Bridge connecting `crates/cyd-lua` (`LuaSupervisor`) to `cyd-hub`'s [`TargetRegistry`]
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
use std::sync::Arc;
use std::time::SystemTime;

use cyd_agent::{
    AgentCommand, HotkeyMode, KeyCode, LogicalKey, MAX_VOLUME_LEVEL, MediaCmd, Modifier,
    NamedLogicalKey, PhysicalKey, VolumeTarget,
};
use cyd_lua::{
    BoxFuture, HostActionCmd, HttpRequestOpts, HttpResponse, InteractionMeta, LoadReport,
    LuaHostBridge, LuaHostErr, LuaSupervisor,
};
use cyd_protocol::{MAX_LABEL_LEN, MAX_WIDGET_ID_LEN, WidgetDelta};

use crate::scene::MAX_RGB_COLOR;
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
            let delta = parse_widget_delta(widget_id, &patch_json)?;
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

fn parse_widget_delta(
    widget_id: &str,
    patch_json: &serde_json::Value,
) -> Result<WidgetDelta, LuaHostErr> {
    if widget_id.is_empty() || widget_id.len() > MAX_WIDGET_ID_LEN {
        return Err(LuaHostErr::script_error("widget_id length out of bounds"));
    }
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

    Ok(WidgetDelta {
        widget_id: widget_id.to_owned(),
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
    })
}
