//! Deck Console UI rendering: Left Sidebar (16×12 Grid + Basic Widgets + Meta-Widget Library),
//! Center Hardware-Scaled Interactive Deck Canvas (Tab CRUD, Multi-Span Grab Offset, Full-Footprint
//! Green/Red Drop Ghost, 1-to-1 Swap, Live Data Preview), Right Flat Inspector + USB Provisioning,
//! and Bottom Telemetry Strip.

use gpui::prelude::*;
use gpui::{
    Context, CursorStyle, Div, FontWeight, MouseButton, Window, div, px, relative, rgb, rgba,
};
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::input::Input;

use crate::action_builder::friendly_action_summary;
use crate::bindings::{
    friendly_binding_label, resolve_live_binding_permille, resolve_live_binding_text,
};
use crate::deck_ops::{DropFootprintKind, TILE_STYLE_PRESETS, compute_drop_preview_state};
use crate::flasher::{FLASH_BAUD_OPTIONS, firmware_build_chip_label};
use crate::hub_client::{
    ActiveTransport, DeviceSnapshot, IconSpec, MAX_HUB_WSS_URL_LEN, MAX_RGB_COLOR,
    MAX_WIFI_PASS_LEN, MAX_WIFI_SSID_LEN, MetaWidgetSource, TabScope, WidgetDef, WidgetKind,
};
use crate::icons::{HubIconAssetSource, render_lucide_icon, ui_icon};
use crate::inputs::{compact_metric_input, labeled_input};
use crate::presets::{BasicWidgetToDeckDrag, PresetCategory, PresetToDeckDrag, filter_presets};
use crate::studio::{
    DeckWidgetDrag, DragGhost, HW_CHROME_H_PX, HW_GRID_GAP_PX, HW_GRID_PAD_PX, LivePreviewContext,
    SPAN_PRESETS, TemplateToDeckDrag, compute_real_card_pixels, render_composite_tree_readonly,
    render_draggable_scrollbar_rail,
};
use crate::theme::{
    ACCENT, ACCENT_CTA, BG_ELEVATED, BG_INSET, BG_SURFACE, BG_VOID, BORDER_STRONG, BORDER_SUBTLE,
    SEMANTIC_DANGER, SEMANTIC_LUA, SEMANTIC_SUCCESS, SEMANTIC_WARN, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY,
};
use crate::ui::{
    COLOR_PRESETS, ContextMenuTarget, ControlConsole, DECK_GRID_PRESETS, DeckWidgetResizeState,
    FlashPhase, MAX_COLS_PER_TAB, MAX_ROWS_PER_TAB, PaneLayout, compute_value_ratio,
    compute_widget_rect, format_bytes_human, format_fingerprint_grouped, format_latency_ms,
    format_power_pill, local_clock_hh_mm,
};
use crate::ui_shared::{
    action_button, danger_button, disclosure_header, icon_action_btn, icon_step_btn, kv_row,
    mini_step_btn, section_label,
};

const BASIC_WIDGET_CHOICES: [(WidgetKind, &str); 5] = [
    (WidgetKind::Button, "Button"),
    (WidgetKind::Slider, "Volume Slider"),
    (WidgetKind::Gauge, "Gauge"),
    (WidgetKind::Clock, "Clock"),
    (WidgetKind::MediaCard, "Media Card"),
];

impl ControlConsole {
    // --- Deck Console Left Sidebar (Add Basic Widgets + Meta-Widget Library) ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_deck_left_sidebar(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.deck_library_query.trim();
        let q_lower = query.to_ascii_lowercase();

        // 1. Searchable Ready-to-Use Action Presets grouped by 4 categories
        let presets_matched = filter_presets(query, None);
        let mut preset_sections = div().flex().flex_col().gap_1p5();
        for cat in PresetCategory::ALL {
            let items: Vec<_> = presets_matched
                .iter()
                .filter(|p| p.category == cat)
                .copied()
                .collect();
            if items.is_empty() {
                continue;
            }
            let cards: Vec<_> = items
                .into_iter()
                .enumerate()
                .map(|(idx, preset)| {
                    let pid = preset.id;
                    let pid_click = preset.id;
                    let label = preset.label;
                    let cs = preset.col_span;
                    let rs = preset.row_span;
                    let accent = preset.active_bg_rgb.unwrap_or(preset.fg_rgb);
                    let icon_spec = IconSpec::named(preset.icon);

                    div()
                        .id((pid, idx))
                        .w_full()
                        .px_1p5()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .cursor_grab()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_drag(
                            PresetToDeckDrag {
                                preset_id: pid,
                                label,
                                col_span: cs,
                                row_span: rs,
                                accent_rgb: accent,
                            },
                            |payload, _, _, cx| {
                                cx.new(|_| DragGhost {
                                    badge: format!("{}×{}", payload.col_span, payload.row_span),
                                    title: payload.label.to_owned(),
                                    accent_rgb: payload.accent_rgb,
                                })
                            },
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .size(px(22.0))
                                        .flex_shrink_0()
                                        .rounded_sm()
                                        .bg(rgb(preset.bg_rgb))
                                        .border_1()
                                        .border_color(rgb(BORDER_STRONG))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(render_lucide_icon(
                                            &icon_spec,
                                            13.0,
                                            1.0,
                                            preset.fg_rgb,
                                            &self.asset_source,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w(px(0.0))
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(TEXT_PRIMARY))
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .font_family("Consolas")
                                                .text_size(px(9.0))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child(if let Some(sub) = preset.sublabel {
                                                    format!("{cs}×{rs} · {sub}")
                                                } else {
                                                    format!("{cs}×{rs}")
                                                }),
                                        ),
                                ),
                        )
                        .child(
                            icon_step_btn((pid, 100usize + idx), IconName::Plus).on_click(
                                cx.listener(move |view, _, window, cx| {
                                    cx.stop_propagation();
                                    view.deck_add_preset_auto(pid_click, window, cx);
                                }),
                            ),
                        )
                })
                .collect();

            preset_sections = preset_sections.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(9.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_MUTED))
                            .child(cat.label()),
                    )
                    .child(div().flex().flex_col().gap_1().children(cards)),
            );
        }

        // Helper closure for Composite Cards & My Saved Tiles
        let build_tpl_cards = |items: Vec<(usize, &crate::hub_client::MetaWidgetTemplate)>,
                               cx: &mut Context<Self>| {
            items
                .into_iter()
                .map(|(idx, tpl)| {
                    let tpl_id = tpl.id.clone();
                    let tpl_id_click = tpl.id.clone();
                    let tpl_name = tpl.name.clone();
                    let cs = tpl.default_col_span;
                    let rs = tpl.default_row_span;
                    let src_color = if tpl.is_customized_starter() {
                        ACCENT
                    } else {
                        match tpl.source {
                            MetaWidgetSource::Builtin => TEXT_SECONDARY,
                            MetaWidgetSource::Lua => SEMANTIC_LUA,
                            MetaWidgetSource::User => SEMANTIC_SUCCESS,
                        }
                    };

                    div()
                        .id(("deck-sidebar-tpl", idx))
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .bg(rgb(BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .cursor_grab()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                        .on_drag(
                            TemplateToDeckDrag {
                                template_id: tpl_id,
                                name: tpl_name,
                                col_span: cs,
                                row_span: rs,
                            },
                            |payload, _, _, cx| {
                                cx.new(|_| DragGhost {
                                    badge: format!("{}×{}", payload.col_span, payload.row_span),
                                    title: payload.name.clone(),
                                    accent_rgb: SEMANTIC_SUCCESS,
                                })
                            },
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(tpl.name.clone()),
                                )
                                .child(
                                    icon_step_btn(("deck-sidebar-tpl-add", idx), IconName::Plus)
                                        .on_click(cx.listener(move |view, _, window, cx| {
                                            cx.stop_propagation();
                                            view.deck_add_template_auto(&tpl_id_click, window, cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(9.5))
                                .text_color(rgb(TEXT_MUTED))
                                .child(
                                    div()
                                        .text_color(rgb(src_color))
                                        .child(tpl.status_badge_label()),
                                )
                                .child(div().font_family("Consolas").child(format!("{cs}×{rs}"))),
                        )
                })
                .collect::<Vec<_>>()
        };

        let tpl_matches = |tpl: &crate::hub_client::MetaWidgetTemplate| {
            q_lower.is_empty()
                || tpl.name.to_ascii_lowercase().contains(&q_lower)
                || tpl.id.to_ascii_lowercase().contains(&q_lower)
                || tpl.description.to_ascii_lowercase().contains(&q_lower)
        };
        let composite_items: Vec<_> = self
            .studio
            .library
            .iter()
            .enumerate()
            .filter(|(_, tpl)| tpl.source != MetaWidgetSource::User && tpl_matches(tpl))
            .collect();
        let saved_items: Vec<_> = self
            .studio
            .library
            .iter()
            .enumerate()
            .filter(|(_, tpl)| tpl.source == MetaWidgetSource::User && tpl_matches(tpl))
            .collect();
        let composite_count = composite_items.len();
        let saved_count = saved_items.len();
        let composite_cards = build_tpl_cards(composite_items, cx);
        let saved_cards = build_tpl_cards(saved_items, cx);

        // Draggable + clickable Blank Shapes (collapsed by default)
        let basic_widget_btns: Vec<_> = BASIC_WIDGET_CHOICES
            .iter()
            .enumerate()
            .filter(|(_, (_, label))| {
                q_lower.is_empty() || label.to_ascii_lowercase().contains(&q_lower)
            })
            .map(|(i, &(kind, label))| {
                let (cs, rs) = match kind {
                    WidgetKind::Button | WidgetKind::Clock => (1u8, 1u8),
                    WidgetKind::Slider => (1, 2),
                    WidgetKind::Gauge => (2, 1),
                    WidgetKind::MediaCard | WidgetKind::Composite => (2, 2),
                };
                div()
                    .id(("deck-add-basic", i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .bg(rgb(BG_ELEVATED))
                    .cursor_grab()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(TEXT_PRIMARY))
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_drag(
                        BasicWidgetToDeckDrag {
                            kind,
                            label,
                            col_span: cs,
                            row_span: rs,
                        },
                        |payload, _, _, cx| {
                            cx.new(|_| DragGhost {
                                badge: format!("{}×{}", payload.col_span, payload.row_span),
                                title: payload.label.to_owned(),
                                accent_rgb: ACCENT,
                            })
                        },
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.deck_add_basic_widget(kind, window, cx);
                    }))
                    .child(ui_icon(IconName::Plus, 10.0, ACCENT))
                    .child(label)
            })
            .collect();

        let show_presets = self.deck_presets_open || !query.is_empty();
        let show_composites = self.deck_composites_open || !query.is_empty();
        let show_saved = self.deck_saved_tiles_open || !query.is_empty();
        let show_basics = self.deck_basic_shapes_open || !query.is_empty();

        div()
            .w(px(layout.deck_left_w))
            .flex_shrink_0()
            .h_full()
            .min_h(px(0.0))
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap_1p5()
            .overflow_hidden()
            // Pane Header with inline collapse control
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(section_label("Library"))
                    .child(
                        crate::ui_shared::pane_collapse_btn(
                            "deck-collapse-left",
                            IconName::ChevronLeft,
                        )
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.workspace_ui.deck_sidebar_open = false;
                            cx.notify();
                        })),
                    ),
            )
            // Search input (Ctrl+F focuses)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(Input::new(&self.inputs.library_search).xsmall()),
                    )
                    .when(!self.deck_library_query.is_empty(), |row| {
                        row.child(
                            icon_action_btn("deck-lib-search-clear", IconName::Close, None, true)
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.deck_library_query.clear();
                                    view.inputs.library_search.update(cx, |s, cx| {
                                        s.set_value(String::new(), window, cx);
                                    });
                                    cx.notify();
                                })),
                        )
                    }),
            )
            // Scrollable Categorized Library Body
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("deck-sidebar-scroll")
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.deck_sidebar_scroll)
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .pb_2()
                            // Section 1: Quick Actions (Presets)
                            .child(
                                disclosure_header(
                                    "deck-lib-sec-presets",
                                    "Quick Actions",
                                    show_presets,
                                    Some(presets_matched.len().to_string()),
                                )
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.deck_presets_open = !v.deck_presets_open;
                                    cx.notify();
                                })),
                            )
                            .when(show_presets, |el| {
                                el.child(if presets_matched.is_empty() {
                                    div()
                                        .px_2()
                                        .py_1()
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_MUTED))
                                        .child("No matching action presets.")
                                } else {
                                    preset_sections
                                })
                            })
                            // Section 2: Composite Cards (Builtin + Lua)
                            .child(
                                disclosure_header(
                                    "deck-lib-sec-composites",
                                    "Composite Cards",
                                    show_composites,
                                    Some(composite_count.to_string()),
                                )
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.deck_composites_open = !v.deck_composites_open;
                                    cx.notify();
                                })),
                            )
                            .when(show_composites, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .children(if composite_cards.is_empty() {
                                            vec![
                                                div()
                                                    .p_1p5()
                                                    .rounded_md()
                                                    .bg(rgb(BG_INSET))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(TEXT_MUTED))
                                                    .child(if query.is_empty() {
                                                        "Connect to openplaten-hub to load composite cards."
                                                    } else {
                                                        "No matching composite cards."
                                                    })
                                                    .into_any_element(),
                                            ]
                                        } else {
                                            composite_cards
                                                .into_iter()
                                                .map(IntoElement::into_any_element)
                                                .collect()
                                        }),
                                )
                            })
                            // Section 3: My Saved Tiles (User templates)
                            .child(
                                disclosure_header(
                                    "deck-lib-sec-saved",
                                    "My Saved Tiles",
                                    show_saved,
                                    Some(saved_count.to_string()),
                                )
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.deck_saved_tiles_open = !v.deck_saved_tiles_open;
                                    cx.notify();
                                })),
                            )
                            .when(show_saved, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .children(if saved_cards.is_empty() {
                                            vec![
                                                div()
                                                    .p_1p5()
                                                    .rounded_md()
                                                    .bg(rgb(BG_INSET))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(TEXT_MUTED))
                                                    .child(if query.is_empty() {
                                                        "Right-click any tile -> Save to Library."
                                                    } else {
                                                        "No matching saved tiles."
                                                    })
                                                    .into_any_element(),
                                            ]
                                        } else {
                                            saved_cards
                                                .into_iter()
                                                .map(IntoElement::into_any_element)
                                                .collect()
                                        }),
                                )
                            })
                            // Section 4: Blank Shapes (collapsed by default; now draggable!)
                            .child(
                                disclosure_header(
                                    "deck-lib-sec-basics",
                                    "Blank Shapes",
                                    show_basics,
                                    None,
                                )
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.deck_basic_shapes_open = !v.deck_basic_shapes_open;
                                    cx.notify();
                                })),
                            )
                            .when(show_basics, |el| {
                                el.child(div().flex().flex_wrap().gap_1().children(basic_widget_btns))
                            }),
                    )
                    .child(render_draggable_scrollbar_rail(
                        "rail-deck-sidebar",
                        self.deck_sidebar_scroll.clone(),
                        self.is_scrollbar_dragging("rail-deck-sidebar"),
                        |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                        cx,
                    )),
            )
    }

    // --- Center Hardware-Scaled Interactive Deck Canvas ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_deck_preview(
        &self,
        layout: PaneLayout,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(ref scene) = self.scene else {
            return div()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .p_4()
                .rounded_lg()
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(BORDER_SUBTLE))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(ui_icon(IconName::LayoutDashboard, 28.0, TEXT_MUTED))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child("Waiting for SceneDocument from openplaten-hub"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("Start openplaten-hub on loopback or click Refresh in the top bar."),
                );
        };

        let active_tab = self.active_tab();
        let active_tab_id = active_tab.map(|t| t.id.as_str());
        let is_dragging = cx.has_active_drag();

        let tab_editor_extra_h = if self.tab_editor_open { 42.0 } else { 0.0 };
        let grid_pop_extra_h = if self.workspace_ui.grid_popover_open {
            36.0
        } else {
            0.0
        };
        let left_w = if self.workspace_ui.deck_sidebar_open {
            layout.deck_left_w + 8.0
        } else {
            30.0
        };
        let right_w = if self.workspace_ui.deck_inspector_open {
            layout.deck_right_w + 8.0
        } else {
            30.0
        };
        let bottom_h = if self.workspace_ui.devices_drawer_open {
            layout.deck_bottom_h + 10.0
        } else {
            34.0
        };
        let vp = window.viewport_size();
        let avail_w = (f32::from(vp.width) - left_w - right_w - 40.0).max(180.0);
        let avail_h =
            (f32::from(vp.height) - bottom_h - 142.0 - tab_editor_extra_h - grid_pop_extra_h)
                .max(120.0);
        let screen_w = f32::from(scene.screen_w.max(320));
        let screen_h = f32::from(scene.screen_h.max(200));
        let aspect = screen_w / screen_h;
        let (canvas_w, canvas_h) = if avail_w / avail_h > aspect {
            let h = avail_h.min(680.0);
            (h * aspect, h)
        } else {
            let w = avail_w.min(1160.0);
            (w, w / aspect)
        };
        let scale = canvas_w / screen_w;

        // Hardware-exact scaled LVGL chrome, padding, and gap (48px / 12px / 10px)
        let scaled_chrome_h = (HW_CHROME_H_PX * scale).clamp(20.0, 48.0);
        let scaled_pad = (HW_GRID_PAD_PX * scale).clamp(4.0, 12.0);
        let scaled_gap = (HW_GRID_GAP_PX * scale).clamp(2.5, 10.0);

        let tab_pills: Vec<_> = scene
            .tabs
            .iter()
            .enumerate()
            .map(|(idx, tab)| {
                let is_active = active_tab_id == Some(tab.id.as_str());
                let is_default = scene.active_tab == tab.id;
                let tab_id = tab.id.clone();
                let tab_id_ctx = tab.id.clone();
                div()
                    .id(("tab-pill", idx))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if is_active {
                        rgb(ACCENT_CTA)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if is_active {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if is_active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_tab(tab_id.clone(), window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |view, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            view.open_context_menu(
                                ev.position,
                                ContextMenuTarget::DeckTab {
                                    tab_id: tab_id_ctx.clone(),
                                },
                                cx,
                            );
                        }),
                    )
                    .when(is_default, |el| {
                        el.child(ui_icon(IconName::StarFill, 9.5, SEMANTIC_WARN))
                    })
                    .child(tab.title.clone())
                    .child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(rgba(0x090d_1355))
                            .text_size(px(9.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(match (tab.scope, tab.target_id.as_deref()) {
                                (TabScope::TargetBound, Some(tid)) => format!("@{tid}"),
                                _ => tab.scope.badge_label().to_owned(),
                            }),
                    )
            })
            .collect();

        let grid_w = (canvas_w - (scaled_pad * 2.0)).max(64.0);
        let grid_h = (canvas_h - scaled_chrome_h - (scaled_pad * 2.0)).max(64.0);

        let (tab_cols, tab_rows) = active_tab.map_or((5, 4), |t| {
            (
                t.cols.clamp(1, MAX_COLS_PER_TAB),
                t.rows.clamp(1, MAX_ROWS_PER_TAB),
            )
        });
        let cell_w =
            ((grid_w - scaled_gap * (f32::from(tab_cols) - 1.0)) / f32::from(tab_cols)).max(8.0);
        let cell_h =
            ((grid_h - scaled_gap * (f32::from(tab_rows) - 1.0)) / f32::from(tab_rows)).max(8.0);

        // Interactive grid cell guides (right-click any empty cell to add widgets directly there!)
        let mut guide_cells: Vec<gpui::Stateful<Div>> =
            Vec::with_capacity(usize::from(tab_cols) * usize::from(tab_rows));
        for r in 0..tab_rows {
            for c in 0..tab_cols {
                let cell_idx = usize::from(r) * usize::from(tab_cols) + usize::from(c);
                let (gx, gy, gw, gh) =
                    compute_widget_rect(c, r, 1, 1, tab_cols, tab_rows, grid_w, grid_h, scaled_gap);
                guide_cells.push(
                    div()
                        .id(("deck-empty-cell", cell_idx))
                        .absolute()
                        .left(px(gx))
                        .top(px(gy))
                        .w(px(gw))
                        .h(px(gh))
                        .rounded_md()
                        .border_1()
                        .border_color(rgba(0x1f2a_3a66))
                        .bg(rgba(0x1016_1f44))
                        .hover(|s| s.border_color(rgba(0x38bd_f844)))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |view, ev: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                view.open_context_menu(
                                    ev.position,
                                    ContextMenuTarget::DeckEmptyCell { col: c, row: r },
                                    cx,
                                );
                            }),
                        ),
                );
            }
        }

        let live_ctx = self.live_preview_context();

        // Interactive widget tiles with multi-span grab offset capture + Lucide ResizeCorner handle
        let widget_elements: Vec<_> = active_tab.map_or_else(Vec::new, |tab| {
            tab.widgets
                .iter()
                .enumerate()
                .map(|(idx, widget)| {
                    let is_selected =
                        self.selected_widget_id.as_deref() == Some(widget.id.as_str());
                    let is_blocker = self.shrink_blockers.iter().any(|b| b == &widget.id);
                    let (x, y, w, h) = compute_widget_rect(
                        widget.col,
                        widget.row,
                        widget.col_span,
                        widget.row_span,
                        tab.cols,
                        tab.rows,
                        grid_w,
                        grid_h,
                        scaled_gap,
                    );
                    let widget_id_click = widget.id.clone();
                    let widget_id_ctx = widget.id.clone();
                    let widget_id_drag = widget.id.clone();
                    let widget_label = widget.label.clone();
                    let w_col = widget.col;
                    let w_row = widget.row;
                    let start_col_span = widget.col_span;
                    let start_row_span = widget.row_span;
                    let max_col_span = tab.cols.saturating_sub(w_col).max(1);
                    let max_row_span = tab.rows.saturating_sub(w_row).max(1);
                    let widget_id_resize = widget.id.clone();
                    let console_weak = cx.entity().downgrade();

                    let (card_width_px, card_height_px) = compute_real_card_pixels(
                        scene.screen_w,
                        scene.screen_h,
                        tab.cols,
                        tab.rows,
                        widget.col_span,
                        widget.row_span,
                    );

                    render_widget_tile(
                        idx,
                        widget,
                        x,
                        y,
                        w,
                        h,
                        f32::from(card_width_px),
                        f32::from(card_height_px),
                        scale,
                        is_selected,
                        is_blocker,
                        self.preview_active,
                        live_ctx,
                        &self.asset_source,
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_widget(widget_id_click.clone(), window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |view, ev: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            view.deck_open_widget_context_menu(
                                widget_id_ctx.clone(),
                                ev.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_drag(
                        DeckWidgetDrag {
                            widget_id: widget_id_drag,
                            label: widget_label,
                            col_span: start_col_span,
                            row_span: start_row_span,
                        },
                        move |payload, cursor_offset, _, cx| {
                            let step_x = (cell_w + scaled_gap).max(1.0);
                            let step_y = (cell_h + scaled_gap).max(1.0);
                            let gcol = ((f32::from(cursor_offset.x) / step_x).floor().max(0.0)
                                as u8)
                                .min(payload.col_span.saturating_sub(1));
                            let grow = ((f32::from(cursor_offset.y) / step_y).floor().max(0.0)
                                as u8)
                                .min(payload.row_span.saturating_sub(1));
                            let wid = payload.widget_id.clone();
                            let cs = payload.col_span;
                            let rs = payload.row_span;
                            let _ = console_weak.update(cx, |v, _| {
                                v.deck_drag_grab_offset = (gcol, grow);
                                v.deck_active_drag = Some((Some(wid), cs, rs));
                            });
                            cx.new(|_| DragGhost {
                                badge: format!("{}×{}", payload.col_span, payload.row_span),
                                title: payload.label.clone(),
                                accent_rgb: ACCENT,
                            })
                        },
                    )
                    .when(is_selected, |tile| {
                        // Bottom-right corner resize handle with crisp Lucide ResizeCorner SVG
                        tile.child(
                            div()
                                .id(("deck-widget-resize-handle", idx))
                                .absolute()
                                .right(px(0.0))
                                .bottom(px(0.0))
                                .size(px(16.0))
                                .rounded_tl_sm()
                                .bg(rgb(ACCENT))
                                .border_t_1()
                                .border_l_1()
                                .border_color(rgb(TEXT_PRIMARY))
                                .cursor(CursorStyle::ResizeUpLeftDownRight)
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |view, ev: &gpui::MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        view.start_deck_widget_resize(
                                            DeckWidgetResizeState {
                                                widget_id: widget_id_resize.clone(),
                                                start_col_span,
                                                start_row_span,
                                                start_x: f32::from(ev.position.x),
                                                start_y: f32::from(ev.position.y),
                                                cell_w,
                                                cell_h,
                                                gap: scaled_gap,
                                                max_col_span,
                                                max_row_span,
                                                pre_resize_snapshot: None,
                                            },
                                            cx,
                                        );
                                    }),
                                )
                                .child(ui_icon(IconName::ResizeCorner, 10.0, BG_VOID)),
                        )
                    })
                })
                .collect()
        });

        // Full-footprint Green/Red drop ghost computed from active drag + hovered cell!
        let mut footprint_ghost: Option<Div> = None;
        if is_dragging
            && let (Some(tab), Some((hc, hr)), Some((drag_wid, cs, rs))) =
                (active_tab, self.deck_hover_cell, &self.deck_active_drag)
        {
            let anchor_c = if drag_wid.is_some() {
                hc.saturating_sub(self.deck_drag_grab_offset.0)
            } else {
                hc
            };
            let anchor_r = if drag_wid.is_some() {
                hr.saturating_sub(self.deck_drag_grab_offset.1)
            } else {
                hr
            };
            let preview =
                compute_drop_preview_state(tab, drag_wid.as_deref(), *cs, *rs, anchor_c, anchor_r);
            let (gx, gy, gw, gh) = compute_widget_rect(
                preview.col,
                preview.row,
                preview.col_span,
                preview.row_span,
                tab.cols,
                tab.rows,
                grid_w,
                grid_h,
                scaled_gap,
            );
            let (border_c, fill_rgba, badge_text) = match preview.kind {
                DropFootprintKind::ValidMove => (
                    SEMANTIC_SUCCESS,
                    0x22c5_5e2a,
                    format!("Move {}×{}", preview.col_span, preview.row_span),
                ),
                DropFootprintKind::ValidSwap(ref target_id) => {
                    (ACCENT, 0x38bd_f82e, format!("Swap with {target_id}"))
                }
                DropFootprintKind::Blocked => (SEMANTIC_DANGER, 0xef44_442e, "Blocked".to_owned()),
            };
            footprint_ghost = Some(
                div()
                    .absolute()
                    .left(px(gx))
                    .top(px(gy))
                    .w(px(gw))
                    .h(px(gh))
                    .rounded_lg()
                    .bg(rgba(fill_rgba))
                    .border_2()
                    .border_color(rgb(border_c))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0x090d_13cc))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(border_c))
                            .child(badge_text),
                    ),
            );
        }

        // Active-drag drop-cell overlay tracking exact hovered cell & dispatching move/swap or template drop
        let mut drop_cells: Vec<gpui::Stateful<Div>> = Vec::new();
        if is_dragging {
            for r in 0..tab_rows {
                for c in 0..tab_cols {
                    let cell_idx = usize::from(r) * usize::from(tab_cols) + usize::from(c);
                    let (gx, gy, gw, gh) = compute_widget_rect(
                        c, r, 1, 1, tab_cols, tab_rows, grid_w, grid_h, scaled_gap,
                    );
                    drop_cells.push(
                        div()
                            .id(("deck-drop-cell", cell_idx))
                            .absolute()
                            .left(px(gx))
                            .top(px(gy))
                            .w(px(gw))
                            .h(px(gh))
                            .rounded_md()
                            .border_1()
                            .border_color(rgba(0x38bd_f818))
                            .on_drag_move::<DeckWidgetDrag>(cx.listener(
                                move |view, ev: &gpui::DragMoveEvent<DeckWidgetDrag>, _, cx| {
                                    if ev.bounds.contains(&ev.event.position) {
                                        let d = ev.drag(cx);
                                        let drag_meta = Some((
                                            Some(d.widget_id.clone()),
                                            d.col_span,
                                            d.row_span,
                                        ));
                                        if view.deck_hover_cell != Some((c, r))
                                            || view.deck_active_drag != drag_meta
                                        {
                                            view.deck_hover_cell = Some((c, r));
                                            view.deck_active_drag = drag_meta;
                                            cx.notify();
                                        }
                                    }
                                },
                            ))
                            .on_drag_move::<TemplateToDeckDrag>(cx.listener(
                                move |view, ev: &gpui::DragMoveEvent<TemplateToDeckDrag>, _, cx| {
                                    if ev.bounds.contains(&ev.event.position) {
                                        let t = ev.drag(cx);
                                        let drag_meta = Some((None, t.col_span, t.row_span));
                                        if view.deck_hover_cell != Some((c, r))
                                            || view.deck_active_drag != drag_meta
                                        {
                                            view.deck_hover_cell = Some((c, r));
                                            view.deck_active_drag = drag_meta;
                                            cx.notify();
                                        }
                                    }
                                },
                            ))
                            .on_drag_move::<PresetToDeckDrag>(cx.listener(
                                move |view, ev: &gpui::DragMoveEvent<PresetToDeckDrag>, _, cx| {
                                    if ev.bounds.contains(&ev.event.position) {
                                        let p = ev.drag(cx);
                                        let drag_meta = Some((None, p.col_span, p.row_span));
                                        if view.deck_hover_cell != Some((c, r))
                                            || view.deck_active_drag != drag_meta
                                        {
                                            view.deck_hover_cell = Some((c, r));
                                            view.deck_active_drag = drag_meta;
                                            cx.notify();
                                        }
                                    }
                                },
                            ))
                            .on_drag_move::<BasicWidgetToDeckDrag>(cx.listener(
                                move |view,
                                      ev: &gpui::DragMoveEvent<BasicWidgetToDeckDrag>,
                                      _,
                                      cx| {
                                    if ev.bounds.contains(&ev.event.position) {
                                        let b = ev.drag(cx);
                                        let drag_meta = Some((None, b.col_span, b.row_span));
                                        if view.deck_hover_cell != Some((c, r))
                                            || view.deck_active_drag != drag_meta
                                        {
                                            view.deck_hover_cell = Some((c, r));
                                            view.deck_active_drag = drag_meta;
                                            cx.notify();
                                        }
                                    }
                                },
                            ))
                            .on_drop(cx.listener(move |view, payload: &DeckWidgetDrag, _, cx| {
                                let anchor_c = c.saturating_sub(view.deck_drag_grab_offset.0);
                                let anchor_r = r.saturating_sub(view.deck_drag_grab_offset.1);
                                view.deck_hover_cell = None;
                                view.deck_active_drag = None;
                                view.deck_move_widget(&payload.widget_id, anchor_c, anchor_r, cx);
                            }))
                            .on_drop(cx.listener(
                                move |view, payload: &TemplateToDeckDrag, window, cx| {
                                    view.deck_hover_cell = None;
                                    view.deck_active_drag = None;
                                    view.deck_drop_template_at_cell(
                                        &payload.template_id,
                                        c,
                                        r,
                                        window,
                                        cx,
                                    );
                                },
                            ))
                            .on_drop(cx.listener(
                                move |view, payload: &PresetToDeckDrag, window, cx| {
                                    view.deck_hover_cell = None;
                                    view.deck_active_drag = None;
                                    view.deck_drop_preset_at_cell(
                                        payload.preset_id,
                                        c,
                                        r,
                                        window,
                                        cx,
                                    );
                                },
                            ))
                            .on_drop(cx.listener(
                                move |view, payload: &BasicWidgetToDeckDrag, window, cx| {
                                    view.deck_hover_cell = None;
                                    view.deck_active_drag = None;
                                    view.deck_add_basic_widget_at(payload.kind, c, r, window, cx);
                                },
                            )),
                    );
                }
            }
        }

        let chrome_right = format!(
            "{}×{} · {}×{} · r{}{}",
            scene.screen_w,
            scene.screen_h,
            tab_cols,
            tab_rows,
            scene.revision,
            if self.scene_dirty { "*" } else { "" }
        );
        let active_power = self
            .first_connected_device()
            .and_then(|d| d.latest_telemetry.as_ref())
            .map(|t| &t.power);
        let power_pill = format_power_pill(active_power);
        let clock_text = self
            .live_state
            .as_ref()
            .filter(|ls| self.live_preview_enabled && !ls.clock_time.is_empty())
            .map_or_else(local_clock_hh_mm, |ls| ls.clock_time.clone());

        let is_default_tab = active_tab.is_some_and(|t| scene.active_tab == t.id);
        let can_delete_tab = scene.tabs.len() > 1;
        let active_tab_scope = active_tab.map_or("Global", |t| t.scope.badge_label());
        let is_target_bound = active_tab.is_some_and(|t| t.scope == TabScope::TargetBound);
        let active_tab_target_id = active_tab.and_then(|t| t.target_id.clone());
        let grid_pop_open = self.workspace_ui.grid_popover_open;

        let tab_target_chips: Vec<_> = if is_target_bound {
            let mut target_ids: Vec<(String, bool)> = self
                .targets
                .iter()
                .map(|t| (t.target_id.clone(), t.online))
                .collect();
            if let Some(ref bound_tid) = active_tab_target_id
                && !target_ids.iter().any(|(id, _)| id == bound_tid)
            {
                target_ids.push((bound_tid.clone(), false));
            }
            target_ids
                .into_iter()
                .enumerate()
                .map(|(i, (tid, online))| {
                    let is_sel = active_tab_target_id.as_deref() == Some(tid.as_str());
                    let tid_click = tid.clone();
                    div()
                        .id(("tab-target-chip", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(10.0))
                        .font_weight(if is_sel {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .bg(if is_sel {
                            rgba(0x38bd_f822)
                        } else {
                            rgb(BG_ELEVATED)
                        })
                        .border_color(if is_sel {
                            rgb(ACCENT)
                        } else {
                            rgb(BORDER_SUBTLE)
                        })
                        .text_color(if is_sel {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_SECONDARY)
                        })
                        .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.deck_set_active_tab_target_id(Some(&tid_click), cx);
                        }))
                        .child(div().size(px(5.0)).rounded_full().bg(rgb(if online {
                            SEMANTIC_SUCCESS
                        } else {
                            TEXT_MUTED
                        })))
                        .child(tid)
                })
                .collect()
        } else {
            Vec::new()
        };

        let grid_presets: Vec<_> = DECK_GRID_PRESETS
            .iter()
            .enumerate()
            .map(|(i, &(gc, gr))| {
                let active = tab_cols == gc && tab_rows == gr;
                div()
                    .id(("deck-grid-preset", i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if active {
                        rgb(ACCENT_CTA)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if active {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.deck_resize_tab_grid(gc, gr, cx);
                    }))
                    .child(format!("{gc}×{gr}"))
            })
            .collect();

        div()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap_1p5()
            .overflow_hidden()
            // Deck Tab Bar + Compact Grid Size Popover Pill + Preview State Toggle
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .flex_wrap()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1()
                            .child(self.render_deck_profile_switcher(cx))
                            .child(div().w(px(1.0)).h(px(16.0)).bg(rgb(BORDER_SUBTLE)))
                            .children(tab_pills)
                            .child(
                                icon_action_btn("deck-tab-add", IconName::Plus, None, true)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.deck_add_tab(window, cx);
                                    })),
                            )
                            .child(
                                icon_action_btn(
                                    "deck-tab-settings",
                                    IconName::Settings2,
                                    None,
                                    active_tab.is_some(),
                                )
                                .on_click(cx.listener(
                                    |view, _, window, cx| {
                                        view.tab_editor_open = !view.tab_editor_open;
                                        if view.tab_editor_open {
                                            let tab = view.active_tab().cloned();
                                            view.inputs.sync_tab(tab.as_ref(), true, window, cx);
                                        }
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(!self.shrink_blockers.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgba(0xf59e_0b22))
                                        .border_1()
                                        .border_color(rgb(SEMANTIC_WARN))
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(10.0))
                                        .text_color(rgb(SEMANTIC_WARN))
                                        .child(ui_icon(
                                            IconName::TriangleAlert,
                                            11.0,
                                            SEMANTIC_WARN,
                                        ))
                                        .child(format!(
                                            "{} widget(s) block grid shrink",
                                            self.shrink_blockers.len()
                                        )),
                                )
                            })
                            // Compact Grid Size Popover Pill (e.g. `5×4 ▾` / `9×5 ▾`)
                            .child(
                                div()
                                    .id("deck-grid-popover-toggle")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .border_1()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .font_family("Consolas")
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if grid_pop_open {
                                        rgba(0x38bd_f81e)
                                    } else {
                                        rgb(BG_ELEVATED)
                                    })
                                    .border_color(if grid_pop_open {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(BORDER_SUBTLE)
                                    })
                                    .text_color(if grid_pop_open {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(TEXT_PRIMARY)
                                    })
                                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.workspace_ui.grid_popover_open =
                                            !v.workspace_ui.grid_popover_open;
                                        cx.notify();
                                    }))
                                    .child(format!("Grid {tab_cols}×{tab_rows}"))
                                    .child(ui_icon(
                                        if grid_pop_open {
                                            IconName::ChevronUp
                                        } else {
                                            IconName::ChevronDown
                                        },
                                        11.0,
                                        TEXT_SECONDARY,
                                    )),
                            )
                            .child(self.render_preview_active_pill("deck-preview-active", cx)),
                    ),
            )
            // Inline Grid Size Popover (collapsed by default!)
            .when(grid_pop_open && active_tab.is_some(), |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(BG_INSET))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("Cols"),
                                        )
                                        .child(
                                            icon_step_btn("grid-col-dec", IconName::Minus)
                                                .on_click(cx.listener(|v, _, _, cx| {
                                                    v.deck_step_tab_cols(-1, cx);
                                                })),
                                        )
                                        .child(
                                            div()
                                                .w(px(18.0))
                                                .flex()
                                                .justify_center()
                                                .font_family("Consolas")
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(tab_cols.to_string()),
                                        )
                                        .child(
                                            icon_step_btn("grid-col-inc", IconName::Plus).on_click(
                                                cx.listener(|v, _, _, cx| {
                                                    v.deck_step_tab_cols(1, cx);
                                                }),
                                            ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("Rows"),
                                        )
                                        .child(
                                            icon_step_btn("grid-row-dec", IconName::Minus)
                                                .on_click(cx.listener(|v, _, _, cx| {
                                                    v.deck_step_tab_rows(-1, cx);
                                                })),
                                        )
                                        .child(
                                            div()
                                                .w(px(18.0))
                                                .flex()
                                                .justify_center()
                                                .font_family("Consolas")
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(tab_rows.to_string()),
                                        )
                                        .child(
                                            icon_step_btn("grid-row-inc", IconName::Plus).on_click(
                                                cx.listener(|v, _, _, cx| {
                                                    v.deck_step_tab_rows(1, cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap_1()
                                .children(grid_presets),
                        ),
                )
            })
            // Inline Tab Editor Bar (Title, ID, Scope, Default, Delete Tab)
            .when(self.tab_editor_open && active_tab.is_some(), |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .bg(rgb(BG_INSET))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .flex()
                        .items_end()
                        .gap_1p5()
                        .flex_wrap()
                        .child(
                            div()
                                .w(px(130.0))
                                .child(labeled_input("Tab Title", &self.inputs.tab_title)),
                        )
                        .child(
                            div()
                                .w(px(110.0))
                                .child(labeled_input("Tab ID", &self.inputs.tab_id)),
                        )
                        .child(action_button("tab-apply-rename", "Apply", true).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.deck_rename_active_tab(window, cx);
                            }),
                        ))
                        .child(
                            action_button(
                                "tab-toggle-scope",
                                format!("Scope: {active_tab_scope}"),
                                false,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.deck_toggle_active_tab_scope(cx);
                            })),
                        )
                        .when(is_target_bound, |row| {
                            row.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Target:"),
                                    )
                                    .child(
                                        div()
                                            .id("tab-target-any")
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .border_1()
                                            .cursor_pointer()
                                            .text_size(px(10.0))
                                            .bg(if active_tab_target_id.is_none() {
                                                rgba(0x38bd_f822)
                                            } else {
                                                rgb(BG_ELEVATED)
                                            })
                                            .border_color(if active_tab_target_id.is_none() {
                                                rgb(ACCENT)
                                            } else {
                                                rgb(BORDER_SUBTLE)
                                            })
                                            .text_color(if active_tab_target_id.is_none() {
                                                rgb(TEXT_PRIMARY)
                                            } else {
                                                rgb(TEXT_SECONDARY)
                                            })
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.deck_set_active_tab_target_id(None, cx);
                                            }))
                                            .child("Any"),
                                    )
                                    .children(tab_target_chips),
                            )
                        })
                        .when(!is_default_tab, |row| {
                            row.child(
                                action_button("tab-set-default", "Set Default", false).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.deck_set_default_tab(cx);
                                    }),
                                ),
                            )
                        })
                        .child(
                            action_button("tab-duplicate", "Duplicate Tab", false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    if let Some(tid) = view.active_tab().map(|t| t.id.clone()) {
                                        view.deck_duplicate_tab(&tid, window, cx);
                                    }
                                }),
                            ),
                        )
                        .when(can_delete_tab, |row| {
                            row.child(
                                danger_button("tab-delete", IconName::Delete, "Delete Tab")
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.deck_delete_active_tab(window, cx);
                                    })),
                            )
                        }),
                )
            })
            // Centered Hardware Bezel Frame over Void Canvas Backdrop
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .rounded_md()
                    .bg(rgb(BG_VOID))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _, window, cx| {
                            view.focus_root(window, cx);
                        }),
                    )
                    .child(
                        div()
                            .w(px(canvas_w))
                            .h(px(canvas_h))
                            .rounded_lg()
                            .bg(rgb(BG_INSET))
                            .border_2()
                            .border_color(if self.preview_active {
                                rgb(SEMANTIC_WARN)
                            } else {
                                rgb(BORDER_STRONG)
                            })
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                // Scaled Hardware Top Chrome Bar (`48px * scale`)
                                div()
                                    .h(px(scaled_chrome_h))
                                    .px_2p5()
                                    .bg(rgb(0x0b_11_1c))
                                    .border_b_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_size(px((13.0 * scale).clamp(9.5, 13.0)))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(ACCENT))
                                                    .child(scene.name.clone()),
                                            )
                                            .child(div().text_color(rgb(TEXT_SECONDARY)).child(
                                                active_tab.map_or("—".to_owned(), |t| {
                                                    format!("/ {}", t.title)
                                                }),
                                            ))
                                            .when(self.preview_active, |el| {
                                                el.child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(rgba(0xf59e_0b2b))
                                                        .border_1()
                                                        .border_color(rgb(SEMANTIC_WARN))
                                                        .text_size(px(9.0))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(rgb(SEMANTIC_WARN))
                                                        .child("ACTIVE PREVIEW"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .font_family("Consolas")
                                                    .text_color(if self.scene_dirty {
                                                        rgb(SEMANTIC_WARN)
                                                    } else {
                                                        rgb(TEXT_MUTED)
                                                    })
                                                    .child(chrome_right),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .rounded_full()
                                                    .bg(rgba(power_pill.bg_rgba))
                                                    .border_1()
                                                    .border_color(rgb(power_pill.border_rgb))
                                                    .font_family("Consolas")
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(power_pill.fg_rgb))
                                                    .child(power_pill.label),
                                            )
                                            .child(
                                                div()
                                                    .font_family("Consolas")
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(TEXT_PRIMARY))
                                                    .child(clock_text),
                                            ),
                                    ),
                            )
                            .child(
                                div().flex_1().p(px(scaled_pad)).child(
                                    div()
                                        .relative()
                                        .w(px(grid_w))
                                        .h(px(grid_h))
                                        .children(guide_cells)
                                        .children(widget_elements)
                                        .children(footprint_ghost)
                                        .children(drop_cells),
                                ),
                            ),
                    ),
            )
    }

    // --- Right Inspector Panel + Collapsible Pairing / USB Provisioning ---

    pub(crate) fn render_inspector_and_pairing(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w(px(layout.deck_right_w))
            .flex_shrink_0()
            .h_full()
            .min_h(px(0.0))
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_row()
            .gap_1()
            .overflow_hidden()
            .child(
                div()
                    .id("deck-inspector-scroll")
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.deck_inspector_scroll)
                    .pr_0p5()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.render_widget_inspector(cx)),
            )
            .child(render_draggable_scrollbar_rail(
                "rail-deck-inspector",
                self.deck_inspector_scroll.clone(),
                self.is_scrollbar_dragging("rail-deck-inspector"),
                |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                cx,
            ))
    }

    #[allow(clippy::too_many_lines)]
    fn render_widget_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = div().flex().flex_col().gap_2().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_1()
                .child(section_label("Inspector"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .when(self.scene_dirty, |el| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgba(0xf59e_0b1c))
                                    .border_1()
                                    .border_color(rgb(SEMANTIC_WARN))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(SEMANTIC_WARN))
                                    .child("Unsaved"),
                            )
                        })
                        .child(
                            crate::ui_shared::pane_collapse_btn(
                                "deck-collapse-right",
                                IconName::ChevronRight,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.workspace_ui.deck_inspector_open = false;
                                cx.notify();
                            })),
                        ),
                ),
        );

        if let (Some(scene), Some(widget)) = (self.scene.as_ref(), self.selected_widget()) {
            let bg_val = widget.bg_rgb.unwrap_or(0x001E_293B) & MAX_RGB_COLOR;
            let fg_val = widget.fg_rgb.unwrap_or(0x00F8_FAFC) & MAX_RGB_COLOR;
            let action_summary = friendly_action_summary(scene.actions.get(&widget.id));
            let widget_lua_scripts = self
                .live_state
                .as_ref()
                .and_then(|ls| ls.lua_handlers.get(&widget.id))
                .map(Vec::as_slice);
            let composite_lua_scripts: Vec<String> = if widget.kind == WidgetKind::Composite {
                self.live_state.as_ref().map_or_default(|ls| {
                    let mut scripts: Vec<String> = Vec::new();
                    for node in &widget.nodes {
                        if let Some(ref nid) = node.id
                            && let Some(list) = ls.lua_handlers.get(nid)
                        {
                            for s in list {
                                let fname = crate::ui_scripts::normalize_lua_script_path(s);
                                if !scripts.contains(&fname) {
                                    scripts.push(fname);
                                }
                            }
                        }
                    }
                    scripts
                })
            } else {
                Vec::new()
            };
            let composite_lua_badge = (!composite_lua_scripts.is_empty()).then(|| {
                format!(
                    "Handled by Lua script: {}",
                    composite_lua_scripts.join(", ")
                )
            });
            let supports_value = matches!(widget.kind, WidgetKind::Slider | WidgetKind::Gauge);

            let preset_swatches: Vec<_> = COLOR_PRESETS
                .iter()
                .enumerate()
                .map(|(idx, (_name, color))| {
                    let color_val = *color;
                    let active_color = if supports_value { fg_val } else { bg_val };
                    let is_current = active_color == color_val;
                    div()
                        .id(("color-preset", idx))
                        .size(px(18.0))
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(rgb(color_val))
                        .border_1()
                        .border_color(if is_current {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(BORDER_STRONG)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.apply_preset_to_selected(color_val, window, cx);
                        }))
                })
                .collect();

            let span_pills: Vec<_> = SPAN_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &(cs, rs))| {
                    let is_cur = widget.col_span == cs && widget.row_span == rs;
                    div()
                        .id(("deck-span-preset", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .font_family("Consolas")
                        .text_size(px(9.5))
                        .bg(if is_cur {
                            rgb(ACCENT_CTA)
                        } else {
                            rgb(BG_ELEVATED)
                        })
                        .border_color(if is_cur {
                            rgb(ACCENT)
                        } else {
                            rgb(BORDER_SUBTLE)
                        })
                        .text_color(if is_cur {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_SECONDARY)
                        })
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.deck_resize_selected_span(cs, rs, cx);
                        }))
                        .child(format!("{cs}×{rs}"))
                })
                .collect();

            // Concise summary badges for collapsed accordions
            let live_state_summary = {
                let mut parts = Vec::new();
                if let Some(ref b) = widget.bind {
                    parts.push(friendly_binding_label(b));
                }
                if let Some(ref aic) = widget.active_icon {
                    parts.push(format!("active: {}", aic.name));
                } else if widget.active_label.is_some()
                    || widget.active_bg_rgb.is_some()
                    || widget.active_fg_rgb.is_some()
                {
                    parts.push("active style".to_owned());
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            };
            let advanced_summary = {
                let mut parts = Vec::new();
                if let Some(r) = widget.radius_px {
                    parts.push(format!("r{r}"));
                }
                if let Some(b) = widget.border_px
                    && b > 0
                {
                    parts.push(format!("b{b}"));
                }
                parts.push(format!("id: {}", widget.id));
                Some(parts.join(" · "))
            };

            let live_open = self.workspace_ui.deck_live_state_open;
            let adv_open = self.workspace_ui.deck_advanced_open;

            panel = panel
                // --- OPEN BY DEFAULT: Basics (80–90% everyday tasks) ---
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(ACCENT))
                                .child(widget.kind.display_name()),
                        )
                        .child(
                            div()
                                .font_family("Consolas")
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_MUTED))
                                .child(format!("{}×{}", widget.col_span, widget.row_span)),
                        ),
                )
                .child(labeled_input("Label", &self.inputs.widget_label))
                // Default Icon picker inline (non-composite widgets)
                .when(widget.kind != WidgetKind::Composite, |el| {
                    el.child(self.render_default_icon_editor("deck-icon", widget.icon.as_ref(), cx))
                })
                // What It Does (Action) — non-composite widgets
                .when(widget.kind != WidgetKind::Composite, |el| {
                    el.child(self.render_action_builder(
                        "deck-act",
                        action_summary,
                        widget_lua_scripts,
                        cx,
                    ))
                })
                // Composite quick link to Studio
                .when(widget.kind == WidgetKind::Composite, |el| {
                    el.child(
                        div()
                            .pt_1()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(div().text_xs().text_color(rgb(TEXT_SECONDARY)).child(
                                        format!("Custom card · {} elements", widget.nodes.len()),
                                    ))
                                    .child(
                                        action_button("btn-edit-in-studio", "Edit Layout", true)
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                view.edit_selected_composite_in_studio(window, cx);
                                            })),
                                    ),
                            )
                            .when_some(composite_lua_badge, |box_el, badge| {
                                let single_script = composite_lua_scripts.len() == 1;
                                let edit_buttons: Vec<_> = composite_lua_scripts
                                    .iter()
                                    .enumerate()
                                    .map(|(i, script_path)| {
                                        let target = script_path.clone();
                                        let btn_label = if single_script {
                                            "Edit Script".to_owned()
                                        } else {
                                            let short = std::path::Path::new(script_path)
                                                .file_name()
                                                .and_then(|f| f.to_str())
                                                .unwrap_or(script_path.as_str());
                                            format!("Edit {short}")
                                        };
                                        action_button(("composite-edit-lua", i), btn_label, false)
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.open_scripts_modal(Some(target.clone()), cx);
                                            }))
                                    })
                                    .collect();
                                box_el.child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .bg(rgba(0xa855_f71a))
                                        .border_1()
                                        .border_color(rgb(SEMANTIC_LUA))
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_1p5()
                                        .child(ui_icon(
                                            IconName::SquareTerminal,
                                            11.0,
                                            SEMANTIC_LUA,
                                        ))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(SEMANTIC_LUA))
                                                .child(badge),
                                        )
                                        .children(edit_buttons),
                                )
                            }),
                    )
                })
                // Color & Size (Swatches + W×H Span)
                .child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(section_label("Color & Size"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(9.5))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("W"),
                                        )
                                        .child(
                                            icon_step_btn("w-cspan-dec", IconName::Minus).on_click(
                                                cx.listener(|v, _, _, cx| {
                                                    v.deck_step_selected_span(-1, 0, cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .font_family("Consolas")
                                                .text_size(px(10.5))
                                                .child(widget.col_span.to_string()),
                                        )
                                        .child(
                                            icon_step_btn("w-cspan-inc", IconName::Plus).on_click(
                                                cx.listener(|v, _, _, cx| {
                                                    v.deck_step_selected_span(1, 0, cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .pl_1()
                                                .text_size(px(9.5))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("H"),
                                        )
                                        .child(
                                            icon_step_btn("w-rspan-dec", IconName::Minus).on_click(
                                                cx.listener(|v, _, _, cx| {
                                                    v.deck_step_selected_span(0, -1, cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .font_family("Consolas")
                                                .text_size(px(10.5))
                                                .child(widget.row_span.to_string()),
                                        )
                                        .child(
                                            icon_step_btn("w-rspan-inc", IconName::Plus).on_click(
                                                cx.listener(|v, _, _, cx| {
                                                    v.deck_step_selected_span(0, 1, cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                        .child(div().flex().flex_wrap().items_center().gap_1().children(
                            TILE_STYLE_PRESETS.iter().enumerate().map(|(i, preset)| {
                                let p = *preset;
                                div()
                                    .id(("deck-tile-style", i))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(rgb(preset.border_rgb))
                                    .bg(rgb(preset.bg_rgb))
                                    .cursor_pointer()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(preset.fg_rgb))
                                    .hover(|s| s.border_color(rgb(ACCENT)))
                                    .on_click(cx.listener(move |v, _, window, cx| {
                                        v.deck_apply_tile_style_preset(p, window, cx);
                                    }))
                                    .child(preset.label)
                            }),
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .children(preset_swatches),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(span_pills)),
                )
                // Quick Tile Actions + Deploy CTA Row
                .child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .child(
                            action_button("btn-push-scene", "Push to Deck", true).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.push_scene(cx);
                                }),
                            ),
                        )
                        .when(self.scene_dirty, |row| {
                            row.child(
                                action_button("btn-discard-scene", "Discard", false).on_click(
                                    cx.listener(|view, _, window, cx| {
                                        view.discard_local_scene_edits(window, cx);
                                    }),
                                ),
                            )
                        })
                        .child(
                            icon_action_btn(
                                "btn-dup-widget",
                                IconName::Copy,
                                Some("Duplicate".to_owned()),
                                true,
                            )
                            .on_click(cx.listener(
                                |view, _, window, cx| {
                                    view.deck_duplicate_selected_widget(window, cx);
                                },
                            )),
                        )
                        .child({
                            let wid_save = widget.id.clone();
                            icon_action_btn(
                                "btn-save-widget-library",
                                IconName::BookOpen,
                                Some("Save to Library".to_owned()),
                                true,
                            )
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    view.deck_save_widget_to_library(&wid_save, cx);
                                },
                            ))
                        })
                        .child(
                            danger_button("btn-delete-widget", IconName::Delete, "Delete Widget")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.deck_delete_selected_widget(window, cx);
                                })),
                        ),
                )
                // --- COLLAPSED BY DEFAULT: Live Data & Active State ---
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            disclosure_header(
                                "deck-acc-live-state",
                                "Live Data & Active State",
                                live_open,
                                live_state_summary,
                            )
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.deck_live_state_open =
                                    !v.workspace_ui.deck_live_state_open;
                                cx.notify();
                            })),
                        )
                        .when(live_open, |el| {
                            el.child(
                                div()
                                    .p_1p5()
                                    .rounded_md()
                                    .bg(rgb(BG_INSET))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(self.render_binding_picker(
                                        "deck-bind",
                                        widget.bind.as_deref(),
                                        false,
                                        cx,
                                    ))
                                    .when(widget.kind != WidgetKind::Composite, |inner| {
                                        inner.child(
                                            div()
                                                .pt_2()
                                                .border_t_1()
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .child(self.render_active_state_editor(
                                                    "deck-act-state",
                                                    widget.active_icon.as_ref(),
                                                    widget.active_bg_rgb,
                                                    widget.active_fg_rgb,
                                                    false,
                                                    cx,
                                                )),
                                        )
                                    }),
                            )
                        }),
                )
                // --- COLLAPSED BY DEFAULT: Advanced Style & Technical ---
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            disclosure_header(
                                "deck-acc-advanced",
                                "Advanced Style & Technical",
                                adv_open,
                                advanced_summary,
                            )
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.deck_advanced_open =
                                    !v.workspace_ui.deck_advanced_open;
                                cx.notify();
                            })),
                        )
                        .when(adv_open, |el| {
                            el.child(
                                div()
                                    .p_1p5()
                                    .rounded_md()
                                    .bg(rgb(BG_INSET))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1p5()
                                            .child(labeled_input(
                                                "Widget ID",
                                                &self.inputs.widget_id,
                                            ))
                                            .child(labeled_input(
                                                "Sublabel",
                                                &self.inputs.widget_sublabel,
                                            )),
                                    )
                                    .child(kv_row(
                                        "Grid Position",
                                        format!("Col {}, Row {}", widget.col, widget.row),
                                    ))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .child(compact_metric_input(
                                                "BG #Hex",
                                                &self.inputs.widget_bg_hex,
                                            ))
                                            .child(compact_metric_input(
                                                "FG #Hex",
                                                &self.inputs.widget_fg_hex,
                                            ))
                                            .child(compact_metric_input(
                                                "Border #Hex",
                                                &self.inputs.widget_border_hex,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_size(px(9.5))
                                                            .text_color(rgb(TEXT_MUTED))
                                                            .child("Radius"),
                                                    )
                                                    .child(
                                                        icon_step_btn("w-rad-dec", IconName::Minus)
                                                            .on_click(cx.listener(
                                                                |v, _, _, cx| {
                                                                    v.deck_step_widget_radius(
                                                                        -2, cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .font_family("Consolas")
                                                            .text_size(px(10.0))
                                                            .child(
                                                                widget.radius_px.map_or(
                                                                    "Auto".to_owned(),
                                                                    |r| format!("{r}px"),
                                                                ),
                                                            ),
                                                    )
                                                    .child(
                                                        icon_step_btn("w-rad-inc", IconName::Plus)
                                                            .on_click(cx.listener(
                                                                |v, _, _, cx| {
                                                                    v.deck_step_widget_radius(
                                                                        2, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_size(px(9.5))
                                                            .text_color(rgb(TEXT_MUTED))
                                                            .child("Border"),
                                                    )
                                                    .child(
                                                        icon_step_btn("w-brd-dec", IconName::Minus)
                                                            .on_click(cx.listener(
                                                                |v, _, _, cx| {
                                                                    v.deck_step_widget_border(
                                                                        -1, cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .font_family("Consolas")
                                                            .text_size(px(10.0))
                                                            .child(
                                                                widget.border_px.map_or(
                                                                    "Auto".to_owned(),
                                                                    |b| format!("{b}px"),
                                                                ),
                                                            ),
                                                    )
                                                    .child(
                                                        icon_step_btn("w-brd-inc", IconName::Plus)
                                                            .on_click(cx.listener(
                                                                |v, _, _, cx| {
                                                                    v.deck_step_widget_border(
                                                                        1, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .when(supports_value, |inner| {
                                        inner.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_size(px(9.5))
                                                        .text_color(rgb(TEXT_MUTED))
                                                        .child("Value"),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            mini_step_btn("val-m10", "-10%")
                                                                .on_click(cx.listener(
                                                                    |v, _, _, cx| {
                                                                        v.step_selected_value(
                                                                            -10, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            mini_step_btn("val-m5", "-5%")
                                                                .on_click(cx.listener(
                                                                    |v, _, _, cx| {
                                                                        v.step_selected_value(
                                                                            -5, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            mini_step_btn("val-p5", "+5%")
                                                                .on_click(cx.listener(
                                                                    |v, _, _, cx| {
                                                                        v.step_selected_value(
                                                                            5, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            mini_step_btn("val-p10", "+10%")
                                                                .on_click(cx.listener(
                                                                    |v, _, _, cx| {
                                                                        v.step_selected_value(
                                                                            10, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                    })
                                    .child(
                                        div().flex().justify_end().child(
                                            action_button("btn-resync-all", "Resync Deck", false)
                                                .on_click(cx.listener(|view, _, _, cx| {
                                                    view.resync_all_connected(cx);
                                                })),
                                        ),
                                    ),
                            )
                        }),
                );
        } else {
            panel = panel
                .child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(BG_INSET))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .text_xs()
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("Click any tile to edit it, drag to move or swap, or right-click any cell to add widgets."),
                )
                .when(self.scene_dirty, |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                action_button("btn-push-scene-empty", "Push to Deck", true)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.push_scene(cx);
                                    })),
                            )
                            .child(
                                action_button("btn-discard-scene-empty", "Discard", false)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.discard_local_scene_edits(window, cx);
                                    })),
                            ),
                    )
                });
        }

        panel
    }

    // --- Collapsible Hub Pairing & USB Wi-Fi / WSS Provisioning (using gpui-component Input!) ---

    #[allow(clippy::too_many_lines)]
    fn render_pairing_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let port_text = self
            .pairing
            .as_ref()
            .and_then(|p| p.wss_port)
            .map_or_else(|| "Disabled".to_owned(), |p| format!("TCP {p}"));
        let fingerprint_text = self
            .pairing
            .as_ref()
            .and_then(|p| p.cert_sha256_hex.as_deref())
            .map_or_else(|| "—".to_owned(), format_fingerprint_grouped);

        div()
            .pt_2()
            .border_t_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .id("toggle-pairing-card")
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_pairing_expanded(cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(ui_icon(IconName::Network, 12.0, ACCENT))
                            .child(section_label("Wi-Fi & WSS Provisioning")),
                    )
                    .child(ui_icon(
                        if self.pairing_expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        },
                        12.0,
                        TEXT_SECONDARY,
                    )),
            )
            .when(self.pairing_expanded, |el| {
                el.child(kv_row("WSS Port", port_text))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("SHA-256 Leaf Cert Fingerprint"),
                            )
                            .child(
                                div()
                                    .p_1p5()
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .font_family("Consolas")
                                    .text_size(px(9.5))
                                    .text_color(rgb(ACCENT))
                                    .child(fingerprint_text),
                            ),
                    )
                    .child(self.render_provision_net_section(cx))
            })
    }

    #[allow(clippy::too_many_lines)]
    fn render_provision_net_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let wss_active = self.pairing.as_ref().and_then(|p| p.wss_port).is_some();
        let has_suggested_url = self
            .pairing
            .as_ref()
            .is_some_and(|p| !p.suggested_wss_urls.is_empty());

        let usb_devices: Vec<&DeviceSnapshot> = self
            .devices
            .iter()
            .filter(|d| d.connected && d.transport == Some(ActiveTransport::Usb))
            .collect();
        let selected_usb_idx = self
            .provision
            .selected_usb_device_id
            .as_deref()
            .and_then(|id| usb_devices.iter().position(|d| d.device_id == id))
            .or_else(|| (!usb_devices.is_empty()).then_some(0));
        let selected_usb = selected_usb_idx.and_then(|idx| usb_devices.get(idx).copied());

        let usb_pill = if let (Some(idx), Some(dev)) = (selected_usb_idx, selected_usb) {
            let can_cycle = usb_devices.len() > 1;
            let label = if can_cycle {
                format!(
                    "USB · {} ({}/{})",
                    dev.device_id,
                    idx + 1,
                    usb_devices.len()
                )
            } else {
                format!("USB · {}", dev.device_id)
            };
            div()
                .id("provision-usb-target-pill")
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(rgba(0x38bd_f818))
                .border_1()
                .border_color(rgb(ACCENT))
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(ACCENT))
                .when(can_cycle, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.cycle_provision_usb_device(cx);
                        }))
                        .child(ui_icon(IconName::RotateCw, 10.0, ACCENT))
                })
                .child(label)
        } else {
            div()
                .id("provision-usb-target-pill")
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(rgba(0xf59e_0b18))
                .border_1()
                .border_color(rgb(SEMANTIC_WARN))
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(SEMANTIC_WARN))
                .child("No USB deck")
        };

        let can_submit = wss_active
            && selected_usb.is_some()
            && !self.provision.submitting
            && !self.in_flight.mutation;

        let ssid_len = self.provision.wifi_ssid.len();
        let pass_len = self.provision.wifi_pass.len();
        let url_len = self.provision.hub_wss_url.len();

        let disabled_hint: Option<(u32, &'static str)> = if !wss_active {
            Some((
                SEMANTIC_WARN,
                "Start openplaten-hub with --wss-bind to enable Wi-Fi & WSS provisioning.",
            ))
        } else if selected_usb.is_none() {
            Some((
                TEXT_SECONDARY,
                "Connect a deck over USB to push Wi-Fi & WSS credentials.",
            ))
        } else {
            None
        };

        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Push Over USB"),
                    )
                    .child(usb_pill),
            )
            // SSID Input
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(9.5))
                            .child(div().text_color(rgb(TEXT_SECONDARY)).child("Wi-Fi SSID"))
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(format!("{ssid_len}/{MAX_WIFI_SSID_LEN} B")),
                            ),
                    )
                    .child(Input::new(&self.inputs.prov_ssid).xsmall()),
            )
            // Password Input (native gpui-component masked Input + mask_toggle eye icon!)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(9.5))
                            .child(
                                div()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("Wi-Fi Password"),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(format!("{pass_len}/{MAX_WIFI_PASS_LEN} B")),
                            ),
                    )
                    .child(Input::new(&self.inputs.prov_pass).xsmall().mask_toggle()),
            )
            // Hub WSS URL Input + Reset Auto
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(9.5))
                            .child(
                                div()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("Hub wss:// URL"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .when(
                                        self.provision.wss_url_custom && has_suggested_url,
                                        |el| {
                                            el.child(
                                                div()
                                                    .id("provision-reset-wss-auto")
                                                    .cursor_pointer()
                                                    .text_color(rgb(ACCENT))
                                                    .on_click(cx.listener(|view, _, window, cx| {
                                                        view.reset_provision_wss_url(window, cx);
                                                    }))
                                                    .child("Reset Auto"),
                                            )
                                        },
                                    )
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_color(rgb(TEXT_MUTED))
                                            .child(format!("{url_len}/{MAX_HUB_WSS_URL_LEN} B")),
                                    ),
                            ),
                    )
                    .child(Input::new(&self.inputs.prov_wss_url).xsmall()),
            )
            .when_some(disabled_hint, |el, (color, text)| {
                el.child(div().text_xs().text_color(rgb(color)).child(text))
            })
            .child(
                div()
                    .id("btn-push-provision-net")
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if can_submit {
                        rgb(ACCENT_CTA)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if can_submit {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if can_submit {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .when(can_submit, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(rgb(0x1d_4e_d8)))
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.submit_provision_net(window, cx);
                            }))
                    })
                    .child(if self.provision.submitting {
                        "Pushing Wi-Fi & WSS..."
                    } else {
                        "Push Wi-Fi & WSS (USB)"
                    }),
            )
    }

    // --- Sleek 30px Collapsed Devices & USB Wi-Fi Status Footer Bar ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_devices_footer_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let first_dev = self
            .first_connected_device()
            .or_else(|| self.devices.first());
        let (dot_color, status_text) = if let Some(dev) = first_dev {
            let dot = if dev.connected {
                SEMANTIC_SUCCESS
            } else {
                TEXT_MUTED
            };
            let transport = dev
                .transport
                .map_or("Offline", ActiveTransport::badge_label);
            let port = dev
                .port_name
                .as_deref()
                .map_or(String::new(), |p| format!(" {p}"));
            let res = match (dev.screen_w, dev.screen_h) {
                (Some(w), Some(h)) => format!(" · {w}×{h}"),
                _ => String::new(),
            };
            let rev = dev
                .applied_scene_rev
                .map_or(String::new(), |r| format!(" · rev {r}"));
            (dot, format!("{transport}{port}{res}{rev}"))
        } else {
            (TEXT_MUTED, "No deck connected".to_owned())
        };

        div()
            .h(px(30.0))
            .flex_shrink_0()
            .px_2p5()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().size(px(7.0)).rounded_full().bg(rgb(dot_color)))
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(status_text),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("footer-wifi-setup-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .bg(rgb(BG_ELEVATED))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(TEXT_SECONDARY))
                            .hover(|s| {
                                s.border_color(rgb(BORDER_STRONG))
                                    .text_color(rgb(TEXT_PRIMARY))
                            })
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.devices_drawer_open = true;
                                v.pairing_expanded = true;
                                cx.notify();
                            }))
                            .child(ui_icon(IconName::Network, 11.0, ACCENT))
                            .child("Wi-Fi Setup"),
                    )
                    .child(
                        div()
                            .id("footer-flash-firmware-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(if self.flash_modal.open {
                                rgb(ACCENT)
                            } else {
                                rgb(BORDER_SUBTLE)
                            })
                            .bg(if self.flash_modal.open {
                                rgba(0x38bd_f81e)
                            } else {
                                rgb(BG_ELEVATED)
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if self.flash_modal.open {
                                rgb(ACCENT)
                            } else {
                                rgb(TEXT_SECONDARY)
                            })
                            .hover(|s| {
                                s.border_color(rgb(BORDER_STRONG))
                                    .text_color(rgb(TEXT_PRIMARY))
                            })
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.open_flash_modal(window, cx);
                            }))
                            .child(ui_icon(IconName::Cpu, 11.0, ACCENT))
                            .child("Flash Firmware"),
                    )
                    .child(
                        div()
                            .id("footer-devices-expand-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .bg(rgb(BG_ELEVATED))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(TEXT_PRIMARY))
                            .hover(|s| s.border_color(rgb(ACCENT)))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.devices_drawer_open = true;
                                cx.notify();
                            }))
                            .child(format!("Devices ({})", self.devices.len()))
                            .child(ui_icon(IconName::ChevronUp, 11.0, TEXT_SECONDARY)),
                    ),
            )
    }

    // --- Bottom Expanded Paired Devices & USB Wi-Fi Setup Drawer ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_devices_strip(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let cards: Vec<_> = self
            .devices
            .iter()
            .enumerate()
            .map(|(idx, dev)| Self::render_device_card(idx, dev, cx))
            .collect();

        div()
            .h(px(layout.deck_bottom_h))
            .flex_shrink_0()
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap_1p5()
            .overflow_hidden()
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(format!("Devices ({})", self.devices.len())),
                            )
                            .child(
                                div()
                                    .id("drawer-wifi-toggle")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(10.0))
                                    .bg(if self.pairing_expanded {
                                        rgba(0x38bd_f81e)
                                    } else {
                                        rgb(BG_ELEVATED)
                                    })
                                    .border_color(if self.pairing_expanded {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(BORDER_SUBTLE)
                                    })
                                    .text_color(if self.pairing_expanded {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.toggle_pairing_expanded(cx);
                                    }))
                                    .child(ui_icon(IconName::Network, 11.0, ACCENT))
                                    .child("Wi-Fi Setup"),
                            )
                            .child(
                                div()
                                    .id("drawer-flash-firmware-btn")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(10.0))
                                    .bg(if self.flash_modal.open {
                                        rgba(0x38bd_f81e)
                                    } else {
                                        rgb(BG_ELEVATED)
                                    })
                                    .border_color(if self.flash_modal.open {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(BORDER_SUBTLE)
                                    })
                                    .text_color(if self.flash_modal.open {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .hover(|s| {
                                        s.border_color(rgb(BORDER_STRONG))
                                            .text_color(rgb(TEXT_PRIMARY))
                                    })
                                    .on_click(cx.listener(|v, _, window, cx| {
                                        v.open_flash_modal(window, cx);
                                    }))
                                    .child(ui_icon(IconName::Cpu, 11.0, ACCENT))
                                    .child("Flash Firmware"),
                            ),
                    )
                    .child(
                        div()
                            .id("drawer-devices-collapse")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .bg(rgb(BG_ELEVATED))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.devices_drawer_open = false;
                                cx.notify();
                            }))
                            .child("Hide")
                            .child(ui_icon(IconName::ChevronDown, 11.0, TEXT_SECONDARY)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("deck-devices-scroll")
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.deck_devices_scroll)
                            .pr_0p5()
                            .pb_1()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(if cards.is_empty() {
                                div()
                                    .p_2()
                                    .rounded_md()
                                    .bg(rgb(BG_INSET))
                                    .text_xs()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("No decks connected yet. Plug your deck into USB or connect over Wi-Fi.")
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(cards)
                                    .into_any_element()
                            })
                            .when(self.pairing_expanded, |el| {
                                el.child(self.render_pairing_card(cx))
                            }),
                    )
                    .child(render_draggable_scrollbar_rail(
                        "rail-deck-devices",
                        self.deck_devices_scroll.clone(),
                        self.is_scrollbar_dragging("rail-deck-devices"),
                        |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                        cx,
                    )),
            )
    }

    #[allow(clippy::too_many_lines)]
    fn render_device_card(idx: usize, dev: &DeviceSnapshot, cx: &mut Context<Self>) -> Div {
        let transport_label = if dev.connected {
            dev.transport.unwrap_or(ActiveTransport::None).badge_label()
        } else {
            "OFFLINE"
        };
        let transport_color = match (dev.connected, dev.transport) {
            (true, Some(ActiveTransport::Usb)) => ACCENT,
            (true, Some(ActiveTransport::Wifi)) => SEMANTIC_SUCCESS,
            _ => TEXT_MUTED,
        };

        let port = dev.port_name.as_deref().unwrap_or("—");
        let fw = dev.fw_version.as_deref().unwrap_or("—");
        let res = match (dev.screen_w, dev.screen_h) {
            (Some(w), Some(h)) => format!("{w}×{h}"),
            _ => "—".to_owned(),
        };
        let rev = dev
            .applied_scene_rev
            .map_or_else(|| "—".to_owned(), |r| format!("rev {r}"));

        let telemetry_line = dev.latest_telemetry.as_ref().map_or_else(
            || "Telemetry: awaiting first frame".to_owned(),
            |t| {
                let sram = format_bytes_human(t.free_internal_sram_bytes);
                let psram = format_bytes_human(t.free_psram_bytes);
                let rssi = t
                    .wifi_rssi_dbm
                    .map_or_else(|| "—".to_owned(), |dbm| format!("{dbm} dBm"));
                format!(
                    "SRAM {sram} · PSRAM {psram} · Underruns {} · RSSI {rssi}",
                    t.rgb_underrun_count
                )
            },
        );
        let has_underruns = dev
            .latest_telemetry
            .as_ref()
            .is_some_and(|t| t.rgb_underrun_count > 0);

        let latency_line = format!(
            "p50/p95/p99: {} · Events: {} (dedup {}) · Errs: {}/{}",
            format_latency_ms(&dev.latency),
            dev.events_processed,
            dev.events_deduplicated,
            dev.framing_errors,
            dev.protocol_errors
        );

        let dev_id_resync = dev.device_id.clone();
        let dev_id_release = dev.device_id.clone();
        let dev_id_reclaim = dev.device_id.clone();

        div()
            .min_w(px(330.0))
            .flex_1()
            .p_2p5()
            .rounded_md()
            .bg(rgb(BG_ELEVATED))
            .border_1()
            .border_color(if dev.connected {
                rgb(BORDER_STRONG)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(div().size(px(7.0)).rounded_full().bg(rgb(if dev.connected {
                                SEMANTIC_SUCCESS
                            } else {
                                TEXT_MUTED
                            })))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(dev.name.clone()),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(dev.device_id.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(dev.serial_released, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgba(0xf59e_0b1c))
                                        .text_size(px(9.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(SEMANTIC_WARN))
                                        .child("COM RELEASED"),
                                )
                            })
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .border_1()
                                    .border_color(rgb(transport_color))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(transport_color))
                                    .child(transport_label),
                            ),
                    ),
            )
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_SECONDARY))
                    .child(format!("Port {port} · FW {fw} · {res} · {rev}")),
            )
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .text_color(if has_underruns {
                        rgb(SEMANTIC_DANGER)
                    } else {
                        rgb(ACCENT)
                    })
                    .child(telemetry_line),
            )
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(9.5))
                    .text_color(rgb(TEXT_MUTED))
                    .child(latency_line),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .pt_0p5()
                    .child(
                        action_button(("dev-resync", idx), "Resync", false).on_click(cx.listener(
                            move |view, _, _, cx| {
                                view.resync_device(dev_id_resync.clone(), cx);
                            },
                        )),
                    )
                    .child(
                        action_button(("dev-release", idx), "Release COM", false).on_click(
                            cx.listener(move |view, _, _, cx| {
                                view.release_device_serial(dev_id_release.clone(), cx);
                            }),
                        ),
                    )
                    .child(
                        action_button(("dev-reclaim", idx), "Reclaim COM", false).on_click(
                            cx.listener(move |view, _, _, cx| {
                                view.reclaim_device_serial(dev_id_reclaim.clone(), cx);
                            }),
                        ),
                    ),
            )
    }

    // --- Centered Native ESP32-S3 Firmware Flasher Modal Overlay ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_flash_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.flash_modal.open {
            return None;
        }

        let is_active = self.flash_modal.is_active();
        let matched_hub_id = self.flash_matched_hub_device_id();
        let valid_plan = self
            .flash_modal
            .parsed_plan
            .as_ref()
            .and_then(|res| res.as_ref().ok());
        let can_flash =
            !is_active && self.flash_modal.selected_port.is_some() && valid_plan.is_some();

        let port_chips: Vec<_> = self
            .flash_modal
            .ports
            .iter()
            .enumerate()
            .map(|(idx, port)| {
                let is_sel = self
                    .flash_modal
                    .selected_port
                    .as_deref()
                    .is_some_and(|sel| sel.eq_ignore_ascii_case(&port.port_name));
                let port_name = port.port_name.clone();
                let dot_color = if port.is_espressif {
                    SEMANTIC_SUCCESS
                } else if port.vid.is_some() {
                    ACCENT
                } else {
                    TEXT_MUTED
                };

                div()
                    .id(("flash-port-chip", idx))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(10.5))
                    .font_weight(if is_sel {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_sel {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if is_sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .when(!is_active, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.flash_select_port(port_name.clone(), cx);
                            }))
                    })
                    .child(div().size(px(6.0)).rounded_full().bg(rgb(dot_color)))
                    .child(port.label.clone())
            })
            .collect();

        let build_chips: Vec<_> = self
            .flash_modal
            .detected_builds
            .iter()
            .enumerate()
            .map(|(idx, path)| {
                let path_str = path.display().to_string();
                let is_sel = self.flash_modal.firmware_path.trim() == path_str.as_str();
                let chip_label = firmware_build_chip_label(path);
                let path_clone = path.clone();

                div()
                    .id(("flash-build-chip", idx))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if is_sel {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .when(!is_active, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.flash_select_firmware_path(&path_clone, window, cx);
                            }))
                    })
                    .child(ui_icon(IconName::FolderOpen, 10.5, ACCENT))
                    .child(chip_label)
            })
            .collect();

        let baud_chips: Vec<_> = FLASH_BAUD_OPTIONS
            .iter()
            .enumerate()
            .map(|(idx, &baud)| {
                let is_sel = self.flash_modal.baud == baud;
                div()
                    .id(("flash-baud-chip", idx))
                    .px_2p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .font_family("Consolas")
                    .text_size(px(10.5))
                    .font_weight(if is_sel {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_sel {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if is_sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .when(!is_active, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.flash_select_baud(baud, cx);
                            }))
                    })
                    .child(format!("{baud}"))
            })
            .collect();

        let plan_summary_pill = match &self.flash_modal.parsed_plan {
            Some(Ok(plan)) => {
                let mb = (plan.total_bytes as f64) / (1024.0 * 1024.0);
                let size_text = if mb >= 0.1 {
                    format!("{mb:.2} MB")
                } else {
                    format_bytes_human(u32::try_from(plan.total_bytes).unwrap_or(u32::MAX))
                };
                let seg_word = if plan.segments.len() == 1 {
                    "segment"
                } else {
                    "segments"
                };
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgba(0x22c5_5e18))
                    .border_1()
                    .border_color(rgb(SEMANTIC_SUCCESS))
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(SEMANTIC_SUCCESS))
                    .child(format!("{} {seg_word} · {size_text}", plan.segments.len()))
            }
            Some(Err(err)) => div()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(rgba(0xef44_4418))
                .border_1()
                .border_color(rgb(SEMANTIC_DANGER))
                .text_size(px(10.0))
                .text_color(rgb(SEMANTIC_DANGER))
                .child(err.clone()),
            None => div()
                .text_size(px(10.0))
                .text_color(rgb(TEXT_MUTED))
                .child("Select a build or paste a path"),
        };

        let segment_pills: Vec<_> = valid_plan.map_or_else(Vec::new, |plan| {
            plan.segments
                .iter()
                .map(|seg| {
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(rgb(BG_INSET))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .font_family("Consolas")
                        .text_size(px(9.5))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(format!(
                            "0x{:x} {} ({})",
                            seg.offset,
                            seg.label,
                            format_bytes_human(u32::try_from(seg.bytes.len()).unwrap_or(u32::MAX))
                        ))
                })
                .collect()
        });

        let progress_ratio = self.flash_modal.progress_fraction();
        let progress_pct = (progress_ratio * 100.0).round() as u32;
        let bar_color = match self.flash_modal.phase {
            FlashPhase::Succeeded => SEMANTIC_SUCCESS,
            FlashPhase::Failed => SEMANTIC_DANGER,
            FlashPhase::ReleasingSerial | FlashPhase::ReclaimingSerial => SEMANTIC_WARN,
            _ => ACCENT,
        };

        let log_rows: Vec<_> = if self.flash_modal.logs.is_empty() {
            vec![
                div()
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_MUTED))
                    .child("Idle — select COM port and firmware build, then click Flash ESP32-S3."),
            ]
        } else {
            self.flash_modal
                .logs
                .iter()
                .map(|line| {
                    let color = if line.starts_with("ERROR:") {
                        SEMANTIC_DANGER
                    } else if line.starts_with("Flashed ")
                        || line.starts_with("Connected:")
                        || line.starts_with("Paired '")
                    {
                        SEMANTIC_SUCCESS
                    } else {
                        TEXT_SECONDARY
                    };
                    div()
                        .font_family("Consolas")
                        .text_size(px(10.0))
                        .text_color(rgb(color))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(line.clone())
                })
                .collect()
        };

        let auto_pair = self.flash_modal.auto_pair_new_device;

        Some(
            div()
                .id("flash-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x0508_0dcc))
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .on_click(cx.listener(|view, _, window, cx| {
                    if !view.flash_modal.is_active() {
                        view.close_flash_modal(window, cx);
                    }
                }))
                .child(
                    div()
                        .id("flash-modal-card")
                        .w(px(620.0))
                        .max_w_full()
                        .p_4()
                        .rounded_lg()
                        .bg(rgb(BG_SURFACE))
                        .border_1()
                        .border_color(rgb(BORDER_STRONG))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Header row
                        .child(
                            div()
                                .pb_2()
                                .border_b_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(ui_icon(IconName::Cpu, 16.0, ACCENT))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(TEXT_PRIMARY))
                                                .child("Flash ESP32-S3 Firmware"),
                                        )
                                        .when_some(
                                            self.flash_modal.chip_badge.as_ref(),
                                            |el, badge| {
                                                el.child(
                                                    div()
                                                        .px_2()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(rgba(0x22c5_5e18))
                                                        .border_1()
                                                        .border_color(rgb(SEMANTIC_SUCCESS))
                                                        .font_family("Consolas")
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(rgb(SEMANTIC_SUCCESS))
                                                        .child(badge.clone()),
                                                )
                                            },
                                        ),
                                )
                                .child(
                                    div()
                                        .id("flash-modal-close-x")
                                        .p_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .bg(rgb(BG_ELEVATED))
                                        .when(!is_active, |el| {
                                            el.cursor_pointer()
                                                .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                                                .on_click(cx.listener(|view, _, window, cx| {
                                                    view.close_flash_modal(window, cx);
                                                }))
                                        })
                                        .child(ui_icon(
                                            IconName::Close,
                                            12.0,
                                            if is_active {
                                                TEXT_MUTED
                                            } else {
                                                TEXT_SECONDARY
                                            },
                                        )),
                                ),
                        )
                        // Section 1: Serial Port Picker
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(section_label("Serial Port"))
                                        .child(
                                            div()
                                                .id("flash-scan-ports-btn")
                                                .px_2()
                                                .py_0p5()
                                                .rounded_sm()
                                                .border_1()
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .bg(rgb(BG_ELEVATED))
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .text_size(px(10.0))
                                                .text_color(if is_active {
                                                    rgb(TEXT_MUTED)
                                                } else {
                                                    rgb(TEXT_PRIMARY)
                                                })
                                                .when(!is_active, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| s.border_color(rgb(ACCENT)))
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            view.flash_scan_ports(cx);
                                                        }))
                                                })
                                                .child(ui_icon(
                                                    IconName::RefreshCw,
                                                    10.5,
                                                    if is_active { TEXT_MUTED } else { ACCENT },
                                                ))
                                                .child("Scan Ports"),
                                        ),
                                )
                                .child(if port_chips.is_empty() {
                                    div()
                                        .p_2()
                                        .rounded_md()
                                        .bg(rgb(BG_INSET))
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .text_xs()
                                        .text_color(rgb(SEMANTIC_WARN))
                                        .child("No serial ports detected. Plug in your ESP32-S3 over USB and click Scan Ports.")
                                        .into_any_element()
                                } else {
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .children(port_chips)
                                        .into_any_element()
                                })
                                .when_some(matched_hub_id, |el, dev_id| {
                                    el.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(10.0))
                                            .text_color(rgb(ACCENT))
                                            .child(ui_icon(IconName::Info, 11.0, ACCENT))
                                            .child(format!(
                                                "Paired Hub device '{dev_id}' will auto-release COM before flashing and reclaim afterwards."
                                            )),
                                    )
                                }),
                        )
                        // Section 2: Firmware Image Selector
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(section_label("Firmware Image"))
                                        .child(plan_summary_pill),
                                )
                                .when(!build_chips.is_empty(), |el| {
                                    el.child(div().flex().flex_wrap().gap_1().children(build_chips))
                                })
                                .child(Input::new(&self.inputs.flash_path).xsmall())
                                .when(!segment_pills.is_empty(), |el| {
                                    let app_only_offset = valid_plan.and_then(|plan| {
                                        (plan.segments.len() == 1 && plan.segments[0].offset != 0)
                                            .then_some(plan.segments[0].offset)
                                    });
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_1()
                                            .children(segment_pills)
                                            .when_some(app_only_offset, |row, offset| {
                                                row.child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(rgba(0x22c5_5e18))
                                                        .border_1()
                                                        .border_color(rgb(SEMANTIC_SUCCESS))
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(rgb(SEMANTIC_SUCCESS))
                                                        .child(format!(
                                                            "App-only @ 0x{offset:x} (preserves NVS & Wi-Fi)"
                                                        )),
                                                )
                                            }),
                                    )
                                }),
                        )
                        // Section 3: Baud Rate Selector
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(section_label("Flash Baud Rate"))
                                .child(div().flex().items_center().gap_1().children(baud_chips)),
                        )
                        // Section 3b: Auto-pair new device toggle
                        .child(
                            div()
                                .id("flash-auto-pair-toggle")
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .border_1()
                                .bg(if auto_pair {
                                    rgba(0x38bd_f814)
                                } else {
                                    rgb(BG_ELEVATED)
                                })
                                .border_color(if auto_pair {
                                    rgb(ACCENT)
                                } else {
                                    rgb(BORDER_SUBTLE)
                                })
                                .flex()
                                .items_start()
                                .gap_2()
                                .when(!is_active, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.flash_toggle_auto_pair(cx);
                                        }))
                                })
                                .child(
                                    div()
                                        .mt(px(1.5))
                                        .size(px(14.0))
                                        .flex_shrink_0()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(if auto_pair {
                                            rgb(ACCENT)
                                        } else {
                                            rgb(BORDER_STRONG)
                                        })
                                        .bg(if auto_pair {
                                            rgb(ACCENT)
                                        } else {
                                            rgb(BG_INSET)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(auto_pair, |el| {
                                            el.child(ui_icon(IconName::CircleCheck, 10.5, BG_VOID))
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_active {
                                                    rgb(TEXT_MUTED)
                                                } else {
                                                    rgb(TEXT_PRIMARY)
                                                })
                                                .child("Auto-pair new device (write unique PSK to NVS if unpaired)"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("Preserves existing Wi-Fi & pairing on already-paired decks"),
                                        ),
                                ),
                        )
                        // Section 4: Live Progress & 5-Line Status Log
                        .child(
                            div()
                                .p_2p5()
                                .rounded_md()
                                .bg(rgb(BG_INSET))
                                .border_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(match self.flash_modal.phase {
                                                    FlashPhase::Succeeded => rgb(SEMANTIC_SUCCESS),
                                                    FlashPhase::Failed => rgb(SEMANTIC_DANGER),
                                                    _ => rgb(TEXT_PRIMARY),
                                                })
                                                .child(self.flash_modal.phase_label()),
                                        )
                                        .child(
                                            div()
                                                .font_family("Consolas")
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(bar_color))
                                                .child(format!("{progress_pct}%")),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(8.0))
                                        .rounded_full()
                                        .bg(rgb(BG_ELEVATED))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(relative(progress_ratio))
                                                .bg(rgb(bar_color)),
                                        ),
                                )
                                .child(
                                    div()
                                        .pt_1()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .children(log_rows),
                                ),
                        )
                        // Footer Actions
                        .child(
                            div()
                                .pt_1()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(if is_active {
                                            rgb(SEMANTIC_WARN)
                                        } else {
                                            rgb(TEXT_MUTED)
                                        })
                                        .child(if is_active {
                                            "Flashing in progress — do not unplug USB or close window."
                                        } else {
                                            "Native espflash stub · Auto-resets ESP32-S3 after write."
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .id("flash-modal-close-btn")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .bg(rgb(BG_ELEVATED))
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_active {
                                                    rgb(TEXT_MUTED)
                                                } else {
                                                    rgb(TEXT_PRIMARY)
                                                })
                                                .when(!is_active, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| {
                                                            s.border_color(rgb(BORDER_STRONG))
                                                        })
                                                        .on_click(cx.listener(
                                                            |view, _, window, cx| {
                                                                view.close_flash_modal(window, cx);
                                                            },
                                                        ))
                                                })
                                                .child("Close"),
                                        )
                                        .child(
                                            div()
                                                .id("flash-modal-start-btn")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .border_1()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .bg(if can_flash {
                                                    rgb(ACCENT_CTA)
                                                } else {
                                                    rgb(BG_ELEVATED)
                                                })
                                                .border_color(if can_flash {
                                                    rgb(ACCENT)
                                                } else {
                                                    rgb(BORDER_SUBTLE)
                                                })
                                                .text_color(if can_flash {
                                                    rgb(TEXT_PRIMARY)
                                                } else {
                                                    rgb(TEXT_MUTED)
                                                })
                                                .when(can_flash, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| s.bg(rgb(0x1d_4e_d8)))
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            view.start_firmware_flash(cx);
                                                        }))
                                                })
                                                .child(ui_icon(
                                                    IconName::Cpu,
                                                    12.0,
                                                    if can_flash {
                                                        TEXT_PRIMARY
                                                    } else {
                                                        TEXT_MUTED
                                                    },
                                                ))
                                                .child(if is_active {
                                                    "Flashing..."
                                                } else {
                                                    "Flash ESP32-S3"
                                                }),
                                        ),
                                ),
                        ),
                ),
        )
    }
}

// --- Proportional Deck Canvas Widget Tile Renderer (with Live Data & LVGL Radius/Border) ---

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn render_widget_tile(
    idx: usize,
    widget: &WidgetDef,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    card_width_px: f32,
    card_height_px: f32,
    scale: f32,
    selected: bool,
    is_shrink_blocker: bool,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
    asset_source: &HubIconAssetSource,
) -> gpui::Stateful<Div> {
    let surface_rgb = if preview_active {
        widget.active_bg_rgb.or(widget.bg_rgb)
    } else {
        widget.bg_rgb
    };
    let ink_rgb = if preview_active {
        widget.active_fg_rgb.or(widget.fg_rgb)
    } else {
        widget.fg_rgb
    };

    let live_text = live_ctx.and_then(|ctx| {
        widget
            .bind
            .as_deref()
            .and_then(|b| resolve_live_binding_text(b, ctx.live, ctx.device))
    });
    let live_ratio = live_ctx.and_then(|ctx| {
        widget
            .bind
            .as_deref()
            .and_then(|b| resolve_live_binding_permille(b, ctx.live))
            .map(|pm| (f32::from(pm.clamp(0, 1000) as u16) / 1000.0).clamp(0.0, 1.0))
    });

    let eff_label = if preview_active {
        widget
            .active_label
            .clone()
            .unwrap_or_else(|| widget.label.clone())
    } else {
        widget.label.clone()
    };
    let eff_icon = if preview_active {
        widget.active_icon.as_ref().or(widget.icon.as_ref())
    } else {
        widget.icon.as_ref()
    };

    let bg_color = surface_rgb.unwrap_or(0x001E_293B) & MAX_RGB_COLOR;
    let fg_color = ink_rgb.unwrap_or(0x00F8_FAFC) & MAX_RGB_COLOR;
    let fill_ratio = live_ratio.unwrap_or_else(|| compute_value_ratio(widget));

    let is_composite = widget.kind == WidgetKind::Composite;
    let border_color = if is_shrink_blocker {
        SEMANTIC_WARN
    } else if selected {
        ACCENT
    } else {
        widget.border_rgb.unwrap_or(0x002A_3A54) & MAX_RGB_COLOR
    };
    let radius_px = widget
        .radius_px
        .map_or(8.0 * scale.clamp(0.5, 1.2), |r| f32::from(r) * scale);

    let mut tile = div()
        .id(("deck-widget", idx))
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .when(!is_composite, gpui::Styled::p_1p5)
        .rounded(px(radius_px))
        .bg(rgb(bg_color))
        .border_2()
        .border_color(rgb(border_color))
        .cursor_grab()
        .overflow_hidden()
        .flex()
        .flex_col()
        .justify_between();

    match widget.kind {
        WidgetKind::Button => {
            let shown_label = live_text.unwrap_or(eff_label);
            tile = tile
                .items_center()
                .justify_center()
                .gap_1()
                .when_some(eff_icon, |el, spec| {
                    el.child(render_lucide_icon(
                        spec,
                        28.0,
                        scale,
                        fg_color,
                        asset_source,
                    ))
                })
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(fg_color))
                        .child(shown_label),
                )
                .when_some(widget.sublabel.as_ref(), |el, sub| {
                    el.child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(sub.clone()),
                    )
                });
        }
        WidgetKind::Slider => {
            let is_vertical = widget.row_span > widget.col_span;
            let pct_str = live_ratio
                .map(|r| format!("{}%", (r * 100.0).round() as i32))
                .or_else(|| widget.sublabel.clone());
            tile = tile
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .when_some(eff_icon, |el, spec| {
                                    el.child(render_lucide_icon(
                                        spec,
                                        18.0,
                                        scale,
                                        fg_color,
                                        asset_source,
                                    ))
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child(eff_label),
                                ),
                        )
                        .when_some(pct_str, |el, sub| {
                            el.child(
                                div()
                                    .font_family("Consolas")
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(fg_color))
                                    .child(sub),
                            )
                        }),
                )
                .child(if is_vertical {
                    let track_h = (h - 38.0).max(20.0);
                    let fill_h = (track_h * fill_ratio).clamp(4.0, track_h);
                    div()
                        .flex_1()
                        .flex()
                        .items_end()
                        .justify_center()
                        .pt_1()
                        .child(
                            div()
                                .w(px(16.0))
                                .h(px(track_h))
                                .rounded_full()
                                .bg(rgb(BG_INSET))
                                .border_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .flex_col()
                                .justify_end()
                                .overflow_hidden()
                                .child(div().w_full().h(px(fill_h)).bg(rgb(fg_color))),
                        )
                } else {
                    let track_w = (w - 16.0).max(20.0);
                    let fill_w = (track_w * fill_ratio).clamp(4.0, track_w);
                    div()
                        .w(px(track_w))
                        .h(px(10.0))
                        .rounded_full()
                        .bg(rgb(BG_INSET))
                        .overflow_hidden()
                        .child(div().h_full().w(px(fill_w)).bg(rgb(fg_color)))
                });
        }
        WidgetKind::Gauge => {
            let track_w = (w - 16.0).max(20.0);
            let fill_w = (track_w * fill_ratio).clamp(2.0, track_w);
            let readout = live_text
                .or_else(|| widget.sublabel.clone())
                .unwrap_or_else(|| format!("{}%", (fill_ratio * 100.0).round() as i32));
            tile = tile
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .when_some(eff_icon, |el, spec| {
                                    el.child(render_lucide_icon(
                                        spec,
                                        18.0,
                                        scale,
                                        fg_color,
                                        asset_source,
                                    ))
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child(eff_label),
                                ),
                        )
                        .child(
                            div()
                                .font_family("Consolas")
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(fg_color))
                                .child(readout),
                        ),
                )
                .child(
                    div()
                        .w(px(track_w))
                        .h(px(8.0))
                        .rounded_full()
                        .bg(rgb(BG_INSET))
                        .overflow_hidden()
                        .child(div().h_full().w(px(fill_w)).bg(rgb(fg_color))),
                );
        }
        WidgetKind::Clock => {
            let clock_val = live_text
                .or_else(|| widget.sublabel.clone())
                .unwrap_or_else(local_clock_hh_mm);
            tile = tile
                .items_center()
                .justify_center()
                .gap_0p5()
                .when_some(eff_icon, |el, spec| {
                    el.child(render_lucide_icon(
                        spec,
                        22.0,
                        scale,
                        fg_color,
                        asset_source,
                    ))
                })
                .child(
                    div()
                        .font_family("Consolas")
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(fg_color))
                        .child(clock_val),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(eff_label),
                );
        }
        WidgetKind::MediaCard => {
            let title_text = live_ctx
                .and_then(|c| c.live.media.title.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(eff_label);
            let artist_text = live_ctx
                .and_then(|c| c.live.media.artist.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| widget.sublabel.clone());
            tile = tile
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .when_some(eff_icon, |el, spec| {
                            el.child(render_lucide_icon(spec, 18.0, scale, ACCENT, asset_source))
                        })
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(ACCENT))
                                .child("MEDIA"),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(fg_color))
                        .child(title_text),
                )
                .when_some(artist_text, |el, sub| {
                    el.child(div().text_xs().text_color(rgb(TEXT_SECONDARY)).child(sub))
                });
        }
        WidgetKind::Composite => {
            tile = tile.child(render_composite_tree_readonly(
                &widget.nodes,
                card_width_px,
                card_height_px,
                scale,
                fg_color,
                preview_active,
                live_ctx,
                asset_source,
            ));
        }
    }

    let has_active_override = widget.active_icon.is_some()
        || widget.active_label.is_some()
        || widget.active_bg_rgb.is_some()
        || widget.active_fg_rgb.is_some();
    if preview_active && has_active_override {
        tile = tile.child(
            div()
                .absolute()
                .top(px(4.0))
                .right(px(4.0))
                .size(px(7.0))
                .rounded_full()
                .bg(rgb(SEMANTIC_WARN))
                .border_1()
                .border_color(rgb(BG_VOID)),
        );
    }

    tile
}
