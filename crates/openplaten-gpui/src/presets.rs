//! Ready-to-use, searchable Action Presets for the Deck Console Left Library (T1-1).
//!
//! Each preset drops a completely pre-wired [`WidgetDef`] (icon, active state, colors, span,
//! live data binding, and `openplaten-hub` `ButtonAction` JSON) in a single drag or click.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::deck_ops::{MAX_GRID_COLS, MAX_GRID_ROWS, MAX_WIDGETS_PER_TAB, collect_all_scene_ids};
use crate::hub_client::{
    IconSpec, MAX_WIDGET_ID_LEN, SceneDocument, TabDef, WidgetDef, WidgetKind,
};
use crate::studio::is_grid_rect_open;

/// Clean 4-category grouping for ready-to-use Deck Action Presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresetCategory {
    MediaAudio,
    Shortcuts,
    SystemLive,
    NavSafety,
}

impl PresetCategory {
    /// All preset categories in display order.
    pub const ALL: [Self; 4] = [
        Self::MediaAudio,
        Self::Shortcuts,
        Self::SystemLive,
        Self::NavSafety,
    ];

    /// Human-readable category heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MediaAudio => "Media & Audio",
            Self::Shortcuts => "Shortcuts & Editing",
            Self::SystemLive => "System & Live",
            Self::NavSafety => "Navigation & Safety",
        }
    }
}

/// Pre-wired, ready-to-drop Deck tile template.
pub struct ActionPreset {
    pub id: &'static str,
    pub category: PresetCategory,
    pub label: &'static str,
    pub sublabel: Option<&'static str>,
    pub keywords: &'static [&'static str],
    pub kind: WidgetKind,
    pub col_span: u8,
    pub row_span: u8,
    pub icon: &'static str,
    pub bg_rgb: u32,
    pub fg_rgb: u32,
    pub active_icon: Option<&'static str>,
    pub active_label: Option<&'static str>,
    pub active_bg_rgb: Option<u32>,
    pub bind: Option<&'static str>,
    pub action: Option<fn() -> Value>,
    pub auto_open_action: bool,
}

/// Typed drag payload for dragging an [`ActionPreset`] from the sidebar onto a Deck Canvas cell.
#[derive(Debug, Clone, Copy)]
pub struct PresetToDeckDrag {
    pub preset_id: &'static str,
    pub label: &'static str,
    pub col_span: u8,
    pub row_span: u8,
    pub accent_rgb: u32,
}

/// Typed drag payload for dragging a blank basic shape onto a Deck Canvas cell.
#[derive(Debug, Clone, Copy)]
pub struct BasicWidgetToDeckDrag {
    pub kind: WidgetKind,
    pub label: &'static str,
    pub col_span: u8,
    pub row_span: u8,
}

// --- Action JSON constructors (`fn() -> Value` so `ACTION_PRESETS` stays a static slice) ---

fn act_play_pause() -> Value {
    json!({ "action": "agent", "type": "media", "data": "play_pause" })
}
fn act_next() -> Value {
    json!({ "action": "agent", "type": "media", "data": "next" })
}
fn act_prev() -> Value {
    json!({ "action": "agent", "type": "media", "data": "previous" })
}
fn act_mute() -> Value {
    json!({ "action": "agent", "type": "media", "data": "mute_toggle" })
}
fn act_vol_up() -> Value {
    json!({ "action": "agent", "type": "volume_step", "data": { "target": "master", "delta": 50 } })
}
fn act_vol_down() -> Value {
    json!({ "action": "agent", "type": "volume_step", "data": { "target": "master", "delta": -50 } })
}
fn act_vol_50() -> Value {
    json!({ "action": "agent", "type": "volume_set", "data": { "target": "master", "level_0_to_1000": 500 } })
}
fn act_vol_slider() -> Value {
    json!({ "action": "volume_slider", "target": "master" })
}
fn act_copy() -> Value {
    json!({ "action": "agent", "type": "named_hotkey", "data": { "id": "edit.copy", "press_or_tap": "tap" } })
}
fn act_paste() -> Value {
    json!({ "action": "agent", "type": "named_hotkey", "data": { "id": "edit.paste", "press_or_tap": "tap" } })
}
fn act_undo() -> Value {
    json!({ "action": "agent", "type": "named_hotkey", "data": { "id": "edit.undo", "press_or_tap": "tap" } })
}
fn act_lock() -> Value {
    json!({ "action": "agent", "type": "named_hotkey", "data": { "id": "system.lock", "press_or_tap": "tap" } })
}
fn act_screenshot() -> Value {
    json!({ "action": "agent", "type": "named_hotkey", "data": { "id": "system.screenshot", "press_or_tap": "tap" } })
}
fn act_ptt_hold() -> Value {
    json!({
        "action": "hold_key",
        "keys": [{ "physical": "f13" }],
        "mods": ["shift"]
    })
}
fn act_get_stats() -> Value {
    json!({ "action": "agent", "type": "get_stats" })
}
fn act_cycle_target() -> Value {
    json!({ "action": "cycle_target" })
}
fn act_switch_tab() -> Value {
    json!({ "action": "switch_tab", "tab_id": "main" })
}
fn act_release_all() -> Value {
    json!({ "action": "agent", "type": "release_all" })
}

/// Complete catalog of 22 pre-wired Deck Action Presets across 4 categories.
pub const ACTION_PRESETS: &[ActionPreset] = &[
    // --- Media & Audio (8) ---
    ActionPreset {
        id: "media_play_pause",
        category: PresetCategory::MediaAudio,
        label: "Play / Pause",
        sublabel: None,
        keywords: &["music", "spotify", "pause", "resume", "toggle", "media"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "play",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: Some("pause"),
        active_label: Some("Playing"),
        active_bg_rgb: Some(0x0025_63EB),
        bind: Some("media.is_playing"),
        action: Some(act_play_pause),
        auto_open_action: false,
    },
    ActionPreset {
        id: "media_next",
        category: PresetCategory::MediaAudio,
        label: "Next Track",
        sublabel: None,
        keywords: &["skip", "forward", "song", "music", "media"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "skip-forward",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_next),
        auto_open_action: false,
    },
    ActionPreset {
        id: "media_prev",
        category: PresetCategory::MediaAudio,
        label: "Previous Track",
        sublabel: None,
        keywords: &["back", "skip", "song", "music", "media"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "skip-back",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_prev),
        auto_open_action: false,
    },
    ActionPreset {
        id: "audio_mute",
        category: PresetCategory::MediaAudio,
        label: "Mute Audio",
        sublabel: None,
        keywords: &["silent", "sound", "speaker", "volume", "audio", "mute"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "volume-2",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: Some("volume-x"),
        active_label: Some("Muted"),
        active_bg_rgb: Some(0x0099_1B1B),
        bind: Some("audio.muted"),
        action: Some(act_mute),
        auto_open_action: false,
    },
    ActionPreset {
        id: "audio_vol_up",
        category: PresetCategory::MediaAudio,
        label: "Vol +5%",
        sublabel: None,
        keywords: &["volume", "louder", "up", "sound", "audio", "speaker"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "volume-2",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_vol_up),
        auto_open_action: false,
    },
    ActionPreset {
        id: "audio_vol_down",
        category: PresetCategory::MediaAudio,
        label: "Vol -5%",
        sublabel: None,
        keywords: &["volume", "quieter", "down", "sound", "audio", "speaker"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "volume-1",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_vol_down),
        auto_open_action: false,
    },
    ActionPreset {
        id: "audio_vol_50",
        category: PresetCategory::MediaAudio,
        label: "Volume 50%",
        sublabel: None,
        keywords: &["volume", "half", "preset", "sound", "audio", "50"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "volume-1",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_vol_50),
        auto_open_action: false,
    },
    ActionPreset {
        id: "audio_master_slider",
        category: PresetCategory::MediaAudio,
        label: "Master Slider",
        sublabel: Some("50%"),
        keywords: &["volume", "fader", "mixer", "sound", "audio", "slider"],
        kind: WidgetKind::Slider,
        col_span: 1,
        row_span: 3,
        icon: "sliders-horizontal",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: Some("audio.volume_level"),
        action: Some(act_vol_slider),
        auto_open_action: false,
    },
    // --- Shortcuts & Editing (6) ---
    ActionPreset {
        id: "key_copy",
        category: PresetCategory::Shortcuts,
        label: "Copy",
        sublabel: Some("Ctrl+C"),
        keywords: &["hotkey", "shortcut", "clipboard", "edit", "ctrl+c"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "copy",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_copy),
        auto_open_action: false,
    },
    ActionPreset {
        id: "key_paste",
        category: PresetCategory::Shortcuts,
        label: "Paste",
        sublabel: Some("Ctrl+V"),
        keywords: &["hotkey", "shortcut", "clipboard", "edit", "ctrl+v"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "clipboard",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_paste),
        auto_open_action: false,
    },
    ActionPreset {
        id: "key_undo",
        category: PresetCategory::Shortcuts,
        label: "Undo",
        sublabel: Some("Ctrl+Z"),
        keywords: &["hotkey", "shortcut", "revert", "edit", "ctrl+z"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "undo-2",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_undo),
        auto_open_action: false,
    },
    ActionPreset {
        id: "sys_lock",
        category: PresetCategory::Shortcuts,
        label: "Lock Screen",
        sublabel: None,
        keywords: &["security", "sleep", "away", "pc", "windows", "mac"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "lock",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F5_9E0B,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_lock),
        auto_open_action: false,
    },
    ActionPreset {
        id: "sys_screenshot",
        category: PresetCategory::Shortcuts,
        label: "Screenshot",
        sublabel: None,
        keywords: &["capture", "snip", "screen", "camera", "image"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "camera",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_screenshot),
        auto_open_action: false,
    },
    ActionPreset {
        id: "ptt_hold",
        category: PresetCategory::Shortcuts,
        label: "Push-to-Talk",
        sublabel: Some("Shift+F13"),
        keywords: &["ptt", "mic", "voice", "hold", "discord", "talk"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "mic",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x0022_C55E,
        active_icon: Some("mic"),
        active_label: Some("Talking"),
        active_bg_rgb: Some(0x0005_9669),
        bind: None,
        action: Some(act_ptt_hold),
        auto_open_action: false,
    },
    // --- System & Live (5) ---
    ActionPreset {
        id: "sys_clock",
        category: PresetCategory::SystemLive,
        label: "Live Clock",
        sublabel: Some("12:00"),
        keywords: &["time", "watch", "rtc", "date", "clock"],
        kind: WidgetKind::Clock,
        col_span: 2,
        row_span: 1,
        icon: "clock",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: Some("clock.time"),
        action: None,
        auto_open_action: false,
    },
    ActionPreset {
        id: "sys_cpu",
        category: PresetCategory::SystemLive,
        label: "CPU Usage",
        sublabel: Some("24%"),
        keywords: &["processor", "telemetry", "monitor", "gauge", "stats"],
        kind: WidgetKind::Gauge,
        col_span: 2,
        row_span: 1,
        icon: "cpu",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x0022_C55E,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: Some("sys.cpu_pct"),
        action: None,
        auto_open_action: false,
    },
    ActionPreset {
        id: "sys_ram",
        category: PresetCategory::SystemLive,
        label: "RAM Usage",
        sublabel: Some("58%"),
        keywords: &["memory", "telemetry", "monitor", "gauge", "stats"],
        kind: WidgetKind::Gauge,
        col_span: 2,
        row_span: 1,
        icon: "memory-stick",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x00A8_55F7,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: Some("sys.ram_pct"),
        action: None,
        auto_open_action: false,
    },
    ActionPreset {
        id: "host_active",
        category: PresetCategory::SystemLive,
        label: "Active PC",
        sublabel: None,
        keywords: &["target", "computer", "host", "laptop", "pc"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "laptop",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: Some("host.active_target"),
        action: Some(act_cycle_target),
        auto_open_action: false,
    },
    ActionPreset {
        id: "host_stats_toast",
        category: PresetCategory::SystemLive,
        label: "Host Stats Toast",
        sublabel: None,
        keywords: &["refresh", "telemetry", "cpu", "ram", "stats", "info"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "activity",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_get_stats),
        auto_open_action: false,
    },
    // --- Navigation & Safety (3) ---
    ActionPreset {
        id: "nav_switch_pc",
        category: PresetCategory::NavSafety,
        label: "Switch PC",
        sublabel: None,
        keywords: &["cycle", "target", "computer", "host", "multi-pc"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "arrow-left-right",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x0038_BDF8,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_cycle_target),
        auto_open_action: false,
    },
    ActionPreset {
        id: "nav_jump_tab",
        category: PresetCategory::NavSafety,
        label: "Jump to Tab",
        sublabel: None,
        keywords: &["page", "switch", "folder", "layer", "navigate", "tab"],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "layers",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_switch_tab),
        auto_open_action: true,
    },
    ActionPreset {
        id: "safety_release_all",
        category: PresetCategory::NavSafety,
        label: "Panic Release Keys",
        sublabel: None,
        keywords: &[
            "emergency",
            "stuck",
            "panic",
            "release",
            "keyboard",
            "safety",
        ],
        kind: WidgetKind::Button,
        col_span: 1,
        row_span: 1,
        icon: "shield-alert",
        bg_rgb: 0x0099_1B1B,
        fg_rgb: 0x00FE_F2F2,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        bind: None,
        action: Some(act_release_all),
        auto_open_action: false,
    },
];

/// Look up an [`ActionPreset`] by its unique ID.
#[must_use]
pub fn find_preset(id: &str) -> Option<&'static ActionPreset> {
    ACTION_PRESETS.iter().find(|p| p.id == id)
}

/// Filter presets by case-insensitive substring query against label, id, category, and keywords.
#[must_use]
pub fn filter_presets(query: &str, category: Option<PresetCategory>) -> Vec<&'static ActionPreset> {
    let q = query.trim().to_ascii_lowercase();
    ACTION_PRESETS
        .iter()
        .filter(|p| {
            if let Some(cat) = category
                && p.category != cat
            {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            p.label.to_ascii_lowercase().contains(&q)
                || p.id.to_ascii_lowercase().contains(&q)
                || p.category.label().to_ascii_lowercase().contains(&q)
                || p.keywords
                    .iter()
                    .any(|k| k.to_ascii_lowercase().contains(&q))
        })
        .collect()
}

/// Deduplicated list of all Lucide icon names referenced by [`ACTION_PRESETS`] (for prefetching).
#[must_use]
pub fn collect_preset_icon_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |name: &str| {
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    };
    for p in ACTION_PRESETS {
        push_unique(p.icon);
        if let Some(ai) = p.active_icon {
            push_unique(ai);
        }
    }
    out
}

fn find_open_slot_for_preset(tab: &TabDef, col_span: u8, row_span: u8) -> Option<(u8, u8)> {
    let cols = tab.cols.clamp(1, MAX_GRID_COLS);
    let rows = tab.rows.clamp(1, MAX_GRID_ROWS);
    let cs = col_span.clamp(1, cols);
    let rs = row_span.clamp(1, rows);
    for r in 0..=rows.saturating_sub(rs) {
        for c in 0..=cols.saturating_sub(cs) {
            if is_grid_rect_open(tab, None, c, r, cs, rs) {
                return Some((c, r));
            }
        }
    }
    None
}

fn next_preset_widget_id(preset_id: &str, scene: &SceneDocument) -> String {
    let used = collect_all_scene_ids(scene);
    let max_prefix = MAX_WIDGET_ID_LEN.saturating_sub(6);
    let prefix = if preset_id.len() > max_prefix {
        &preset_id[..max_prefix]
    } else {
        preset_id
    };
    for n in 1..=9999usize {
        let cand = format!("{prefix}_{n}");
        if cand.len() <= MAX_WIDGET_ID_LEN && !used.contains(&cand) {
            return cand;
        }
    }
    format!("{prefix}_x")
}

/// Place `preset` into the first free grid rect on `tab_id` (falling back to `1×1` if its preferred
/// multi-cell span does not fit).
pub fn instantiate_preset_auto(
    scene: &mut SceneDocument,
    tab_id: &str,
    preset: &ActionPreset,
) -> Result<String, &'static str> {
    instantiate_preset_impl(scene, tab_id, preset, None)
}

/// Place `preset` directly at `(col, row)` on `tab_id` (falling back to `1×1` if the preferred
/// span doesn't fit at that cell).
pub fn instantiate_preset_at_cell(
    scene: &mut SceneDocument,
    tab_id: &str,
    preset: &ActionPreset,
    col: u8,
    row: u8,
) -> Result<String, &'static str> {
    instantiate_preset_impl(scene, tab_id, preset, Some((col, row)))
}

fn instantiate_preset_impl(
    scene: &mut SceneDocument,
    tab_id: &str,
    preset: &ActionPreset,
    explicit_cell: Option<(u8, u8)>,
) -> Result<String, &'static str> {
    let tab_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("active tab not found")?;
    if scene.tabs[tab_idx].widgets.len() >= MAX_WIDGETS_PER_TAB {
        return Err("tab has reached the 24-widget protocol limit");
    }

    let tab_ref = &scene.tabs[tab_idx];
    let eff_c = preset.col_span.clamp(1, tab_ref.cols.max(1));
    let eff_r = preset.row_span.clamp(1, tab_ref.rows.max(1));

    let (col, row, col_span, row_span) = if let Some((ec, er)) = explicit_cell {
        if is_grid_rect_open(tab_ref, None, ec, er, eff_c, eff_r) {
            (ec, er, eff_c, eff_r)
        } else if is_grid_rect_open(tab_ref, None, ec, er, 1, 1) {
            (ec, er, 1, 1)
        } else {
            return Err("that cell is already occupied");
        }
    } else if let Some((c, r)) = find_open_slot_for_preset(tab_ref, eff_c, eff_r) {
        (c, r, eff_c, eff_r)
    } else if let Some((c, r)) = find_open_slot_for_preset(tab_ref, 1, 1) {
        (c, r, 1, 1)
    } else {
        return Err("no open cell available on this tab — expand the grid or remove a widget");
    };

    let (min_v, max_v, val) = match preset.kind {
        WidgetKind::Slider => (Some(0), Some(1000), Some(500)),
        WidgetKind::Gauge => (Some(0), Some(1000), Some(250)),
        _ => (None, None, None),
    };

    let id = next_preset_widget_id(preset.id, scene);
    scene.tabs[tab_idx].widgets.push(WidgetDef {
        id: id.clone(),
        kind: preset.kind,
        label: preset.label.to_owned(),
        sublabel: preset.sublabel.map(ToOwned::to_owned),
        row,
        col,
        row_span,
        col_span,
        bg_rgb: Some(preset.bg_rgb),
        fg_rgb: Some(preset.fg_rgb),
        min_value: min_v,
        max_value: max_v,
        value: val,
        long_press_ms: None,
        img_hash16: None,
        icon: Some(IconSpec::named(preset.icon)),
        active_icon: preset.active_icon.map(IconSpec::named),
        active_label: preset.active_label.map(ToOwned::to_owned),
        active_bg_rgb: preset.active_bg_rgb,
        active_fg_rgb: None,
        bind: preset.bind.map(ToOwned::to_owned),
        radius_px: None,
        border_px: None,
        border_rgb: None,
        nodes: Vec::new(),
        template_id: None,
        template_revision: None,
        template_node_ids: BTreeMap::new(),
        extra: BTreeMap::new(),
    });

    if let Some(make_action) = preset.action {
        let mut act = make_action();
        // Keep jump-to-tab pointing at the real active tab if valid
        if preset.id == "nav_jump_tab"
            && let Some(obj) = act.as_object_mut()
        {
            obj.insert("tab_id".to_owned(), json!(tab_id));
        }
        scene.actions.insert(id.clone(), act);
    }

    Ok(id)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::action_builder::ActionDraft;
    use crate::bindings::DATA_BINDINGS;
    use crate::hub_client::TabScope;

    fn test_scene() -> SceneDocument {
        SceneDocument {
            revision: 1,
            name: "Deck".to_owned(),
            screen_w: 1024,
            screen_h: 600,
            long_press_ms: 500,
            active_tab: "main".to_owned(),
            theme: None,
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                target_id: None,
                cols: 5,
                rows: 4,
                widgets: Vec::new(),
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn presets_have_unique_ids_valid_actions_and_canonical_bindings() {
        assert!(ACTION_PRESETS.len() >= 20);
        let mut ids = HashSet::new();
        let valid_binds: HashSet<&str> = DATA_BINDINGS.iter().map(|b| b.key).collect();

        for p in ACTION_PRESETS {
            assert!(ids.insert(p.id), "duplicate preset id `{}`", p.id);
            assert_ne!(p.label.trim(), "");
            assert_ne!(p.icon.trim(), "");
            if let Some(bind) = p.bind {
                assert!(
                    valid_binds.contains(bind),
                    "preset `{}` references unknown binding `{bind}`",
                    p.id
                );
            }
            if let Some(make_action) = p.action {
                let raw = make_action();
                let draft = ActionDraft::from_json(Some(&raw));
                assert_ne!(
                    draft.kind,
                    crate::action_builder::ActionKindChoice::None,
                    "preset `{}` action failed to parse: {raw}",
                    p.id
                );
            }
        }

        // All 4 categories are represented
        for cat in PresetCategory::ALL {
            assert!(
                ACTION_PRESETS.iter().any(|p| p.category == cat),
                "category {cat:?} has no presets"
            );
        }
    }

    #[test]
    fn filter_presets_matches_keywords_labels_and_categories() {
        let mute = filter_presets("mute", None);
        assert!(mute.iter().any(|p| p.id == "audio_mute"));

        let spotify = filter_presets("spotify", None);
        assert!(spotify.iter().any(|p| p.id == "media_play_pause"));

        let media_only = filter_presets("", Some(PresetCategory::MediaAudio));
        assert_eq!(media_only.len(), 8);
        assert!(
            media_only
                .iter()
                .all(|p| p.category == PresetCategory::MediaAudio)
        );
    }

    #[test]
    fn instantiate_preset_populates_widget_active_state_and_action() {
        let mut scene = test_scene();
        let play = find_preset("media_play_pause").expect("play preset");
        let wid = instantiate_preset_at_cell(&mut scene, "main", play, 2, 1).expect("place play");

        let w = scene.tabs[0]
            .widgets
            .iter()
            .find(|w| w.id == wid)
            .expect("find widget");
        assert_eq!((w.col, w.row), (2, 1));
        assert_eq!(w.icon.as_ref().map(|i| i.name.as_str()), Some("play"));
        assert_eq!(
            w.active_icon.as_ref().map(|i| i.name.as_str()),
            Some("pause")
        );
        assert_eq!(w.bind.as_deref(), Some("media.is_playing"));
        assert_eq!(
            scene.actions.get(&wid),
            Some(&json!({ "action": "agent", "type": "media", "data": "play_pause" }))
        );

        // Placing another preset into the occupied cell errors cleanly
        let mute = find_preset("audio_mute").expect("mute preset");
        assert!(instantiate_preset_at_cell(&mut scene, "main", mute, 2, 1).is_err());

        // Auto-place finds first open slot and wires active_bg_rgb
        let m_wid = instantiate_preset_auto(&mut scene, "main", mute).expect("auto place mute");
        let mw = scene.tabs[0]
            .widgets
            .iter()
            .find(|w| w.id == m_wid)
            .expect("find mute");
        assert_eq!((mw.col, mw.row), (0, 0));
        assert_eq!(mw.active_bg_rgb, Some(0x0099_1B1B));
        assert!(scene.actions.contains_key(&m_wid));
    }

    #[test]
    fn master_slider_and_clock_presets_use_expected_spans() {
        let mut scene = test_scene();
        let slider = find_preset("audio_master_slider").expect("slider");
        let sid = instantiate_preset_auto(&mut scene, "main", slider).expect("place slider");
        let sw = scene.tabs[0]
            .widgets
            .iter()
            .find(|w| w.id == sid)
            .expect("find slider");
        assert_eq!((sw.col_span, sw.row_span), (1, 3));
        assert_eq!(sw.kind, WidgetKind::Slider);
        assert_eq!(sw.min_value, Some(0));
        assert_eq!(sw.max_value, Some(1000));

        let clock = find_preset("sys_clock").expect("clock");
        let cid = instantiate_preset_auto(&mut scene, "main", clock).expect("place clock");
        let cw = scene.tabs[0]
            .widgets
            .iter()
            .find(|w| w.id == cid)
            .expect("find clock");
        assert_eq!((cw.col_span, cw.row_span), (2, 1));
        assert_eq!(cw.kind, WidgetKind::Clock);
    }
}
