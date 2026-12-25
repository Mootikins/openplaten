//! Operate-mode design tokens, `gpui-component` theme integration, hex color utilities,
//! and 1-click Scene Theme Presets (`Slate Dark`, `Nord`, `Catppuccin`, `Graphite Amber`, `Crisp Light`).

use gpui::{App, rgb};
use gpui_component::theme::{Theme, ThemeMode};

use crate::hub_client::{CompositeNodeKind, MAX_RGB_COLOR, SceneDocument, WidgetKind};

// --- Impeccable Operate-Mode Neutral Surface Hierarchy ---

/// Deepest canvas backdrop (void behind the hardware bezel & studio stage).
pub const BG_VOID: u32 = 0x09_0D_13;

/// Primary structural chrome (top header bar, left/right sidebars, bottom telemetry dock).
pub const BG_SURFACE: u32 = 0x10_16_1F;

/// Elevated interactive controls (buttons, pills, list items, active cards).
pub const BG_ELEVATED: u32 = 0x16_1F_2C;

/// Inset fields & scrollbar tracks.
pub const BG_INSET: u32 = 0x0C_11_18;

/// Subtle 1px structural hairline divider.
pub const BORDER_SUBTLE: u32 = 0x1F_2A_3A;

/// Stronger border for hovered/focused surfaces & hardware bezels.
pub const BORDER_STRONG: u32 = 0x33_44_5C;

/// Primary readable text (`>= 12:1` contrast on `BG_SURFACE`).
pub const TEXT_PRIMARY: u32 = 0xEE_F2_F7;

/// Secondary labels & metadata (`>= 6:1` contrast on `BG_SURFACE`).
pub const TEXT_SECONDARY: u32 = 0x94_A3_B8;

/// Tertiary/muted captions (`>= 4.5:1` contrast on `BG_SURFACE`).
pub const TEXT_MUTED: u32 = 0x73_84_9B;

// --- Restrained Semantic Accents (Primary CTA / Active Selection / Live State ONLY) ---

/// Selection focus ring & live indicators.
pub const ACCENT: u32 = 0x38_BD_F8;

/// Primary CTA fill (Push Scene, Save Template, active nav segment).
pub const ACCENT_CTA: u32 = 0x25_63_EB;

/// Connected / valid drop / action bound.
pub const SEMANTIC_SUCCESS: u32 = 0x22_C5_5E;

/// Dirty unsaved state / warning badge / preview active.
pub const SEMANTIC_WARN: u32 = 0xF5_9E_0B;

/// Destructive action / error / overflow / blocked drop.
pub const SEMANTIC_DANGER: u32 = 0xEF_44_44;

/// Lua-sourced template subtle indicator.
pub const SEMANTIC_LUA: u32 = 0xA8_55_F7;

/// Configure `gpui-component`'s global [`Theme`] to match our dark Operate-mode surface tokens
/// so native `Input`, `Popover`, and `ColorPicker` components integrate seamlessly.
pub fn apply_operate_dark_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        theme.colors.background = rgb(BG_VOID).into();
        theme.colors.foreground = rgb(TEXT_PRIMARY).into();
        theme.colors.secondary = rgb(BG_ELEVATED).into();
        theme.colors.secondary_foreground = rgb(TEXT_PRIMARY).into();
        theme.colors.muted = rgb(BG_SURFACE).into();
        theme.colors.muted_foreground = rgb(TEXT_SECONDARY).into();
        theme.colors.popover = rgb(BG_SURFACE).into();
        theme.colors.popover_foreground = rgb(TEXT_PRIMARY).into();
        theme.colors.border = rgb(BORDER_SUBTLE).into();
        theme.colors.input = rgb(BORDER_STRONG).into();
        theme.colors.ring = rgb(ACCENT).into();
        theme.colors.primary = rgb(ACCENT_CTA).into();
        theme.colors.primary_foreground = rgb(TEXT_PRIMARY).into();
        theme.colors.accent = rgb(BG_ELEVATED).into();
        theme.colors.accent_foreground = rgb(TEXT_PRIMARY).into();
        theme.colors.danger = rgb(SEMANTIC_DANGER).into();
        theme.colors.warning = rgb(SEMANTIC_WARN).into();
        theme.colors.success = rgb(SEMANTIC_SUCCESS).into();
        theme.colors.info = rgb(ACCENT).into();
    });
}

/// Parse a `#RRGGBB` or `RRGGBB` hex string (ignoring leading/trailing whitespace and optional `0x`).
#[must_use]
pub fn parse_hex_rgb(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("0x"))
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().map(|c| c & MAX_RGB_COLOR)
}

/// Format a 24-bit RGB color as uppercase `#RRGGBB`.
#[must_use]
pub fn format_hex_rgb(color: u32) -> String {
    format!("#{:06X}", color & MAX_RGB_COLOR)
}

/// Declarative 1-click Scene Theme Preset applied across Deck cards and composite sub-nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneThemePreset {
    pub id: &'static str,
    pub name: &'static str,
    pub card_bg: u32,
    pub control_bg: u32,
    pub accent_bg: u32,
    pub text_fg: u32,
    pub muted_fg: u32,
    pub border_rgb: u32,
    pub radius_px: u8,
}

/// Five curated 1-click Scene Theme Presets.
pub const SCENE_THEME_PRESETS: [SceneThemePreset; 5] = [
    SceneThemePreset {
        id: "slate_dark",
        name: "Slate Dark",
        card_bg: 0x000F_172A,
        control_bg: 0x001E_293B,
        accent_bg: 0x0025_63EB,
        text_fg: 0x00F8_FAFC,
        muted_fg: 0x0094_A3B8,
        border_rgb: 0x002A_3A54,
        radius_px: 12,
    },
    SceneThemePreset {
        id: "nord",
        name: "Nord",
        card_bg: 0x002E_3440,
        control_bg: 0x003B_4252,
        accent_bg: 0x005E_81AC,
        text_fg: 0x00EC_EFF4,
        muted_fg: 0x00D8_DEE9,
        border_rgb: 0x004C_566A,
        radius_px: 10,
    },
    SceneThemePreset {
        id: "catppuccin",
        name: "Catppuccin",
        card_bg: 0x001E_1E2E,
        control_bg: 0x0031_3244,
        accent_bg: 0x0089_B4FA,
        text_fg: 0x00CD_D6F4,
        muted_fg: 0x00A6_ADC8,
        border_rgb: 0x0045_475A,
        radius_px: 14,
    },
    SceneThemePreset {
        id: "graphite_amber",
        name: "Graphite Amber",
        card_bg: 0x0017_1717,
        control_bg: 0x0026_2626,
        accent_bg: 0x00D9_7706,
        text_fg: 0x00FA_FAFA,
        muted_fg: 0x00A3_A3A3,
        border_rgb: 0x0040_4040,
        radius_px: 8,
    },
    SceneThemePreset {
        id: "crisp_light",
        name: "Crisp Light",
        card_bg: 0x00F8_FAFC,
        control_bg: 0x00E2_E8F0,
        accent_bg: 0x0025_63EB,
        text_fg: 0x000F_172A,
        muted_fg: 0x0047_5569,
        border_rgb: 0x00CB_D5E1,
        radius_px: 12,
    },
];

/// Look up a [`SceneThemePreset`] by canonical ID.
#[must_use]
pub fn find_scene_theme_preset(id: &str) -> Option<&'static SceneThemePreset> {
    SCENE_THEME_PRESETS.iter().find(|p| p.id == id)
}

/// Apply a curated [`SceneThemePreset`] cohesively across `scene`.
pub fn apply_scene_theme_preset(scene: &mut SceneDocument, preset_id: &str) -> bool {
    let Some(preset) = find_scene_theme_preset(preset_id) else {
        return false;
    };
    scene.theme = Some(preset.id.to_owned());
    for tab in &mut scene.tabs {
        for widget in &mut tab.widgets {
            widget.radius_px = Some(preset.radius_px);
            widget.border_px = Some(1);
            widget.border_rgb = Some(preset.border_rgb);
            match widget.kind {
                WidgetKind::Composite | WidgetKind::MediaCard | WidgetKind::Clock => {
                    widget.bg_rgb = Some(preset.card_bg);
                    widget.fg_rgb = Some(preset.text_fg);
                }
                WidgetKind::Slider | WidgetKind::Gauge => {
                    widget.bg_rgb = Some(preset.control_bg);
                    widget.fg_rgb = Some(preset.accent_bg);
                }
                WidgetKind::Button => {
                    widget.bg_rgb = Some(preset.control_bg);
                    widget.fg_rgb = Some(preset.text_fg);
                }
            }
            for node in &mut widget.nodes {
                match node.kind {
                    CompositeNodeKind::Row | CompositeNodeKind::Col => {
                        if node.bg_rgb.is_some() {
                            node.bg_rgb = Some(preset.card_bg);
                        }
                        if node.border_rgb.is_some() {
                            node.border_rgb = Some(preset.border_rgb);
                        }
                    }
                    CompositeNodeKind::Button => {
                        node.bg_rgb = Some(preset.control_bg);
                        node.fg_rgb = Some(preset.text_fg);
                        node.border_rgb = Some(preset.border_rgb);
                        node.radius_px = Some(preset.radius_px.min(10));
                    }
                    CompositeNodeKind::Slider | CompositeNodeKind::Bar => {
                        node.bg_rgb = Some(preset.control_bg);
                        node.fg_rgb = Some(preset.accent_bg);
                    }
                    CompositeNodeKind::Label => {
                        node.fg_rgb = Some(if node.font_size.unwrap_or(16) >= 18 {
                            preset.text_fg
                        } else {
                            preset.muted_fg
                        });
                    }
                    CompositeNodeKind::Image => {
                        node.bg_rgb = Some(preset.control_bg);
                        node.fg_rgb = Some(preset.text_fg);
                    }
                    CompositeNodeKind::Spacer => {}
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::hub_client::{CompositeNode, TabDef, TabScope, WidgetDef};

    #[test]
    fn hex_rgb_parsing_and_formatting_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_hex_rgb("#38bdf8"), Some(0x0038_BDF8));
        assert_eq!(parse_hex_rgb("2563EB"), Some(0x0025_63EB));
        assert_eq!(parse_hex_rgb(" 0x0F172A "), Some(0x000F_172A));
        assert_eq!(parse_hex_rgb("#fff"), None);
        assert_eq!(parse_hex_rgb("#12345G"), None);
        assert_eq!(parse_hex_rgb(""), None);
        assert_eq!(format_hex_rgb(0x0038_BDF8), "#38BDF8");
    }

    #[test]
    fn apply_scene_theme_preset_updates_scene_theme_and_widgets() {
        let mut scene = SceneDocument {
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
                widgets: vec![WidgetDef {
                    id: "btn_1".to_owned(),
                    kind: WidgetKind::Button,
                    label: "Go".to_owned(),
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
                    bind: None,
                    radius_px: None,
                    border_px: None,
                    border_rgb: None,
                    nodes: vec![CompositeNode::new(CompositeNodeKind::Button, Some(0))],
                    template_id: None,
                    template_revision: None,
                    template_node_ids: BTreeMap::new(),
                    extra: BTreeMap::new(),
                }],
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
        };

        assert!(apply_scene_theme_preset(&mut scene, "nord"));
        assert_eq!(scene.theme.as_deref(), Some("nord"));
        assert_eq!(scene.tabs[0].widgets[0].bg_rgb, Some(0x003B_4252));
        assert_eq!(scene.tabs[0].widgets[0].border_rgb, Some(0x004C_566A));
        assert_eq!(scene.tabs[0].widgets[0].radius_px, Some(10));
        assert!(!apply_scene_theme_preset(&mut scene, "unknown_theme"));
    }
}
