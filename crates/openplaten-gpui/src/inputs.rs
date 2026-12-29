//! Managed `gpui-component` [`InputState`] registry for all text, numeric, hex color,
//! search, and provisioning fields across Deck Console and Meta-Widget Studio.

use gpui::prelude::*;
use gpui::{App, Context, Div, Entity, Focusable as _, FontWeight, Window, div, px, rgb};
use gpui_component::Sizable as _;
use gpui_component::input::{EditorState, Input, InputState};

use crate::action_builder::ActionDraft;
use crate::hub_client::{CompositeNode, MetaWidgetTemplate, TabDef, WidgetDef};
use crate::theme::{TEXT_MUTED, TEXT_SECONDARY, format_hex_rgb};

/// All `gpui-component` [`InputState`] entities owned by `ControlConsole`.
pub struct ConsoleInputs {
    // Deck Widget fields
    pub widget_label: Entity<InputState>,
    pub widget_sublabel: Entity<InputState>,
    pub widget_id: Entity<InputState>,
    pub widget_active_label: Entity<InputState>,
    pub widget_bg_hex: Entity<InputState>,
    pub widget_fg_hex: Entity<InputState>,
    pub widget_border_hex: Entity<InputState>,
    pub widget_bind: Entity<InputState>,

    // Active Tab fields
    pub tab_title: Entity<InputState>,
    pub tab_id: Entity<InputState>,

    // Studio Template metadata
    pub tpl_name: Entity<InputState>,
    pub tpl_id: Entity<InputState>,
    pub tpl_desc: Entity<InputState>,

    // Studio Node fields
    pub node_text: Entity<InputState>,
    pub node_id: Entity<InputState>,
    pub node_active_label: Entity<InputState>,
    pub node_w_px: Entity<InputState>,
    pub node_h_px: Entity<InputState>,
    pub node_gap_px: Entity<InputState>,
    pub node_pad_px: Entity<InputState>,
    pub node_pad_x_px: Entity<InputState>,
    pub node_pad_y_px: Entity<InputState>,
    pub node_grow: Entity<InputState>,
    pub node_radius_px: Entity<InputState>,
    pub node_border_px: Entity<InputState>,
    pub node_min_val: Entity<InputState>,
    pub node_max_val: Entity<InputState>,
    pub node_bg_hex: Entity<InputState>,
    pub node_fg_hex: Entity<InputState>,
    pub node_border_hex: Entity<InputState>,
    pub node_bind: Entity<InputState>,

    // Unified Action Builder fields
    pub action_search: Entity<InputState>,
    pub action_primary: Entity<InputState>,
    pub action_secondary: Entity<InputState>,
    pub action_number: Entity<InputState>,

    // Left Library search (Deck Console)
    pub library_search: Entity<InputState>,

    // Icon Picker search
    pub icon_search: Entity<InputState>,

    // ProvisionNet form
    pub prov_ssid: Entity<InputState>,
    pub prov_pass: Entity<InputState>,
    pub prov_wss_url: Entity<InputState>,

    // Native ESP32-S3 Firmware Flasher modal path input
    pub flash_path: Entity<InputState>,

    // Interactive Studio Lua 5.4 code editor (tree-sitter-lua syntax highlighting + line numbers)
    pub lua_editor: Entity<EditorState>,

    // In-app Modular Lua Script Editor modal (T1-8a)
    pub script_editor: Entity<EditorState>,
    pub script_new_name: Entity<InputState>,

    // In-app Docs Reference modal live search (T1-8b)
    pub docs_search: Entity<InputState>,

    // New layout profile name input (Displays & Profiles view)
    pub profile_name: Entity<InputState>,
}

fn make_input<V: 'static>(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
}

impl ConsoleInputs {
    /// Construct every [`InputState`] entity cleanly on window creation.
    pub fn new<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Self {
        Self {
            widget_label: make_input("Widget label", window, cx),
            widget_sublabel: make_input("Sublabel (optional)", window, cx),
            widget_id: make_input("widget_id", window, cx),
            widget_active_label: make_input("Active label override", window, cx),
            widget_bg_hex: make_input("#1E293B", window, cx),
            widget_fg_hex: make_input("#F8FAFC", window, cx),
            widget_border_hex: make_input("#2A3A54", window, cx),
            widget_bind: make_input("e.g. media.title or lua:key", window, cx),

            tab_title: make_input("Tab title", window, cx),
            tab_id: make_input("tab_id", window, cx),

            tpl_name: make_input("Template name", window, cx),
            tpl_id: make_input("template_id", window, cx),
            tpl_desc: make_input("Short description", window, cx),

            node_text: make_input("Node text", window, cx),
            node_id: make_input("sub_node_id", window, cx),
            node_active_label: make_input("Active text override", window, cx),
            node_w_px: make_input("Auto", window, cx),
            node_h_px: make_input("Auto", window, cx),
            node_gap_px: make_input("0", window, cx),
            node_pad_px: make_input("0", window, cx),
            node_pad_x_px: make_input("Auto", window, cx),
            node_pad_y_px: make_input("Auto", window, cx),
            node_grow: make_input("0", window, cx),
            node_radius_px: make_input("Auto", window, cx),
            node_border_px: make_input("Auto", window, cx),
            node_min_val: make_input("0", window, cx),
            node_max_val: make_input("1000", window, cx),
            node_bg_hex: make_input("#1E293B", window, cx),
            node_fg_hex: make_input("#F8FAFC", window, cx),
            node_border_hex: make_input("#2A3A54", window, cx),
            node_bind: make_input("e.g. sys.cpu_pct or lua:key", window, cx),

            action_search: make_input("Search actions...", window, cx),
            action_primary: make_input("Value / key / command", window, cx),
            action_secondary: make_input("Args or app target (optional)", window, cx),
            action_number: make_input("5", window, cx),

            library_search: make_input("Search actions, cards, saved...", window, cx),

            icon_search: make_input("Search Lucide icons by name or tag...", window, cx),

            prov_ssid: make_input("2.4 GHz Wi-Fi SSID", window, cx),
            prov_pass: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Wi-Fi password (zeroized on push)")
                    .masked(true)
            }),
            prov_wss_url: make_input("wss://<hub-lan-ip>:4171/ws/deck", window, cx),

            flash_path: make_input(
                "Path to flasher_args.json, build directory, or .bin",
                window,
                cx,
            ),

            lua_editor: cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("lua")
                    .line_number(true)
            }),

            script_editor: cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("lua")
                    .line_number(true)
            }),
            script_new_name: make_input("new_component", window, cx),

            docs_search: make_input("Search docs, endpoints, bindings...", window, cx),

            profile_name: make_input("e.g. 7B Studio", window, cx),
        }
    }

    /// Return `true` if ANY managed `gpui-component` input currently holds keyboard focus.
    /// Used to guard global keyboard shortcuts (`Del`, `Ctrl+Z`, arrows, etc.).
    #[must_use]
    pub fn any_focused(&self, window: &Window, cx: &App) -> bool {
        let all = [
            &self.widget_label,
            &self.widget_sublabel,
            &self.widget_id,
            &self.widget_active_label,
            &self.widget_bg_hex,
            &self.widget_fg_hex,
            &self.widget_border_hex,
            &self.widget_bind,
            &self.tab_title,
            &self.tab_id,
            &self.tpl_name,
            &self.tpl_id,
            &self.tpl_desc,
            &self.node_text,
            &self.node_id,
            &self.node_active_label,
            &self.node_w_px,
            &self.node_h_px,
            &self.node_gap_px,
            &self.node_pad_px,
            &self.node_pad_x_px,
            &self.node_pad_y_px,
            &self.node_grow,
            &self.node_radius_px,
            &self.node_border_px,
            &self.node_min_val,
            &self.node_max_val,
            &self.node_bg_hex,
            &self.node_fg_hex,
            &self.node_border_hex,
            &self.node_bind,
            &self.action_search,
            &self.action_primary,
            &self.action_secondary,
            &self.action_number,
            &self.library_search,
            &self.icon_search,
            &self.prov_ssid,
            &self.prov_pass,
            &self.prov_wss_url,
            &self.flash_path,
            &self.script_new_name,
            &self.docs_search,
            &self.profile_name,
        ];
        all.iter()
            .any(|ent| ent.read(cx).focus_handle(cx).is_focused(window))
            || self.lua_editor.read(cx).focus_handle(cx).is_focused(window)
            || self
                .script_editor
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    /// Replace the modular Lua Script Editor contents unconditionally.
    pub fn set_script_editor_value(&self, content: String, window: &mut Window, cx: &mut App) {
        if self.script_editor.read(cx).value().as_ref() == content.as_str() {
            return;
        }
        self.script_editor.update(cx, |state, cx| {
            state.set_value(content, window, cx);
        });
    }

    /// Sync the Studio Lua 5.4 code editor contents without clobbering active typing unless `force` is set.
    pub fn sync_lua_editor(
        &self,
        lua_code: String,
        force: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focused = self.lua_editor.read(cx).focus_handle(cx).is_focused(window);
        if focused && !force {
            return;
        }
        if self.lua_editor.read(cx).value().as_ref() == lua_code.as_str() {
            return;
        }
        self.lua_editor.update(cx, |state, cx| {
            state.set_value(lua_code, window, cx);
        });
    }

    /// Sync Deck Widget inspector inputs from `widget`.
    pub fn sync_widget(
        &self,
        widget: Option<&WidgetDef>,
        force: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (lbl, sub, id, albl, bg, fg, brd, bind) = widget.map_or_else(
            || {
                (
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                )
            },
            |w| {
                (
                    w.label.clone(),
                    w.sublabel.clone().unwrap_or_default(),
                    w.id.clone(),
                    w.active_label.clone().unwrap_or_default(),
                    w.bg_rgb.map_or_default(format_hex_rgb),
                    w.fg_rgb.map_or_default(format_hex_rgb),
                    w.border_rgb.map_or_default(format_hex_rgb),
                    w.bind.clone().unwrap_or_default(),
                )
            },
        );
        sync_one(&self.widget_label, lbl, force, window, cx);
        sync_one(&self.widget_sublabel, sub, force, window, cx);
        sync_one(&self.widget_id, id, force, window, cx);
        sync_one(&self.widget_active_label, albl, force, window, cx);
        sync_one(&self.widget_bg_hex, bg, force, window, cx);
        sync_one(&self.widget_fg_hex, fg, force, window, cx);
        sync_one(&self.widget_border_hex, brd, force, window, cx);
        sync_one(&self.widget_bind, bind, force, window, cx);
    }

    /// Sync active Tab editor inputs from `tab`.
    pub fn sync_tab(&self, tab: Option<&TabDef>, force: bool, window: &mut Window, cx: &mut App) {
        let (title, id) = tab.map_or_else(
            || (String::new(), String::new()),
            |t| (t.title.clone(), t.id.clone()),
        );
        sync_one(&self.tab_title, title, force, window, cx);
        sync_one(&self.tab_id, id, force, window, cx);
    }

    /// Sync Studio Template metadata inputs from `tpl`.
    pub fn sync_template(
        &self,
        tpl: &MetaWidgetTemplate,
        force: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        sync_one(&self.tpl_name, tpl.name.clone(), force, window, cx);
        sync_one(&self.tpl_id, tpl.id.clone(), force, window, cx);
        sync_one(&self.tpl_desc, tpl.description.clone(), force, window, cx);
    }

    /// Sync Studio Node inspector inputs from `node`.
    #[allow(clippy::too_many_lines)]
    pub fn sync_node(
        &self,
        node: Option<&CompositeNode>,
        force: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(n) = node else {
            for ent in [
                &self.node_text,
                &self.node_id,
                &self.node_active_label,
                &self.node_w_px,
                &self.node_h_px,
                &self.node_gap_px,
                &self.node_pad_px,
                &self.node_pad_x_px,
                &self.node_pad_y_px,
                &self.node_grow,
                &self.node_radius_px,
                &self.node_border_px,
                &self.node_min_val,
                &self.node_max_val,
                &self.node_bg_hex,
                &self.node_fg_hex,
                &self.node_border_hex,
                &self.node_bind,
            ] {
                sync_one(ent, String::new(), force, window, cx);
            }
            return;
        };

        sync_one(
            &self.node_text,
            n.text.clone().unwrap_or_default(),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_id,
            n.id.clone().unwrap_or_default(),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_active_label,
            n.active_label.clone().unwrap_or_default(),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_w_px,
            n.w_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_h_px,
            n.h_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_gap_px,
            n.gap_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_pad_px,
            n.pad_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_pad_x_px,
            n.pad_x_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_pad_y_px,
            n.pad_y_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_grow,
            n.grow.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_radius_px,
            n.radius_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_border_px,
            n.border_px.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_min_val,
            n.min_value.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_max_val,
            n.max_value.map_or_default(|v| v.to_string()),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_bg_hex,
            n.bg_rgb.map_or_default(format_hex_rgb),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_fg_hex,
            n.fg_rgb.map_or_default(format_hex_rgb),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_border_hex,
            n.border_rgb.map_or_default(format_hex_rgb),
            force,
            window,
            cx,
        );
        sync_one(
            &self.node_bind,
            n.bind.clone().unwrap_or_default(),
            force,
            window,
            cx,
        );
    }

    /// Sync Action Builder inputs from `draft`, presenting volume fields in human `%`.
    pub fn sync_action(&self, draft: &ActionDraft, force: bool, window: &mut Window, cx: &mut App) {
        sync_one(
            &self.action_primary,
            draft.primary.clone(),
            force,
            window,
            cx,
        );
        sync_one(
            &self.action_secondary,
            draft.secondary.clone(),
            force,
            window,
            cx,
        );
        let num_str = match draft.kind {
            crate::action_builder::ActionKindChoice::VolumeStep
            | crate::action_builder::ActionKindChoice::VolumeSet => {
                crate::action_builder::volume_wire_to_pct(draft.number).to_string()
            }
            _ => draft.number.to_string(),
        };
        sync_one(&self.action_number, num_str, force, window, cx);
    }
}

fn sync_one(
    entity: &Entity<InputState>,
    target: String,
    force: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let focused = entity.read(cx).focus_handle(cx).is_focused(window);
    if focused && !force {
        return;
    }
    if entity.read(cx).value().as_ref() == target.as_str() {
        return;
    }
    entity.update(cx, |state, cx| {
        state.set_value(target, window, cx);
    });
}

/// Compact labeled `gpui-component` [`Input`] field styled for Operate-mode inspector panels.
#[must_use]
pub fn labeled_input(label: &'static str, state: &Entity<InputState>) -> Div {
    div()
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT_SECONDARY))
                .child(label),
        )
        .child(Input::new(state).xsmall())
}

/// Compact labeled numeric/hex `gpui-component` [`Input`] field with subtle muted caption.
#[must_use]
pub fn compact_metric_input(label: &'static str, state: &Entity<InputState>) -> Div {
    div()
        .flex_1()
        .min_w(px(54.0))
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .text_size(px(9.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT_MUTED))
                .child(label),
        )
        .child(Input::new(state).xsmall())
}
