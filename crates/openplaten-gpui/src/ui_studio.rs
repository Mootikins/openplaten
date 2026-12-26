//! Meta-Widget Studio UI rendering: Plain-English Palette + Editable Starter Library,
//! Clean Toolbar (`Save & Apply to Deck`, `Add to Deck`, `</> Lua Code` toggle),
//! Clickable Breadcrumb Bar, Real Hardware Pixel Fidelity & Overflow Detection,
//! Interactive Live Stage & 3-Zone Drop Node Tree (both with Right-Click Context Menus),
//! Collapsible Resizable Interactive Lua 5.4 Editor (`tree-sitter-lua`), and
//! Progressive-Disclosure Element Inspector.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{Context, CursorStyle, FontWeight, MouseButton, div, px, relative, rgb, rgba};
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::input::Editor;

use crate::hub_client::{
    CompositeNodeKind, DEFAULT_SCREEN_H, DEFAULT_SCREEN_W, MAX_NODES_PER_COMPOSITE, MAX_RGB_COLOR,
    MetaWidgetSource, summarize_action,
};
use crate::icons::ui_icon;
use crate::inputs::{compact_metric_input, labeled_input};
use crate::studio::{
    DragGhost, FONT_SIZE_PRESETS, PaletteKindDrag, SPAN_PRESETS, STUDIO_BG_SWATCHES,
    STUDIO_FG_SWATCHES, StudioCanvasCallbacks, StudioNodeDrag, TreeDropMode, compute_node_depths,
    compute_real_card_pixels, detect_card_overflow, find_node_action_warnings, node_ancestor_path,
    render_composite_tree_interactive, render_draggable_scrollbar_rail,
};
use crate::theme::{
    ACCENT, ACCENT_CTA, BG_ELEVATED, BG_INSET, BG_SURFACE, BG_VOID, BORDER_STRONG, BORDER_SUBTLE,
    SEMANTIC_DANGER, SEMANTIC_LUA, SEMANTIC_SUCCESS, SEMANTIC_WARN, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY,
};
use crate::ui::{
    ControlConsole, PaneLayout, PaneSplitAxis, format_node_tree_summary, studio_node_kind_color,
};
use crate::ui_shared::{
    action_button, danger_button, disclosure_header, icon_action_btn, icon_step_btn, mini_step_btn,
    section_label,
};

const ALIGN_MAIN_OPTIONS: [(&str, &str); 5] = [
    ("start", "Start"),
    ("center", "Center"),
    ("end", "End"),
    ("space_between", "Between"),
    ("space_evenly", "Evenly"),
];

const ALIGN_CROSS_OPTIONS: [(&str, &str); 4] = [
    ("start", "Start"),
    ("center", "Center"),
    ("end", "End"),
    ("stretch", "Stretch"),
];

const TEXT_ALIGN_OPTIONS: [(&str, &str); 3] =
    [("left", "Left"), ("center", "Center"), ("right", "Right")];

const IMAGE_FIT_OPTIONS: [(&str, &str); 4] = [
    ("auto", "Auto"),
    ("center", "Center"),
    ("contain", "Contain"),
    ("cover", "Cover"),
];

const ICON_POS_OPTIONS: [(&str, &str); 4] = [
    ("left", "Left"),
    ("top", "Top"),
    ("right", "Right"),
    ("bottom", "Bottom"),
];

const fn friendly_palette_label(kind: CompositeNodeKind) -> &'static str {
    match kind {
        CompositeNodeKind::Row => "Row (Horiz)",
        CompositeNodeKind::Col => "Column (Vert)",
        CompositeNodeKind::Button => "Button",
        CompositeNodeKind::Slider => "Volume Slider",
        CompositeNodeKind::Label => "Text Label",
        CompositeNodeKind::Image => "Image / Art",
        CompositeNodeKind::Bar => "Progress Bar",
        CompositeNodeKind::Spacer => "Spacer",
    }
}

impl ControlConsole {
    pub(crate) fn render_studio_page(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex_1()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .w_full()
            .flex()
            .flex_row()
            .gap_0p5()
            .overflow_hidden()
            .when(self.workspace_ui.studio_sidebar_open, |el| {
                el.child(self.render_studio_left_column(layout, cx)).child(
                    self.render_splitter_bar(
                        "split-studio-left",
                        PaneSplitAxis::StudioLeft,
                        true,
                        cx,
                    ),
                )
            })
            .when(!self.workspace_ui.studio_sidebar_open, |el| {
                el.child(
                    crate::ui_shared::collapsed_side_pane_rail(
                        "studio-expand-left-rail",
                        IconName::ChevronRight,
                        IconName::PanelLeft,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.workspace_ui.studio_sidebar_open = true;
                        cx.notify();
                    })),
                )
            })
            .child(self.render_studio_center_column(layout, cx))
            .when(self.workspace_ui.studio_inspector_open, |el| {
                el.child(self.render_splitter_bar(
                    "split-studio-right",
                    PaneSplitAxis::StudioRight,
                    true,
                    cx,
                ))
                .child(self.render_studio_right_column(layout, cx))
            })
            .when(!self.workspace_ui.studio_inspector_open, |el| {
                el.child(
                    crate::ui_shared::collapsed_side_pane_rail(
                        "studio-expand-right-rail",
                        IconName::ChevronLeft,
                        IconName::Inspector,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.workspace_ui.studio_inspector_open = true;
                        cx.notify();
                    })),
                )
            })
    }

    // --- Left Column: Plain-English Palette + Editable Starter Library ---

    #[allow(clippy::too_many_lines)]
    fn render_studio_left_column(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let target_hint = self
            .studio
            .draft
            .nodes
            .get(self.studio.selected_node_idx)
            .map_or_else(
                || "Root".to_owned(),
                |n| {
                    if n.kind.is_container() {
                        format!(
                            "into #{} {}",
                            self.studio.selected_node_idx,
                            n.kind.display_name()
                        )
                    } else if let Some(p) = n.parent_idx
                        && p >= 0
                    {
                        format!("in #{p}")
                    } else {
                        "into Root".to_owned()
                    }
                },
            );

        let palette_rows: Vec<_> = CompositeNodeKind::ALL
            .chunks(2)
            .enumerate()
            .map(|(row_idx, pair)| {
                let mut row = div().flex().flex_row().gap_1().w_full();
                for (col_idx, &kind) in pair.iter().enumerate() {
                    let accent_c = studio_node_kind_color(kind);
                    let friendly = friendly_palette_label(kind);
                    row = row.child(
                        div()
                            .id(("studio-palette-btn", row_idx * 2 + col_idx))
                            .flex_1()
                            .min_w(px(0.0))
                            .px_1p5()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .cursor_grab()
                            .flex()
                            .items_center()
                            .gap_1()
                            .overflow_hidden()
                            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.studio_add_primitive(kind, window, cx);
                            }))
                            .on_drag(PaletteKindDrag { kind }, move |payload, _, _, cx| {
                                cx.new(|_| DragGhost {
                                    badge: payload.kind.short_tag().to_owned(),
                                    title: friendly_palette_label(payload.kind).to_owned(),
                                    accent_rgb: accent_c,
                                })
                            })
                            .child(ui_icon(IconName::Plus, 10.0, accent_c))
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(friendly),
                            ),
                    );
                }
                row
            })
            .collect();

        let can_reset = self.studio.can_reset_selected_to_default();
        let can_delete = self.studio.can_delete_selected();
        let library_rows: Vec<_> = self
            .studio
            .library
            .iter()
            .enumerate()
            .map(|(idx, tpl)| {
                let tpl_id = tpl.id.clone();
                let is_selected = self.studio.selected_template_id.as_deref()
                    == Some(tpl.id.as_str())
                    || (self.studio.selected_template_id.is_none()
                        && self.studio.draft.id == tpl.id);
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
                    .id(("studio-lib-item", idx))
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .bg(if is_selected {
                        rgba(0x38bd_f81c)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_1()
                    .border_color(if is_selected {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.studio_select_template(&tpl_id, window, cx);
                    }))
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
                                div()
                                    .flex_shrink_0()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .text_size(px(8.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(src_color))
                                    .child(tpl.status_badge_label()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .font_family("Consolas")
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!(
                                "{}×{} · {} items",
                                tpl.default_col_span,
                                tpl.default_row_span,
                                tpl.nodes.len()
                            )),
                    )
            })
            .collect();

        div()
            .w(px(layout.studio_left_w))
            .min_w(px(0.0))
            .flex_shrink_0()
            .h_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap_0p5()
            .overflow_hidden()
            // Add Elements Palette
            .child(
                div()
                    .h(px(layout.studio_palette_h))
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
                            .child(section_label("Add Elements"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(9.5))
                                            .text_color(rgb(ACCENT))
                                            .child(target_hint),
                                    )
                                    .child(
                                        crate::ui_shared::pane_collapse_btn(
                                            "studio-collapse-left",
                                            IconName::ChevronLeft,
                                        )
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.workspace_ui.studio_sidebar_open = false;
                                            cx.notify();
                                        })),
                                    ),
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
                                    .id("studio-palette-scroll")
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.studio.palette_scroll)
                                    .pr_0p5()
                                    .pb_1()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .children(palette_rows),
                            )
                            .child(render_draggable_scrollbar_rail(
                                "rail-palette",
                                self.studio.palette_scroll.clone(),
                                self.is_scrollbar_dragging("rail-palette"),
                                |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                                cx,
                            )),
                    ),
            )
            .child(self.render_splitter_bar(
                "split-studio-palette",
                PaneSplitAxis::StudioPalette,
                false,
                cx,
            ))
            // Editable Widget Library
            .child(
                div()
                    .flex_1()
                    .min_h(px(120.0))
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
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(format!("Templates ({})", self.studio.library.len())),
                            ),
                    )
                    // Dirty-guard inline confirmation banner when switching templates
                    .when_some(
                        self.studio.pending_template_switch.as_ref(),
                        |el, pending_id| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .p_1p5()
                                    .rounded_md()
                                    .bg(rgba(0xf59e_0b1a))
                                    .border_1()
                                    .border_color(rgb(SEMANTIC_WARN))
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(SEMANTIC_WARN))
                                            .child(ui_icon(
                                                IconName::TriangleAlert,
                                                11.0,
                                                SEMANTIC_WARN,
                                            ))
                                            .child(format!(
                                                "Save changes before opening `{pending_id}`?"
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(
                                                action_button("dirty-save-switch", "Save", true)
                                                    .on_click(cx.listener(|v, _, window, cx| {
                                                        v.studio_save_and_switch(window, cx);
                                                    })),
                                            )
                                            .child(
                                                danger_button(
                                                    "dirty-discard-switch",
                                                    IconName::Close,
                                                    "Discard",
                                                )
                                                .on_click(cx.listener(|v, _, window, cx| {
                                                    v.studio_confirm_discard_and_switch(window, cx);
                                                })),
                                            )
                                            .child(
                                                action_button(
                                                    "dirty-cancel-switch",
                                                    "Cancel",
                                                    false,
                                                )
                                                .on_click(cx.listener(|v, _, _, cx| {
                                                    v.studio.pending_template_switch = None;
                                                    cx.notify();
                                                })),
                                            ),
                                    ),
                            )
                        },
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .child(action_button("studio-btn-new", "New", true).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.studio_new_custom(window, cx);
                                }),
                            ))
                            .child(
                                action_button("studio-btn-clone", "Duplicate", false).on_click(
                                    cx.listener(|view, _, window, cx| {
                                        view.studio_clone_selected(window, cx);
                                    }),
                                ),
                            )
                            .when(can_reset, |el| {
                                el.child(
                                    action_button(
                                        "studio-btn-reset-default",
                                        "Reset Default",
                                        false,
                                    )
                                    .on_click(cx.listener(
                                        |view, _, window, cx| {
                                            view.studio_delete_meta_widget(window, cx);
                                        },
                                    )),
                                )
                            })
                            .when(can_delete, |el| {
                                el.child(
                                    danger_button(
                                        "studio-btn-delete-tpl",
                                        IconName::Delete,
                                        "Delete Template",
                                    )
                                    .on_click(cx.listener(
                                        |view, _, window, cx| {
                                            view.studio_delete_meta_widget(window, cx);
                                        },
                                    )),
                                )
                            }),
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
                                    .id("studio-library-scroll")
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.studio.library_scroll)
                                    .pr_0p5()
                                    .pb_2()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .children(if library_rows.is_empty() {
                                        vec![
                                            div()
                                                .id("studio-lib-empty")
                                                .p_2()
                                                .rounded_md()
                                                .bg(rgb(BG_INSET))
                                                .text_xs()
                                                .text_color(rgb(TEXT_SECONDARY))
                                                .child(
                                                    "Waiting for widget templates from openplaten-hub...",
                                                )
                                                .into_any_element(),
                                        ]
                                    } else {
                                        library_rows
                                            .into_iter()
                                            .map(IntoElement::into_any_element)
                                            .collect()
                                    }),
                            )
                            .child(render_draggable_scrollbar_rail(
                                "rail-library",
                                self.studio.library_scroll.clone(),
                                self.is_scrollbar_dragging("rail-library"),
                                |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                                cx,
                            )),
                    ),
            )
    }

    // --- Center Column: Clean Header + Stage + Node Tree + Collapsible Interactive Lua Drawer ---

    #[allow(clippy::too_many_lines)]
    fn render_studio_center_column(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let draft = &self.studio.draft;
        let node_count = draft.nodes.len();
        let near_limit = node_count >= 20;

        let (screen_w, screen_h) = self
            .scene
            .as_ref()
            .map_or((DEFAULT_SCREEN_W, DEFAULT_SCREEN_H), |s| {
                (s.screen_w, s.screen_h)
            });
        let (tab_title, tab_cols, tab_rows) = self
            .active_tab()
            .map_or(("Main", 5u8, 4u8), |t| (t.title.as_str(), t.cols, t.rows));
        let (card_width_px, card_height_px) = compute_real_card_pixels(
            screen_w,
            screen_h,
            tab_cols,
            tab_rows,
            draft.default_col_span,
            draft.default_row_span,
        );
        let overflow_warning = detect_card_overflow(&draft.nodes, card_width_px, card_height_px);

        let placed_count = self.count_placed_instances_of(&draft.id);
        let lua_open = self.workspace_ui.studio_lua_open;
        let badge_label = draft.status_badge_label();
        let badge_color = if draft.is_customized_starter() {
            ACCENT
        } else if draft.is_unmodified_starter() {
            TEXT_SECONDARY
        } else {
            SEMANTIC_SUCCESS
        };

        let span_pills: Vec<_> = SPAN_PRESETS
            .iter()
            .enumerate()
            .map(|(idx, &(cs, rs))| {
                let active = draft.default_col_span == cs && draft.default_row_span == rs;
                div()
                    .id(("studio-span-pill", idx))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .font_family("Consolas")
                    .text_size(px(9.5))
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
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.studio_set_span(cs, rs, cx);
                    }))
                    .child(format!("{cs}×{rs}"))
            })
            .collect();

        let logical_w = f32::from(card_width_px.max(48));
        let logical_h = f32::from(card_height_px.max(48));
        let max_preview_w = 560.0f32;
        let max_preview_h = (layout.studio_canvas_h - 58.0).max(60.0);
        let preview_scale = (max_preview_w / logical_w)
            .min(max_preview_h / logical_h)
            .clamp(0.25, 1.15);
        let preview_w = (logical_w * preview_scale).max(72.0);
        let preview_h = (logical_h * preview_scale).max(52.0);
        let surface_background = draft.bg_rgb.unwrap_or(0x000F_172A) & MAX_RGB_COLOR;
        let default_foreground = draft.fg_rgb.unwrap_or(0x00F8_FAFC) & MAX_RGB_COLOR;
        let live_ctx = self.live_preview_context();

        let preview_tree = render_composite_tree_interactive(
            &draft.nodes,
            logical_w,
            logical_h,
            preview_scale,
            default_foreground,
            self.studio.selected_node_idx,
            self.preview_active,
            live_ctx,
            &self.asset_source,
            StudioCanvasCallbacks {
                select: |idx, view: &mut Self, cx| view.studio_select_node_no_win(idx, cx),
                context_menu: |idx, pos, view: &mut Self, cx| {
                    view.studio_open_node_context_menu(idx, pos, cx);
                },
                drop_palette: |target_idx, kind, view: &mut Self, cx| {
                    view.studio_drop_palette_at(target_idx, kind, TreeDropMode::Into, cx);
                },
                drop_node: |src_idx, target_idx, view: &mut Self, cx| {
                    view.studio_drop_node_at(src_idx, target_idx, TreeDropMode::Into, cx);
                },
            },
            cx,
        );

        let breadcrumb_path = node_ancestor_path(&draft.nodes, self.studio.selected_node_idx);
        let breadcrumb_items: Vec<_> = breadcrumb_path
            .iter()
            .enumerate()
            .map(|(pos, &n_idx)| {
                let is_last = pos + 1 == breadcrumb_path.len();
                let kind_name = draft
                    .nodes
                    .get(n_idx)
                    .map_or("Item", |n| n.kind.display_name());
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(pos > 0, |el| {
                        el.child(ui_icon(IconName::ChevronRight, 10.0, TEXT_MUTED))
                    })
                    .child(
                        div()
                            .id(("studio-crumb", n_idx))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .font_family("Consolas")
                            .text_size(px(9.5))
                            .bg(if is_last {
                                rgba(0x38bd_f820)
                            } else {
                                rgb(BG_ELEVATED)
                            })
                            .text_color(if is_last {
                                rgb(ACCENT)
                            } else {
                                rgb(TEXT_SECONDARY)
                            })
                            .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.studio_select_node(n_idx, window, cx);
                            }))
                            .child(format!("#{n_idx} {kind_name}")),
                    )
            })
            .collect();

        let warn_map: HashMap<usize, &'static str> =
            find_node_action_warnings(&draft.nodes, &draft.default_actions)
                .into_iter()
                .collect();

        let depths = compute_node_depths(&draft.nodes);
        let is_dragging = cx.has_active_drag();
        let tree_rows: Vec<_> = draft
            .nodes
            .iter()
            .enumerate()
            .map(|(idx, node)| {
                let is_selected = idx == self.studio.selected_node_idx;
                let depth = depths[idx];
                let kind_color = studio_node_kind_color(node.kind);
                let has_action = node
                    .id
                    .as_deref()
                    .is_some_and(|id| draft.default_actions.contains_key(id));
                let has_bind = node.bind.is_some();
                let warning = warn_map.get(&idx).copied();
                let summary = format_node_tree_summary(node);
                let drag_label = summary.clone();
                let drag_kind = node.kind;

                let mut main_row = div()
                    .id(("studio-tree-row", idx))
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(if is_selected {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_1()
                    .border_color(if is_selected {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .cursor(if idx == 0 {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::OpenHand
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.studio_select_node(idx, window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |view, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            view.studio_open_node_context_menu(idx, ev.position, cx);
                        }),
                    )
                    .drag_over::<PaletteKindDrag>(|s, _, _, _| {
                        s.border_2()
                            .border_color(rgb(SEMANTIC_SUCCESS))
                            .bg(rgba(0x22c5_5e22))
                    })
                    .drag_over::<StudioNodeDrag>(move |s, payload, _, _| {
                        if payload.node_idx == idx {
                            s
                        } else {
                            s.border_2().border_color(rgb(ACCENT)).bg(rgba(0x38bd_f824))
                        }
                    })
                    .on_drop(cx.listener(move |view, payload: &PaletteKindDrag, _, cx| {
                        view.studio_drop_palette_at(idx, payload.kind, TreeDropMode::Into, cx);
                    }))
                    .on_drop(cx.listener(move |view, payload: &StudioNodeDrag, _, cx| {
                        if payload.node_idx != idx {
                            view.studio_drop_node_at(payload.node_idx, idx, TreeDropMode::Into, cx);
                        }
                    }));

                if idx > 0 {
                    main_row = main_row.on_drag(
                        StudioNodeDrag {
                            node_idx: idx,
                            label: drag_label,
                            kind: drag_kind,
                        },
                        move |payload, _, _, cx| {
                            cx.new(|_| DragGhost {
                                badge: payload.kind.short_tag().to_owned(),
                                title: format!("#{} {}", payload.node_idx, payload.label),
                                accent_rgb: kind_color,
                            })
                        },
                    );
                }

                let main_row = main_row
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .pl(px(depth as f32 * 12.0))
                            .flex()
                            .items_center()
                            .gap_1()
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family("Consolas")
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(format!("#{idx}")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family("Consolas")
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .text_size(px(8.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(kind_color))
                                    .child(node.kind.short_tag()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if is_selected {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(summary),
                            )
                            .when(has_bind, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(rgba(0x38bd_f81c))
                                        .text_size(px(8.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(ACCENT))
                                        .child("LIVE"),
                                )
                            })
                            .when(has_action, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(rgba(0x22c5_5e1c))
                                        .text_size(px(8.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(SEMANTIC_SUCCESS))
                                        .child("ACT"),
                                )
                            })
                            .when_some(warning, |el, w_msg| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(rgba(0xf59e_0b22))
                                        .flex()
                                        .items_center()
                                        .gap_0p5()
                                        .text_size(px(8.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(SEMANTIC_WARN))
                                        .child(ui_icon(IconName::TriangleAlert, 9.0, SEMANTIC_WARN))
                                        .child(w_msg),
                                )
                            }),
                    )
                    .child(if idx == 0 {
                        div()
                            .flex_shrink_0()
                            .font_family("Consolas")
                            .text_size(px(9.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child("ROOT")
                            .into_any_element()
                    } else {
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                icon_step_btn(("studio-node-up", idx), IconName::ArrowUp).on_click(
                                    cx.listener(move |view, _, _, cx| {
                                        cx.stop_propagation();
                                        view.studio_move_node(idx, false, cx);
                                    }),
                                ),
                            )
                            .child(
                                icon_step_btn(("studio-node-down", idx), IconName::ArrowDown)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        cx.stop_propagation();
                                        view.studio_move_node(idx, true, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id(("studio-node-del", idx))
                                    .size(px(20.0))
                                    .rounded_sm()
                                    .bg(rgba(0xef44_4418))
                                    .border_1()
                                    .border_color(rgb(SEMANTIC_DANGER))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(rgba(0xef44_4432)))
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        cx.stop_propagation();
                                        view.studio_delete_node(idx, window, cx);
                                    }))
                                    .child(ui_icon(IconName::Close, 10.0, SEMANTIC_DANGER)),
                            )
                            .into_any_element()
                    });

                let drop_strip_h = if is_dragging { px(6.0) } else { px(2.0) };
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .when(idx > 0, |col| {
                        col.child(
                            div()
                                .id(("tree-drop-before", idx))
                                .w_full()
                                .h(drop_strip_h)
                                .flex()
                                .items_center()
                                .drag_over::<StudioNodeDrag>(move |s, payload, _, _| {
                                    if payload.node_idx == idx {
                                        s
                                    } else {
                                        s.bg(rgb(ACCENT)).rounded_full()
                                    }
                                })
                                .drag_over::<PaletteKindDrag>(|s, _, _, _| {
                                    s.bg(rgb(SEMANTIC_SUCCESS)).rounded_full()
                                })
                                .on_drop(cx.listener(
                                    move |view, payload: &StudioNodeDrag, _, cx| {
                                        if payload.node_idx != idx {
                                            view.studio_drop_node_at(
                                                payload.node_idx,
                                                idx,
                                                TreeDropMode::Before,
                                                cx,
                                            );
                                        }
                                    },
                                ))
                                .on_drop(cx.listener(
                                    move |view, payload: &PaletteKindDrag, _, cx| {
                                        view.studio_drop_palette_at(
                                            idx,
                                            payload.kind,
                                            TreeDropMode::Before,
                                            cx,
                                        );
                                    },
                                )),
                        )
                    })
                    .child(main_row)
                    .when(idx > 0, |col| {
                        col.child(
                            div()
                                .id(("tree-drop-after", idx))
                                .w_full()
                                .h(drop_strip_h)
                                .flex()
                                .items_center()
                                .drag_over::<StudioNodeDrag>(move |s, payload, _, _| {
                                    if payload.node_idx == idx {
                                        s
                                    } else {
                                        s.bg(rgb(ACCENT)).rounded_full()
                                    }
                                })
                                .drag_over::<PaletteKindDrag>(|s, _, _, _| {
                                    s.bg(rgb(SEMANTIC_SUCCESS)).rounded_full()
                                })
                                .on_drop(cx.listener(
                                    move |view, payload: &StudioNodeDrag, _, cx| {
                                        if payload.node_idx != idx {
                                            view.studio_drop_node_at(
                                                payload.node_idx,
                                                idx,
                                                TreeDropMode::After,
                                                cx,
                                            );
                                        }
                                    },
                                ))
                                .on_drop(cx.listener(
                                    move |view, payload: &PaletteKindDrag, _, cx| {
                                        view.studio_drop_palette_at(
                                            idx,
                                            payload.kind,
                                            TreeDropMode::After,
                                            cx,
                                        );
                                    },
                                )),
                        )
                    })
            })
            .collect();

        let sel_is_container = draft
            .nodes
            .get(self.studio.selected_node_idx)
            .is_some_and(|n| n.kind.is_container());
        let sel_not_root = self.studio.selected_node_idx > 0;

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap_0p5()
            .overflow_hidden()
            // Clean Studio Top Bar (Name + Starter/Customized Badge + </> Lua Code + Save & Apply + Add to Deck)
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .justify_between()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.0))
                                    .child(labeled_input("Widget Name", &self.inputs.tpl_name)),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(rgb(BG_INSET))
                                            .border_1()
                                            .border_color(rgb(BORDER_SUBTLE))
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(badge_color))
                                            .child(badge_label),
                                    )
                                    .child(
                                        div()
                                            .id("studio-toggle-lua-drawer")
                                            .px_2()
                                            .py_0p5()
                                            .rounded_md()
                                            .border_1()
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .bg(if lua_open {
                                                rgba(0xa855_f722)
                                            } else {
                                                rgb(BG_ELEVATED)
                                            })
                                            .border_color(if lua_open {
                                                rgb(SEMANTIC_LUA)
                                            } else {
                                                rgb(BORDER_SUBTLE)
                                            })
                                            .text_color(if lua_open {
                                                rgb(TEXT_PRIMARY)
                                            } else {
                                                rgb(TEXT_SECONDARY)
                                            })
                                            .hover(|s| s.border_color(rgb(SEMANTIC_LUA)))
                                            .on_click(cx.listener(|v, _, _, cx| {
                                                v.workspace_ui.studio_lua_open =
                                                    !v.workspace_ui.studio_lua_open;
                                                cx.notify();
                                            }))
                                            .child(ui_icon(
                                                IconName::SquareTerminal,
                                                12.0,
                                                SEMANTIC_LUA,
                                            ))
                                            .child("Lua Code"),
                                    )
                                    .child(if placed_count > 0 {
                                        action_button(
                                            "studio-btn-save-apply",
                                            "Save & Apply to Deck",
                                            true,
                                        )
                                        .on_click(cx.listener(
                                            |view, _, _, cx| {
                                                view.studio_save_and_apply_to_deck(cx);
                                            },
                                        ))
                                    } else {
                                        action_button("studio-btn-save", "Save", true).on_click(
                                            cx.listener(|view, _, _, cx| {
                                                view.studio_save_meta_widget(cx);
                                            }),
                                        )
                                    })
                                    .child(
                                        action_button("studio-btn-add-deck", "Add to Deck", false)
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                view.studio_add_to_active_deck(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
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
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Size"),
                                    )
                                    .child(mini_step_btn("st-cs-dec", "W-").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_span(-1, 0, cx)),
                                    ))
                                    .child(mini_step_btn("st-cs-inc", "W+").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_span(1, 0, cx)),
                                    ))
                                    .child(mini_step_btn("st-rs-dec", "H-").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_span(0, -1, cx)),
                                    ))
                                    .child(mini_step_btn("st-rs-inc", "H+").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_span(0, 1, cx)),
                                    ))
                                    .children(span_pills),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .when(placed_count > 0 && !self.studio.dirty, |row| {
                                        row.child(
                                            action_button(
                                                "studio-btn-sync-instances",
                                                format!("Sync {placed_count} on Deck"),
                                                false,
                                            )
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.studio_sync_instances_to_deck(cx);
                                            })),
                                        )
                                    })
                                    .child(
                                        self.render_preview_active_pill(
                                            "studio-preview-active",
                                            cx,
                                        ),
                                    ),
                            ),
                    ),
            )
            // Resizable Interactive Live Stage
            .child(
                div()
                    .h(px(layout.studio_canvas_h))
                    .flex_shrink_0()
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap_1p5()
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
                                    .gap_0p5()
                                    .children(breadcrumb_items),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .when_some(overflow_warning, |el, msg| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgba(0xef44_441c))
                                                .border_1()
                                                .border_color(rgb(SEMANTIC_DANGER))
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .text_size(px(9.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(SEMANTIC_DANGER))
                                                .child(ui_icon(
                                                    IconName::TriangleAlert,
                                                    10.0,
                                                    SEMANTIC_DANGER,
                                                ))
                                                .child(msg),
                                        )
                                    })
                                    .child(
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
                                                "{card_width_px}×{card_height_px} px · {tab_title} {tab_cols}×{tab_rows}"
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .w_full()
                            .rounded_md()
                            .bg(rgb(BG_VOID))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _, window, cx| {
                                    view.focus_root(window, cx);
                                }),
                            )
                            .child(
                                div()
                                    .w(px(preview_w))
                                    .h(px(preview_h))
                                    .rounded_md()
                                    .bg(rgb(surface_background))
                                    .border_2()
                                    .border_color(if self.preview_active {
                                        rgb(SEMANTIC_WARN)
                                    } else {
                                        rgb(BORDER_STRONG)
                                    })
                                    .overflow_hidden()
                                    .child(preview_tree),
                            ),
                    ),
            )
            .child(self.render_splitter_bar(
                "split-studio-canvas",
                PaneSplitAxis::StudioCanvas,
                false,
                cx,
            ))
            // Scrollable 3-Zone Drop Layout Tree
            .child(
                div()
                    .flex_1()
                    .min_h(px(108.0))
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _, window, cx| {
                            view.focus_root(window, cx);
                        }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child("Layout Tree"),
                                    )
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(9.5))
                                            .text_color(if near_limit {
                                                rgb(SEMANTIC_WARN)
                                            } else {
                                                rgb(TEXT_MUTED)
                                            })
                                            .child(format!(
                                                "{node_count}/{MAX_NODES_PER_COMPOSITE}"
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(mini_step_btn("tree-wrap-row", "Wrap Row").on_click(
                                        cx.listener(|v, _, window, cx| {
                                            v.studio_wrap_selected(
                                                CompositeNodeKind::Row,
                                                window,
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(mini_step_btn("tree-wrap-col", "Wrap Col").on_click(
                                        cx.listener(|v, _, window, cx| {
                                            v.studio_wrap_selected(
                                                CompositeNodeKind::Col,
                                                window,
                                                cx,
                                            );
                                        }),
                                    ))
                                    .when(sel_is_container, |el| {
                                        el.child(
                                            mini_step_btn("tree-flip-dir", "Flip Row/Col")
                                                .on_click(cx.listener(|v, _, _, cx| {
                                                    v.studio_flip_selected(cx);
                                                })),
                                        )
                                    })
                                    .when(sel_is_container && sel_not_root, |el| {
                                        el.child(
                                            mini_step_btn("tree-unwrap", "Unwrap").on_click(
                                                cx.listener(|v, _, window, cx| {
                                                    v.studio_unwrap_selected(window, cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(sel_not_root, |el| {
                                        el.child(
                                            icon_action_btn(
                                                "tree-duplicate",
                                                IconName::Copy,
                                                Some("Dup".to_owned()),
                                                true,
                                            )
                                            .on_click(cx.listener(|v, _, window, cx| {
                                                v.studio_duplicate_selected(window, cx);
                                            })),
                                        )
                                    }),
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
                                    .id("studio-node-tree")
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.studio.node_tree_scroll)
                                    .pr_0p5()
                                    .pb_2()
                                    .flex()
                                    .flex_col()
                                    .children(tree_rows),
                            )
                            .child(render_draggable_scrollbar_rail(
                                "rail-node-tree",
                                self.studio.node_tree_scroll.clone(),
                                self.is_scrollbar_dragging("rail-node-tree"),
                                |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                                cx,
                            )),
                    ),
            )
            // Collapsible Interactive Lua 5.4 Script Editor Drawer (collapsed by default!)
            .when(lua_open, |el| {
                el.child(self.render_splitter_bar(
                    "split-studio-lua",
                    PaneSplitAxis::StudioLua,
                    false,
                    cx,
                ))
                .child(self.render_studio_lua_drawer(layout, cx))
            })
    }

    // --- Interactive Lua 5.4 Code Editor Drawer (tree-sitter-lua + Copy + Live Preview) ---

    #[allow(clippy::too_many_lines)]
    fn render_studio_lua_drawer(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let status_pill = if self.studio.lua_evaluating {
            ("Evaluating...", SEMANTIC_WARN)
        } else if self.studio.lua_error.is_some() {
            ("Syntax Error", SEMANTIC_DANGER)
        } else if self.studio.lua_user_edited {
            ("Live Synced", SEMANTIC_SUCCESS)
        } else {
            ("Synced with Visual", SEMANTIC_LUA)
        };

        div()
            .h(px(layout.studio_lua_h.max(150.0)))
            .flex_shrink_0()
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(if self.studio.lua_error.is_some() {
                rgb(SEMANTIC_DANGER)
            } else {
                rgb(BORDER_SUBTLE)
            })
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
                    .gap_1p5()
                    .flex_wrap()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(ui_icon(IconName::SquareTerminal, 12.0, SEMANTIC_LUA))
                            .child(section_label("Lua 5.4 Script"))
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .font_family("Consolas")
                                    .text_size(px(9.5))
                                    .text_color(rgb(status_pill.1))
                                    .child(status_pill.0),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                icon_action_btn(
                                    "studio-lua-copy",
                                    IconName::Copy,
                                    Some("Copy Lua".to_owned()),
                                    true,
                                )
                                .on_click(cx.listener(
                                    |v, _, _, cx| {
                                        v.studio_copy_lua_to_clipboard(cx);
                                    },
                                )),
                            )
                            .child(
                                action_button("studio-lua-apply", "Apply Lua", true).on_click(
                                    cx.listener(|v, _, _, cx| {
                                        v.studio_apply_lua_now(cx);
                                    }),
                                ),
                            )
                            .child(
                                action_button("studio-lua-reset", "Reset from Visual", false)
                                    .on_click(cx.listener(|v, _, window, cx| {
                                        v.studio_reset_lua_from_visual(window, cx);
                                    })),
                            )
                            .child(
                                icon_action_btn("studio-lua-close", IconName::Close, None, true)
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.workspace_ui.studio_lua_open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Syntax-highlighted editable code editor (`tree-sitter-lua` + line numbers)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .overflow_hidden()
                    .child(
                        Editor::new(&self.inputs.lua_editor)
                            .h(relative(1.0))
                            .xsmall(),
                    ),
            )
            // Inline Lua syntax error bar (preserves last valid visual preview!)
            .when_some(self.studio.lua_error.as_ref(), |el, err_msg| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(rgba(0xef44_441e))
                        .border_1()
                        .border_color(rgb(SEMANTIC_DANGER))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(10.5))
                        .text_color(rgb(SEMANTIC_DANGER))
                        .child(ui_icon(IconName::CircleAlert, 12.0, SEMANTIC_DANGER))
                        .child(format!("Lua error: {err_msg}")),
                )
            })
    }

    // --- Right Column: Progressive-Disclosure Element Inspector ---

    #[allow(clippy::too_many_lines)]
    fn render_studio_right_column(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let draft = &self.studio.draft;
        let sel_idx = self.studio.selected_node_idx;
        let sel_node = draft.nodes.get(sel_idx);
        let depths = compute_node_depths(&draft.nodes);
        let sel_depth = depths.get(sel_idx).copied().unwrap_or(0);

        let inspector_content = if let Some(node) = sel_node {
            let bound_action = node
                .id
                .as_deref()
                .and_then(|id| draft.default_actions.get(id));
            let action_summary = summarize_action(bound_action);
            let is_container = node.kind.is_container();
            let supports_text = matches!(
                node.kind,
                CompositeNodeKind::Button | CompositeNodeKind::Label
            );
            let supports_icon = matches!(
                node.kind,
                CompositeNodeKind::Button | CompositeNodeKind::Image
            );
            let supports_live_data = matches!(
                node.kind,
                CompositeNodeKind::Label
                    | CompositeNodeKind::Bar
                    | CompositeNodeKind::Image
                    | CompositeNodeKind::Slider
                    | CompositeNodeKind::Button
            );
            let supports_value = matches!(
                node.kind,
                CompositeNodeKind::Slider | CompositeNodeKind::Bar
            );
            let is_image = node.kind == CompositeNodeKind::Image;
            let is_interactive = matches!(
                node.kind,
                CompositeNodeKind::Button | CompositeNodeKind::Slider
            );
            let has_id_warning = is_interactive && node.id.as_deref().unwrap_or("").is_empty();

            let sizing_mode = if node.grow.unwrap_or(0) > 0 {
                "fill"
            } else if node.w_px.is_some() || node.h_px.is_some() {
                "fixed"
            } else {
                "hug"
            };

            let bg_swatches: Vec<_> = STUDIO_BG_SWATCHES
                .iter()
                .enumerate()
                .map(|(i, &(_name, color))| {
                    let is_sel = node.bg_rgb == Some(color);
                    div()
                        .id(("studio-bg-sw", i))
                        .size(px(16.0))
                        .rounded_sm()
                        .bg(rgb(color))
                        .border_1()
                        .border_color(if is_sel {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(BORDER_STRONG)
                        })
                        .cursor_pointer()
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |v, _, window, cx| {
                            v.studio_set_node_bg(Some(color), window, cx);
                        }))
                })
                .collect();

            let fg_swatches: Vec<_> = STUDIO_FG_SWATCHES
                .iter()
                .enumerate()
                .map(|(i, &(_name, color))| {
                    let is_sel = node.fg_rgb == Some(color);
                    div()
                        .id(("studio-fg-sw", i))
                        .size(px(16.0))
                        .rounded_sm()
                        .bg(rgb(color))
                        .border_1()
                        .border_color(if is_sel {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(BORDER_STRONG)
                        })
                        .cursor_pointer()
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |v, _, window, cx| {
                            v.studio_set_node_fg(Some(color), window, cx);
                        }))
                })
                .collect();

            let font_pills: Vec<_> = FONT_SIZE_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &fs)| {
                    let active = node.font_size == Some(fs);
                    div()
                        .id(("studio-fs", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .font_family("Consolas")
                        .text_size(px(9.5))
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
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.studio_set_node_font_size(fs, cx);
                        }))
                        .child(format!("{fs}"))
                })
                .collect();

            // Summary pills for collapsed sections
            let appearance_summary = {
                let mut parts = Vec::new();
                if let Some(r) = node.radius_px {
                    parts.push(format!("r{r}"));
                }
                if let Some(b) = node.border_px
                    && b > 0
                {
                    parts.push(format!("b{b}"));
                }
                if let Some(ref ta) = node.text_align {
                    parts.push(ta.clone());
                }
                if node.scroll_text == Some(true) {
                    parts.push("scroll".to_owned());
                }
                if let Some(ref fit) = node.image_fit {
                    parts.push(fit.clone());
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            };
            let active_state_summary = {
                let mut parts = Vec::new();
                if let Some(ref aic) = node.active_icon {
                    parts.push(aic.name.clone());
                }
                if node.active_label.is_some() {
                    parts.push("label".to_owned());
                }
                if node.active_bg_rgb.is_some() || node.active_fg_rgb.is_some() {
                    parts.push("color".to_owned());
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            };
            let technical_summary = {
                let mut parts = Vec::new();
                if let Some(ref nid) = node.id {
                    parts.push(format!("id: {nid}"));
                }
                parts.push(format!("tpl: {}", draft.id));
                Some(parts.join(" · "))
            };

            let app_open = self.workspace_ui.studio_appearance_open;
            let act_open = self.workspace_ui.studio_active_state_open;
            let tech_open = self.workspace_ui.studio_technical_open;

            div()
                .flex()
                .flex_col()
                .gap_2()
                // --- OPEN BY DEFAULT: Element Basics (80–90% everyday tasks) ---
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(TEXT_SECONDARY))
                                .child(format!(
                                    "{} · depth {sel_depth}",
                                    friendly_palette_label(node.kind)
                                )),
                        )
                        .when(has_id_warning, |el| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgba(0xf59e_0b20))
                                    .border_1()
                                    .border_color(rgb(SEMANTIC_WARN))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(9.5))
                                    .text_color(rgb(SEMANTIC_WARN))
                                    .child(ui_icon(IconName::TriangleAlert, 10.0, SEMANTIC_WARN))
                                    .child("Needs ID"),
                            )
                        }),
                )
                // 1. Text / Label
                .when(supports_text, |el| {
                    el.child(labeled_input("Text / Label", &self.inputs.node_text))
                })
                // 2. Icon (Button / Image)
                .when(supports_icon, |el| {
                    el.child(self.render_default_icon_editor(
                        "studio-icon",
                        node.icon.as_ref(),
                        cx,
                    ))
                })
                // 3. Live Data (plain-English labels!)
                .when(supports_live_data, |el| {
                    el.child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .child(self.render_binding_picker(
                                "studio-bind",
                                node.bind.as_deref(),
                                true,
                                cx,
                            )),
                    )
                })
                // 4. What It Does (Action, Button / Slider)
                .when(is_interactive, |el| {
                    let node_lua_scripts = node
                        .id
                        .as_deref()
                        .and_then(|nid| {
                            self.live_state
                                .as_ref()
                                .and_then(|ls| ls.lua_handlers.get(nid))
                        })
                        .map(Vec::as_slice);
                    el.child(self.render_action_builder(
                        "studio-act",
                        action_summary,
                        node_lua_scripts,
                        cx,
                    ))
                })
                // 5. Size & Align + Swatches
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
                                .child(section_label("Size & Align"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .children(
                                            [("hug", "Hug"), ("fill", "Fill"), ("fixed", "Fixed")]
                                                .into_iter()
                                                .enumerate()
                                                .map(|(i, (mode, lbl))| {
                                                    let active = sizing_mode == mode;
                                                    div()
                                                        .id(("studio-sizing-mode", i))
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .border_1()
                                                        .cursor_pointer()
                                                        .text_size(px(9.5))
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
                                                        .on_click(cx.listener(
                                                            move |v, _, window, cx| {
                                                                v.studio_set_sizing_mode(
                                                                    mode, window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(lbl)
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("studio-square-toggle")
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .border_1()
                                                .cursor_pointer()
                                                .text_size(px(9.5))
                                                .bg(if node.square == Some(true) {
                                                    rgba(0x38bd_f820)
                                                } else {
                                                    rgb(BG_ELEVATED)
                                                })
                                                .border_color(if node.square == Some(true) {
                                                    rgb(ACCENT)
                                                } else {
                                                    rgb(BORDER_SUBTLE)
                                                })
                                                .text_color(if node.square == Some(true) {
                                                    rgb(ACCENT)
                                                } else {
                                                    rgb(TEXT_SECONDARY)
                                                })
                                                .on_click(cx.listener(|v, _, _, cx| {
                                                    v.studio_toggle_node_square(cx);
                                                }))
                                                .child("1:1"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_1()
                                .child(compact_metric_input("W px", &self.inputs.node_w_px))
                                .child(compact_metric_input("H px", &self.inputs.node_h_px))
                                .child(compact_metric_input("Grow", &self.inputs.node_grow)),
                        )
                        // Font size pills for Label / Button
                        .when(supports_text, |el| {
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Font"),
                                    )
                                    .children(font_pills),
                            )
                        })
                        // Container Alignment & Gap/Pad
                        .when(is_container, |el| {
                            let cur_main = node.align_main.as_deref().unwrap_or("start");
                            let cur_cross = node.align_cross.as_deref().unwrap_or("center");
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Align"),
                                    )
                                    .children(ALIGN_MAIN_OPTIONS.iter().enumerate().map(
                                        |(i, &(val, lbl))| {
                                            let active = cur_main == val;
                                            div()
                                                .id(("studio-align-main", i))
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .border_1()
                                                .cursor_pointer()
                                                .text_size(px(9.5))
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
                                                .on_click(cx.listener(move |v, _, _, cx| {
                                                    v.studio_set_align_main(val, cx);
                                                }))
                                                .child(lbl)
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Cross"),
                                    )
                                    .children(ALIGN_CROSS_OPTIONS.iter().enumerate().map(
                                        |(i, &(val, lbl))| {
                                            let active = cur_cross == val;
                                            div()
                                                .id(("studio-align-cross", i))
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .border_1()
                                                .cursor_pointer()
                                                .text_size(px(9.5))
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
                                                .on_click(cx.listener(move |v, _, _, cx| {
                                                    v.studio_set_align_cross(val, cx);
                                                }))
                                                .child(lbl)
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(compact_metric_input("Gap", &self.inputs.node_gap_px))
                                    .child(compact_metric_input("Pad", &self.inputs.node_pad_px)),
                            )
                        })
                        // Orientation toggle for Slider / Bar
                        .when(supports_value, |el| {
                            let is_vert = node.vertical.unwrap_or(false);
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Direction"),
                                    )
                                    .child(
                                        action_button(
                                            "studio-toggle-vertical",
                                            if is_vert { "Vertical" } else { "Horizontal" },
                                            false,
                                        )
                                        .on_click(
                                            cx.listener(|v, _, _, cx| {
                                                v.studio_toggle_node_vertical(cx);
                                            }),
                                        ),
                                    ),
                            )
                        })
                        // Color Swatches (BG + FG)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_MUTED))
                                        .child("BG"),
                                )
                                .children(bg_swatches)
                                .child(
                                    div()
                                        .id("studio-bg-clear")
                                        .px_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .cursor_pointer()
                                        .text_size(px(9.0))
                                        .text_color(rgb(TEXT_MUTED))
                                        .on_click(cx.listener(|v, _, window, cx| {
                                            v.studio_set_node_bg(None, window, cx);
                                        }))
                                        .child("None"),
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
                                        .child("FG"),
                                )
                                .children(fg_swatches)
                                .child(
                                    div()
                                        .id("studio-fg-clear")
                                        .px_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .cursor_pointer()
                                        .text_size(px(9.0))
                                        .text_color(rgb(TEXT_MUTED))
                                        .on_click(cx.listener(|v, _, window, cx| {
                                            v.studio_set_node_fg(None, window, cx);
                                        }))
                                        .child("Auto"),
                                ),
                        ),
                )
                // --- COLLAPSED BY DEFAULT: Appearance Details ---
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            disclosure_header(
                                "studio-acc-appearance",
                                "Appearance Details",
                                app_open,
                                appearance_summary,
                            )
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.studio_appearance_open =
                                    !v.workspace_ui.studio_appearance_open;
                                cx.notify();
                            })),
                        )
                        .when(app_open, |el| {
                            let cur_ta = node.text_align.as_deref().unwrap_or("left");
                            let cur_ml = node.max_lines.unwrap_or(1);
                            let cur_scroll = node.scroll_text.unwrap_or(false);
                            let cur_ipos = node.icon_pos.as_deref().unwrap_or("left");
                            let cur_fit = node.image_fit.as_deref().unwrap_or("auto");

                            el.child(
                                div()
                                    .p_1p5()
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
                                            .gap_1()
                                            .child(compact_metric_input(
                                                "Radius",
                                                &self.inputs.node_radius_px,
                                            ))
                                            .child(compact_metric_input(
                                                "Border",
                                                &self.inputs.node_border_px,
                                            )),
                                    )
                                    .when(is_container, |inner| {
                                        inner.child(
                                            div()
                                                .flex()
                                                .gap_1()
                                                .child(compact_metric_input(
                                                    "Pad X",
                                                    &self.inputs.node_pad_x_px,
                                                ))
                                                .child(compact_metric_input(
                                                    "Pad Y",
                                                    &self.inputs.node_pad_y_px,
                                                )),
                                        )
                                    })
                                    .when(supports_text, |inner| {
                                        inner
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .flex_wrap()
                                                    .gap_1()
                                                    .child(div().flex().items_center().gap_1().children(
                                                        TEXT_ALIGN_OPTIONS.iter().enumerate().map(
                                                            |(i, &(val, lbl))| {
                                                                let active = cur_ta == val;
                                                                div()
                                                                    .id(("studio-talign", i))
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .border_1()
                                                                    .cursor_pointer()
                                                                    .text_size(px(9.5))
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
                                                                    .text_color(rgb(TEXT_PRIMARY))
                                                                    .on_click(cx.listener(
                                                                        move |v, _, _, cx| {
                                                                            v.studio_set_text_align(
                                                                                val, cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(lbl)
                                                            },
                                                        ),
                                                    ))
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap_1()
                                                            .children(
                                                                [(1u8, "1L"), (2, "2L"), (3, "Wrap")]
                                                                    .into_iter()
                                                                    .enumerate()
                                                                    .map(|(i, (ml, lbl))| {
                                                                        let active = cur_ml == ml;
                                                                        div()
                                                                            .id(("studio-mlines", i))
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded_sm()
                                                                            .border_1()
                                                                            .cursor_pointer()
                                                                            .text_size(px(9.5))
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
                                                                            .text_color(rgb(TEXT_PRIMARY))
                                                                            .on_click(cx.listener(
                                                                                move |v, _, _, cx| {
                                                                                    v.studio_set_max_lines(
                                                                                        ml, cx,
                                                                                    );
                                                                                },
                                                                            ))
                                                                            .child(lbl)
                                                                    }),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id("studio-scroll-text")
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .border_1()
                                                                    .cursor_pointer()
                                                                    .text_size(px(9.5))
                                                                    .bg(if cur_scroll {
                                                                        rgba(0x38bd_f820)
                                                                    } else {
                                                                        rgb(BG_ELEVATED)
                                                                    })
                                                                    .border_color(if cur_scroll {
                                                                        rgb(ACCENT)
                                                                    } else {
                                                                        rgb(BORDER_SUBTLE)
                                                                    })
                                                                    .text_color(if cur_scroll {
                                                                        rgb(ACCENT)
                                                                    } else {
                                                                        rgb(TEXT_SECONDARY)
                                                                    })
                                                                    .on_click(cx.listener(|v, _, _, cx| {
                                                                        v.studio_toggle_scroll_text(cx);
                                                                    }))
                                                                    .child("Scroll"),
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
                                                            .text_size(px(9.5))
                                                            .text_color(rgb(TEXT_MUTED))
                                                            .child("Icon Pos"),
                                                    )
                                                    .children(ICON_POS_OPTIONS.iter().enumerate().map(
                                                        |(i, &(val, lbl))| {
                                                            let active = cur_ipos == val;
                                                            div()
                                                                .id(("studio-ipos", i))
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded_sm()
                                                                .border_1()
                                                                .cursor_pointer()
                                                                .text_size(px(9.5))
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
                                                                .text_color(rgb(TEXT_PRIMARY))
                                                                .on_click(cx.listener(
                                                                    move |v, _, _, cx| {
                                                                        v.studio_set_icon_pos(val, cx);
                                                                    },
                                                                ))
                                                                .child(lbl)
                                                        },
                                                    )),
                                            )
                                    })
                                    .when(is_image, |inner| {
                                        inner.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_size(px(9.5))
                                                        .text_color(rgb(TEXT_MUTED))
                                                        .child("Image Fit"),
                                                )
                                                .children(IMAGE_FIT_OPTIONS.iter().enumerate().map(
                                                    |(i, &(val, lbl))| {
                                                        let active = cur_fit == val;
                                                        div()
                                                            .id(("studio-img-fit", i))
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .border_1()
                                                            .cursor_pointer()
                                                            .text_size(px(9.5))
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
                                                            .text_color(rgb(TEXT_PRIMARY))
                                                            .on_click(cx.listener(
                                                                move |v, _, _, cx| {
                                                                    v.studio_set_image_fit(val, cx);
                                                                },
                                                            ))
                                                            .child(lbl)
                                                    },
                                                )),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .child(compact_metric_input(
                                                "BG #Hex",
                                                &self.inputs.node_bg_hex,
                                            ))
                                            .child(compact_metric_input(
                                                "FG #Hex",
                                                &self.inputs.node_fg_hex,
                                            ))
                                            .child(compact_metric_input(
                                                "Border #Hex",
                                                &self.inputs.node_border_hex,
                                            )),
                                    ),
                            )
                        }),
                )
                // --- COLLAPSED BY DEFAULT: Active State ---
                .when(!is_container && node.kind != CompositeNodeKind::Spacer, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                disclosure_header(
                                    "studio-acc-active-state",
                                    "Active State",
                                    act_open,
                                    active_state_summary,
                                )
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.workspace_ui.studio_active_state_open =
                                        !v.workspace_ui.studio_active_state_open;
                                    cx.notify();
                                })),
                            )
                            .when(act_open, |inner| {
                                inner.child(
                                    div()
                                        .p_1p5()
                                        .rounded_md()
                                        .bg(rgb(BG_INSET))
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .child(self.render_active_state_editor(
                                            "studio-act-state",
                                            node.active_icon.as_ref(),
                                            node.active_bg_rgb,
                                            node.active_fg_rgb,
                                            true,
                                            cx,
                                        )),
                                )
                            }),
                    )
                })
                // --- COLLAPSED BY DEFAULT: Technical & IDs ---
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            disclosure_header(
                                "studio-acc-technical",
                                "Technical & IDs",
                                tech_open,
                                technical_summary,
                            )
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.workspace_ui.studio_technical_open =
                                    !v.workspace_ui.studio_technical_open;
                                cx.notify();
                            })),
                        )
                        .when(tech_open, |el| {
                            el.child(
                                div()
                                    .p_1p5()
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
                                            .items_end()
                                            .gap_1()
                                            .child(labeled_input("Node ID", &self.inputs.node_id))
                                            .when(node.id.is_some(), |row| {
                                                row.child(
                                                    action_button(
                                                        "studio-clear-node-id",
                                                        "Clear",
                                                        false,
                                                    )
                                                    .on_click(cx.listener(|v, _, window, cx| {
                                                        v.studio_safe_clear_node_id(window, cx);
                                                    })),
                                                )
                                            }),
                                    )
                                    .when(supports_value, |inner| {
                                        inner.child(
                                            div()
                                                .flex()
                                                .items_end()
                                                .gap_1()
                                                .child(compact_metric_input(
                                                    "Min",
                                                    &self.inputs.node_min_val,
                                                ))
                                                .child(compact_metric_input(
                                                    "Max",
                                                    &self.inputs.node_max_val,
                                                ))
                                                .child(mini_step_btn("st-val-dec", "-10%").on_click(
                                                    cx.listener(|v, _, _, cx| {
                                                        v.studio_step_node_value(-10, cx);
                                                    }),
                                                ))
                                                .child(mini_step_btn("st-val-inc", "+10%").on_click(
                                                    cx.listener(|v, _, _, cx| {
                                                        v.studio_step_node_value(10, cx);
                                                    }),
                                                )),
                                        )
                                    })
                                    .child(labeled_input("Template ID", &self.inputs.tpl_id))
                                    .child(labeled_input("Description", &self.inputs.tpl_desc)),
                            )
                        }),
                )
        } else {
            div()
                .p_3()
                .rounded_md()
                .bg(rgb(BG_INSET))
                .text_xs()
                .text_color(rgb(TEXT_SECONDARY))
                .child("Click any element on the preview or tree to edit it, or right-click to wrap, duplicate, or add children.")
        };

        div()
            .w(px(layout.studio_right_w))
            .min_w(px(0.0))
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
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_label("Element"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when_some(sel_node, |el, n| {
                                el.child(
                                    div()
                                        .font_family("Consolas")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(BG_INSET))
                                        .text_size(px(9.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(ACCENT))
                                        .child(format!("#{sel_idx} {}", n.kind.short_tag())),
                                )
                            })
                            .child(
                                crate::ui_shared::pane_collapse_btn(
                                    "studio-collapse-right",
                                    IconName::ChevronRight,
                                )
                                .on_click(cx.listener(
                                    |view, _, _, cx| {
                                        view.workspace_ui.studio_inspector_open = false;
                                        cx.notify();
                                    },
                                )),
                            ),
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
                            .id("studio-inspector-scroll")
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.studio.inspector_scroll)
                            .pr_0p5()
                            .pb_2()
                            .child(inspector_content),
                    )
                    .child(render_draggable_scrollbar_rail(
                        "rail-inspector",
                        self.studio.inspector_scroll.clone(),
                        self.is_scrollbar_dragging("rail-inspector"),
                        |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                        cx,
                    )),
            )
    }
}
