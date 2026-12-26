//! Unified Action Builder model shared by Deck Widgets and Studio Composite Nodes.
//!
//! Parses and serializes every `openplaten-hub` `ButtonAction` / `AgentCommand` JSON variant cleanly
//! without losing unknown future action shapes.

use serde_json::{Value, json};

/// Discriminant for the unified Action Builder type selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKindChoice {
    None,
    Media,
    VolumeStep,
    VolumeSet,
    VolumeSlider,
    NamedHotkey,
    Hotkey,
    HoldKey,
    TypeText,
    LaunchApp,
    RunProcess,
    RunShell,
    SwitchTab,
    CycleTarget,
    SwitchTarget,
    GetStats,
    ReleaseAll,
}

impl ActionKindChoice {
    /// All supported action choices in UI display order.
    pub const ALL: [Self; 17] = [
        Self::None,
        Self::Media,
        Self::VolumeStep,
        Self::VolumeSet,
        Self::VolumeSlider,
        Self::NamedHotkey,
        Self::Hotkey,
        Self::HoldKey,
        Self::TypeText,
        Self::LaunchApp,
        Self::RunProcess,
        Self::RunShell,
        Self::SwitchTab,
        Self::CycleTarget,
        Self::SwitchTarget,
        Self::GetStats,
        Self::ReleaseAll,
    ];

    /// Compact label for the Action Builder pills.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Unbound",
            Self::Media => "Media",
            Self::VolumeStep => "Vol Step",
            Self::VolumeSet => "Vol Set",
            Self::VolumeSlider => "Vol Slider",
            Self::NamedHotkey => "Named Key",
            Self::Hotkey => "Hotkey",
            Self::HoldKey => "Hold (PTT)",
            Self::TypeText => "Type Text",
            Self::LaunchApp => "Launch App",
            Self::RunProcess => "Process",
            Self::RunShell => "Shell",
            Self::SwitchTab => "Switch Tab",
            Self::CycleTarget => "Cycle Target",
            Self::SwitchTarget => "Set Target",
            Self::GetStats => "Host Stats",
            Self::ReleaseAll => "Release All",
        }
    }

    /// Plain-English 1-sentence explanation shown in the Action Builder.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::None => {
                "No built-in action assigned. Pressing does nothing unless handled by a Lua script."
            }
            Self::Media => {
                "Controls media playback on the active PC (play/pause, next, previous, stop, or mute)."
            }
            Self::VolumeStep => {
                "Adjusts system or app volume up or down by a fixed step on the active PC."
            }
            Self::VolumeSet => {
                "Sets system or app volume directly to a specific level (0-1000) on the active PC."
            }
            Self::VolumeSlider => {
                "Binds a slider directly to continuous master or per-app volume control on the active PC."
            }
            Self::NamedHotkey => {
                "Triggers a cross-platform named shortcut (such as copy, paste, undo, or lock screen) on the active PC."
            }
            Self::Hotkey => {
                "Presses and releases a keyboard key combination (optional modifiers plus a key) on the active PC."
            }
            Self::HoldKey => {
                "Holds a key combination down while your finger stays pressed and releases it on lift (ideal for push-to-talk)."
            }
            Self::TypeText => {
                "Types a fixed text string directly into the focused window on the active PC."
            }
            Self::LaunchApp => {
                "Launches or focuses an installed application by name or ID on the active PC."
            }
            Self::RunProcess => {
                "Runs an executable directly with optional arguments on the active PC without invoking a shell."
            }
            Self::RunShell => "Executes a shell command string on the active PC.",
            Self::SwitchTab => "Switches the touchscreen deck directly to the chosen tab.",
            Self::CycleTarget => "Cycles the active target PC to the next connected agent.",
            Self::SwitchTarget => "Routes deck actions directly to a specific target PC agent.",
            Self::GetStats => {
                "Requests an immediate CPU, RAM, and host telemetry refresh from the active PC."
            }
            Self::ReleaseAll => {
                "Emergency key-release: immediately releases every held keyboard key on the active PC (fixes stuck Shift/Ctrl/PTT keys)."
            }
        }
    }
}

/// Supported `AgentCommand::Media` sub-commands (matching `openplaten_agent::MediaCmd` 1:1).
pub const MEDIA_COMMANDS: [(&str, &str); 7] = [
    ("play_pause", "Play / Pause"),
    ("play", "Play"),
    ("pause", "Pause"),
    ("stop", "Stop"),
    ("next", "Next"),
    ("previous", "Previous"),
    ("mute_toggle", "Mute Toggle"),
];

/// Supported modifier keys for `Hotkey`.
pub const HOTKEY_MODIFIERS: [(&str, &str); 4] = [
    ("ctrl", "Ctrl"),
    ("shift", "Shift"),
    ("alt", "Alt"),
    ("meta", "Win/Cmd"),
];

/// Curated named hotkey IDs matching `openplaten-hub` / agent defaults.
pub const NAMED_HOTKEY_PRESETS: [&str; 8] = [
    "edit.copy",
    "edit.paste",
    "edit.undo",
    "edit.redo",
    "system.lock",
    "system.screenshot",
    "window.switch",
    "media.mute",
];

/// Structured editable draft representing an `openplaten-hub` `ButtonAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionDraft {
    pub kind: ActionKindChoice,
    /// Primary parameter (hotkey id, physical key, text to type, app name, executable, shell cmd, `tab_id`, `target_id`, media cmd).
    pub primary: String,
    /// Secondary parameter (process args space-separated, or volume app target when not `"master"`).
    pub secondary: String,
    /// Numeric parameter (volume delta or volume level `0..=1000`).
    pub number: i32,
    /// Modifier flags for `Hotkey` / `HoldKey` (`["ctrl", "shift", "alt", "meta"]`).
    pub modifiers: Vec<String>,
    /// Optional hold lease TTL in milliseconds preserved on `HoldKey` round-trips.
    pub ttl_ms: Option<u64>,
}

impl Default for ActionDraft {
    fn default() -> Self {
        Self {
            kind: ActionKindChoice::None,
            primary: String::new(),
            secondary: String::new(),
            number: 50,
            modifiers: Vec::new(),
            ttl_ms: None,
        }
    }
}

/// Canonicalize a user-entered modifier token into an `openplaten_agent::Modifier` `snake_case` variant.
#[must_use]
pub fn canonicalize_modifier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "left_control" | "right_control" => Some("ctrl"),
        "shift" | "left_shift" | "right_shift" => Some("shift"),
        "alt" | "option" | "left_alt" | "right_alt" => Some("alt"),
        "meta" | "win" | "cmd" | "super" | "left_meta" | "right_meta" => Some("meta"),
        "mod" => Some("mod"),
        _ => None,
    }
}

/// Canonicalize a user-entered key token into an `openplaten_agent::PhysicalKey` `snake_case` variant
/// (e.g. `"a"` -> `"key_a"`, `"5"` -> `"digit5"`, `"esc"` -> `"escape"`, `"f13"` -> `"f13"`).
#[must_use]
pub fn canonicalize_physical_key(raw: &str) -> String {
    let low = raw.trim().to_ascii_lowercase();
    if low.len() == 1 {
        let b = low.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return format!("key_{}", char::from(b));
        }
        if b.is_ascii_digit() {
            return format!("digit{}", char::from(b));
        }
    }
    match low.as_str() {
        "esc" => "escape".to_owned(),
        "ret" | "return" => "enter".to_owned(),
        "del" => "delete".to_owned(),
        "ins" => "insert".to_owned(),
        "bs" => "backspace".to_owned(),
        "spc" => "space".to_owned(),
        "pgup" => "page_up".to_owned(),
        "pgdn" | "pgdown" => "page_down".to_owned(),
        "up" => "arrow_up".to_owned(),
        "down" => "arrow_down".to_owned(),
        "left" => "arrow_left".to_owned(),
        "right" => "arrow_right".to_owned(),
        _ => low,
    }
}

fn extract_keycode_str(val: &Value) -> Option<String> {
    if let Some(p) = val.get("physical").and_then(Value::as_str) {
        return Some(p.to_owned());
    }
    if let Some(logical) = val.get("logical") {
        if let Some(ch) = logical.get("char").and_then(Value::as_str) {
            return Some(ch.to_owned());
        }
        if let Some(named) = logical.get("named").and_then(Value::as_str) {
            return Some(named.to_owned());
        }
    }
    val.as_str().map(ToOwned::to_owned)
}

fn push_unique_mod(mods: &mut Vec<String>, m: &str) {
    if !mods.iter().any(|existing| existing == m) {
        mods.push(m.to_owned());
    }
}

impl ActionDraft {
    /// Parse an existing `openplaten-hub` `ButtonAction` JSON value into an editable [`ActionDraft`].
    #[must_use]
    pub fn from_json(val: Option<&Value>) -> Self {
        let Some(obj) = val.and_then(Value::as_object) else {
            return Self::default();
        };
        let action_tag = obj.get("action").and_then(Value::as_str).unwrap_or("");
        match action_tag {
            "cycle_target" => Self {
                kind: ActionKindChoice::CycleTarget,
                ..Self::default()
            },
            "switch_target" => Self {
                kind: ActionKindChoice::SwitchTarget,
                primary: obj
                    .get("target_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                ..Self::default()
            },
            "switch_tab" => Self {
                kind: ActionKindChoice::SwitchTab,
                primary: obj
                    .get("tab_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                ..Self::default()
            },
            "volume_slider" => Self {
                kind: ActionKindChoice::VolumeSlider,
                secondary: extract_volume_target_app(obj.get("target")),
                ..Self::default()
            },
            "hold_key" => {
                let mut modifiers = Vec::new();
                if let Some(arr) = obj.get("mods").and_then(Value::as_array) {
                    for m in arr.iter().filter_map(Value::as_str) {
                        if let Some(cm) = canonicalize_modifier(m) {
                            push_unique_mod(&mut modifiers, cm);
                        }
                    }
                }
                let keys = obj.get("keys").and_then(Value::as_array).map_or_else(
                    || "f13".to_owned(),
                    |arr| {
                        let mut parts = Vec::new();
                        for item in arr {
                            if let Some(k) = extract_keycode_str(item) {
                                if let Some(cm) = canonicalize_modifier(&k) {
                                    push_unique_mod(&mut modifiers, cm);
                                } else {
                                    parts.push(k);
                                }
                            }
                        }
                        if parts.is_empty() {
                            "f13".to_owned()
                        } else {
                            parts.join("+")
                        }
                    },
                );
                let ttl_ms = obj.get("ttl_ms").and_then(Value::as_u64);
                Self {
                    kind: ActionKindChoice::HoldKey,
                    primary: keys,
                    modifiers,
                    ttl_ms,
                    ..Self::default()
                }
            }
            "agent" => parse_agent_action(obj),
            _ => Self::default(),
        }
    }

    /// Create a sensible default draft when switching to a new [`ActionKindChoice`].
    #[must_use]
    pub fn default_for_kind(kind: ActionKindChoice) -> Self {
        match kind {
            ActionKindChoice::None => Self::default(),
            ActionKindChoice::Media => Self {
                kind,
                primary: "play_pause".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::VolumeStep => Self {
                kind,
                number: 50,
                ..Self::default()
            },
            ActionKindChoice::VolumeSet => Self {
                kind,
                number: 500,
                ..Self::default()
            },
            ActionKindChoice::VolumeSlider
            | ActionKindChoice::CycleTarget
            | ActionKindChoice::GetStats
            | ActionKindChoice::ReleaseAll => Self {
                kind,
                ..Self::default()
            },
            ActionKindChoice::NamedHotkey => Self {
                kind,
                primary: "edit.copy".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::Hotkey => Self {
                kind,
                primary: "f13".to_owned(),
                modifiers: vec!["ctrl".to_owned()],
                ..Self::default()
            },
            ActionKindChoice::HoldKey => Self {
                kind,
                primary: "f13".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::TypeText => Self {
                kind,
                primary: "Hello".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::LaunchApp => Self {
                kind,
                primary: "spotify".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::RunProcess => Self {
                kind,
                primary: "notepad.exe".to_owned(),
                secondary: String::new(),
                ..Self::default()
            },
            ActionKindChoice::RunShell => Self {
                kind,
                primary: "echo ok".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::SwitchTab => Self {
                kind,
                primary: "main".to_owned(),
                ..Self::default()
            },
            ActionKindChoice::SwitchTarget => Self {
                kind,
                primary: "local".to_owned(),
                ..Self::default()
            },
        }
    }

    /// Serialize this [`ActionDraft`] into the exact `openplaten-hub` `ButtonAction` JSON format.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_json(&self) -> Option<Value> {
        let primary = self.primary.trim();
        let secondary = self.secondary.trim();

        match self.kind {
            ActionKindChoice::None => None,
            ActionKindChoice::Media => {
                let cmd = if primary.is_empty() {
                    "play_pause"
                } else {
                    primary
                };
                Some(json!({
                    "action": "agent",
                    "type": "media",
                    "data": cmd
                }))
            }
            ActionKindChoice::VolumeStep => Some(json!({
                "action": "agent",
                "type": "volume_step",
                "data": {
                    "target": build_volume_target_json(secondary),
                    "delta": self.number.clamp(-1000, 1000)
                }
            })),
            ActionKindChoice::VolumeSet => Some(json!({
                "action": "agent",
                "type": "volume_set",
                "data": {
                    "target": build_volume_target_json(secondary),
                    "level_0_to_1000": self.number.clamp(0, 1000)
                }
            })),
            ActionKindChoice::VolumeSlider => Some(json!({
                "action": "volume_slider",
                "target": build_volume_target_json(secondary)
            })),
            ActionKindChoice::NamedHotkey => Some(json!({
                "action": "agent",
                "type": "named_hotkey",
                "data": {
                    "id": if primary.is_empty() { "edit.copy" } else { primary },
                    "press_or_tap": "tap"
                }
            })),
            ActionKindChoice::Hotkey => {
                let mut mods: Vec<String> = Vec::new();
                for m in &self.modifiers {
                    if let Some(cm) = canonicalize_modifier(m) {
                        push_unique_mod(&mut mods, cm);
                    }
                }
                let mut main_key: Option<String> = None;
                for part in primary.split('+').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(cm) = canonicalize_modifier(part) {
                        push_unique_mod(&mut mods, cm);
                    } else if main_key.is_none() {
                        main_key = Some(canonicalize_physical_key(part));
                    }
                }
                let physical_key = main_key.unwrap_or_else(|| "f13".to_owned());
                Some(json!({
                    "action": "agent",
                    "type": "hotkey",
                    "data": {
                        "physical_or_logical": { "physical": physical_key },
                        "mods": mods,
                        "press_or_tap": "tap"
                    }
                }))
            }
            ActionKindChoice::HoldKey => {
                let mut mods: Vec<String> = Vec::new();
                for m in &self.modifiers {
                    if let Some(cm) = canonicalize_modifier(m) {
                        push_unique_mod(&mut mods, cm);
                    }
                }
                let mut keys: Vec<Value> = Vec::new();
                for part in primary.split('+').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(cm) = canonicalize_modifier(part) {
                        push_unique_mod(&mut mods, cm);
                    } else {
                        keys.push(json!({ "physical": canonicalize_physical_key(part) }));
                    }
                }
                if keys.is_empty() {
                    keys.push(json!({ "physical": "f13" }));
                }
                let mut map = serde_json::Map::new();
                map.insert("action".to_owned(), json!("hold_key"));
                map.insert("keys".to_owned(), Value::Array(keys));
                map.insert("mods".to_owned(), json!(mods));
                if let Some(ttl) = self.ttl_ms {
                    map.insert("ttl_ms".to_owned(), json!(ttl));
                }
                Some(Value::Object(map))
            }
            ActionKindChoice::TypeText => Some(json!({
                "action": "agent",
                "type": "type_text",
                "data": { "text": self.primary }
            })),
            ActionKindChoice::LaunchApp => Some(json!({
                "action": "agent",
                "type": "launch_app",
                "data": { "id_or_name": primary }
            })),
            ActionKindChoice::RunProcess => {
                let args: Vec<String> = secondary
                    .split_whitespace()
                    .map(ToOwned::to_owned)
                    .collect();
                Some(json!({
                    "action": "agent",
                    "type": "run_process",
                    "data": {
                        "executable": primary,
                        "args": args
                    }
                }))
            }
            ActionKindChoice::RunShell => Some(json!({
                "action": "agent",
                "type": "run_shell",
                "data": { "command": self.primary }
            })),
            ActionKindChoice::SwitchTab => Some(json!({
                "action": "switch_tab",
                "tab_id": primary
            })),
            ActionKindChoice::CycleTarget => Some(json!({
                "action": "cycle_target"
            })),
            ActionKindChoice::SwitchTarget => Some(json!({
                "action": "switch_target",
                "target_id": primary
            })),
            ActionKindChoice::GetStats => Some(json!({
                "action": "agent",
                "type": "get_stats"
            })),
            ActionKindChoice::ReleaseAll => Some(json!({
                "action": "agent",
                "type": "release_all"
            })),
        }
    }
}

#[allow(clippy::too_many_lines)]
fn parse_agent_action(obj: &serde_json::Map<String, Value>) -> ActionDraft {
    let cmd_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let data = obj.get("data");
    match cmd_type {
        "media" => ActionDraft {
            kind: ActionKindChoice::Media,
            primary: data
                .and_then(Value::as_str)
                .unwrap_or("play_pause")
                .to_owned(),
            ..ActionDraft::default()
        },
        "volume_step" => ActionDraft {
            kind: ActionKindChoice::VolumeStep,
            secondary: extract_volume_target_app(data.and_then(|d| d.get("target"))),
            number: data
                .and_then(|d| d.get("delta"))
                .and_then(Value::as_i64)
                .unwrap_or(50) as i32,
            ..ActionDraft::default()
        },
        "volume_set" => ActionDraft {
            kind: ActionKindChoice::VolumeSet,
            secondary: extract_volume_target_app(data.and_then(|d| d.get("target"))),
            number: data
                .and_then(|d| d.get("level_0_to_1000"))
                .and_then(Value::as_i64)
                .unwrap_or(500) as i32,
            ..ActionDraft::default()
        },
        "named_hotkey" => ActionDraft {
            kind: ActionKindChoice::NamedHotkey,
            primary: data
                .and_then(|d| d.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("edit.copy")
                .to_owned(),
            ..ActionDraft::default()
        },
        "hotkey" => {
            let mut modifiers = Vec::new();
            if let Some(arr) = data.and_then(|d| d.get("mods")).and_then(Value::as_array) {
                for m in arr.iter().filter_map(Value::as_str) {
                    if let Some(cm) = canonicalize_modifier(m) {
                        push_unique_mod(&mut modifiers, cm);
                    }
                }
            }
            let primary = data
                .and_then(|d| d.get("physical_or_logical"))
                .and_then(extract_keycode_str)
                .unwrap_or_else(|| "f13".to_owned());
            ActionDraft {
                kind: ActionKindChoice::Hotkey,
                primary,
                modifiers,
                ..ActionDraft::default()
            }
        }
        "type_text" => ActionDraft {
            kind: ActionKindChoice::TypeText,
            primary: data
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ..ActionDraft::default()
        },
        "launch_app" => ActionDraft {
            kind: ActionKindChoice::LaunchApp,
            primary: data
                .and_then(|d| d.get("id_or_name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ..ActionDraft::default()
        },
        "run_process" => {
            let args = data
                .and_then(|d| d.get("args"))
                .and_then(Value::as_array)
                .map_or_default(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                });
            ActionDraft {
                kind: ActionKindChoice::RunProcess,
                primary: data
                    .and_then(|d| d.get("executable"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                secondary: args,
                ..ActionDraft::default()
            }
        }
        "run_shell" => ActionDraft {
            kind: ActionKindChoice::RunShell,
            primary: data
                .and_then(|d| d.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ..ActionDraft::default()
        },
        "get_stats" => ActionDraft {
            kind: ActionKindChoice::GetStats,
            ..ActionDraft::default()
        },
        "release_all" => ActionDraft {
            kind: ActionKindChoice::ReleaseAll,
            ..ActionDraft::default()
        },
        _ => ActionDraft::default(),
    }
}

fn extract_volume_target_app(val: Option<&Value>) -> String {
    match val {
        Some(Value::Object(map)) => map
            .get("app")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

fn build_volume_target_json(app: &str) -> Value {
    if app.is_empty() || app.eq_ignore_ascii_case("master") {
        json!("master")
    } else {
        json!({ "app": app })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_draft_roundtrips_all_supported_variants() {
        for &kind in &ActionKindChoice::ALL {
            let draft = ActionDraft::default_for_kind(kind);
            let encoded = draft.to_json();
            if kind == ActionKindChoice::None {
                assert!(encoded.is_none());
                continue;
            }
            let val = encoded.expect("non-empty json");
            let reparsed = ActionDraft::from_json(Some(&val));
            assert_eq!(reparsed.kind, kind, "kind mismatch for {kind:?}: {val}");
            assert_eq!(reparsed.to_json(), Some(val));
        }

        // Verify app-specific volume target roundtrip
        let app_vol = ActionDraft {
            kind: ActionKindChoice::VolumeSet,
            secondary: "spotify".to_owned(),
            number: 750,
            ..ActionDraft::default()
        };
        let encoded = app_vol.to_json().expect("json");
        assert_eq!(encoded["data"]["target"], json!({ "app": "spotify" }));
        assert_eq!(ActionDraft::from_json(Some(&encoded)).secondary, "spotify");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn action_draft_exact_openplaten_hub_and_agent_wire_shapes() {
        // 1. Hotkey: physical_or_logical + mods + press_or_tap = "tap", ANSI letter/digit mapping
        let hk_letter = ActionDraft {
            kind: ActionKindChoice::Hotkey,
            primary: "c".to_owned(),
            modifiers: vec!["ctrl".to_owned(), "shift".to_owned()],
            ..ActionDraft::default()
        };
        assert_eq!(
            hk_letter.to_json().expect("hotkey json"),
            json!({
                "action": "agent",
                "type": "hotkey",
                "data": {
                    "physical_or_logical": { "physical": "key_c" },
                    "mods": ["ctrl", "shift"],
                    "press_or_tap": "tap"
                }
            })
        );
        let hk_digit = ActionDraft {
            kind: ActionKindChoice::Hotkey,
            primary: "alt+5".to_owned(),
            ..ActionDraft::default()
        };
        assert_eq!(
            hk_digit.to_json().expect("hotkey digit json"),
            json!({
                "action": "agent",
                "type": "hotkey",
                "data": {
                    "physical_or_logical": { "physical": "digit5" },
                    "mods": ["alt"],
                    "press_or_tap": "tap"
                }
            })
        );

        // 2. NamedHotkey: always emits "tap"
        let nhk = ActionDraft::default_for_kind(ActionKindChoice::NamedHotkey);
        assert_eq!(
            nhk.to_json().expect("named_hotkey"),
            json!({
                "action": "agent",
                "type": "named_hotkey",
                "data": {
                    "id": "edit.copy",
                    "press_or_tap": "tap"
                }
            })
        );

        // 3. RunProcess: uses "executable" (NOT "program")
        let proc_act = ActionDraft {
            kind: ActionKindChoice::RunProcess,
            primary: "code.exe".to_owned(),
            secondary: "--reuse-window .".to_owned(),
            ..ActionDraft::default()
        };
        let proc_json = proc_act.to_json().expect("run_process");
        assert_eq!(
            proc_json,
            json!({
                "action": "agent",
                "type": "run_process",
                "data": {
                    "executable": "code.exe",
                    "args": ["--reuse-window", "."]
                }
            })
        );
        let reparsed_proc = ActionDraft::from_json(Some(&proc_json));
        assert_eq!(reparsed_proc.primary, "code.exe");
        assert_eq!(reparsed_proc.secondary, "--reuse-window .");

        // 4. Media: ONLY the 7 valid MediaCmd variants
        let media_keys: Vec<&str> = MEDIA_COMMANDS.iter().map(|&(k, _)| k).collect();
        assert_eq!(
            media_keys,
            vec![
                "play_pause",
                "play",
                "pause",
                "stop",
                "next",
                "previous",
                "mute_toggle"
            ]
        );
        for &(cmd, _) in &MEDIA_COMMANDS {
            let m = ActionDraft {
                kind: ActionKindChoice::Media,
                primary: cmd.to_owned(),
                ..ActionDraft::default()
            };
            assert_eq!(
                m.to_json().expect("media"),
                json!({ "action": "agent", "type": "media", "data": cmd })
            );
        }

        // 5. HoldKey: splits modifiers into "mods", canonicalizes keys, preserves ttl_ms
        let hold = ActionDraft {
            kind: ActionKindChoice::HoldKey,
            primary: "ctrl+shift+a+9".to_owned(),
            ttl_ms: Some(15_000),
            ..ActionDraft::default()
        };
        let hold_json = hold.to_json().expect("hold_key");
        assert_eq!(
            hold_json,
            json!({
                "action": "hold_key",
                "keys": [{ "physical": "key_a" }, { "physical": "digit9" }],
                "mods": ["ctrl", "shift"],
                "ttl_ms": 15_000
            })
        );
        let reparsed_hold = ActionDraft::from_json(Some(&hold_json));
        assert_eq!(reparsed_hold.kind, ActionKindChoice::HoldKey);
        assert_eq!(reparsed_hold.modifiers, vec!["ctrl", "shift"]);
        assert_eq!(reparsed_hold.primary, "key_a+digit9");
        assert_eq!(reparsed_hold.ttl_ms, Some(15_000));
        assert_eq!(reparsed_hold.to_json(), Some(hold_json));

        // 6. Remaining variants exact wire check
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::VolumeStep).to_json(),
            Some(json!({
                "action": "agent",
                "type": "volume_step",
                "data": { "target": "master", "delta": 50 }
            }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::VolumeSlider).to_json(),
            Some(json!({ "action": "volume_slider", "target": "master" }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::TypeText).to_json(),
            Some(json!({
                "action": "agent",
                "type": "type_text",
                "data": { "text": "Hello" }
            }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::LaunchApp).to_json(),
            Some(json!({
                "action": "agent",
                "type": "launch_app",
                "data": { "id_or_name": "spotify" }
            }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::RunShell).to_json(),
            Some(json!({
                "action": "agent",
                "type": "run_shell",
                "data": { "command": "echo ok" }
            }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::SwitchTab).to_json(),
            Some(json!({ "action": "switch_tab", "tab_id": "main" }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::CycleTarget).to_json(),
            Some(json!({ "action": "cycle_target" }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::SwitchTarget).to_json(),
            Some(json!({ "action": "switch_target", "target_id": "local" }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::GetStats).to_json(),
            Some(json!({ "action": "agent", "type": "get_stats" }))
        );
        assert_eq!(
            ActionDraft::default_for_kind(ActionKindChoice::ReleaseAll).to_json(),
            Some(json!({ "action": "agent", "type": "release_all" }))
        );
    }

    #[test]
    fn every_action_kind_has_nonempty_plain_english_description() {
        assert_eq!(ActionKindChoice::ALL.len(), 17);
        for &kind in &ActionKindChoice::ALL {
            let desc = kind.description().trim();
            assert!(
                !desc.is_empty(),
                "description for {kind:?} must not be empty"
            );
            assert!(
                desc.len() >= 20,
                "description for {kind:?} should be a full plain-English sentence, got `{desc}`"
            );
        }
        assert!(
            ActionKindChoice::ReleaseAll
                .description()
                .contains("Emergency key-release")
        );
    }
}
