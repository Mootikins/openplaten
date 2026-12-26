//! Shared Operate-mode UI chrome, Header Bar, Live Data Binding Picker, Unified Action Builder,
//! and State & Lucide Icon Picker for `ControlConsole`.

use gpui::prelude::*;
use gpui::{
    Context, CursorStyle, Div, FontWeight, MouseButton, Pixels, SharedString, Size, div, px, rgb,
    rgba,
};
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::input::Input;

use crate::action_builder::{
    ActionKindChoice, HOTKEY_MODIFIERS, MEDIA_COMMANDS, NAMED_HOTKEY_PRESETS,
};
use crate::bindings::{
    BindingCategory, DATA_BINDINGS, friendly_binding_label, resolve_live_binding_text,
};
use crate::hub_client::{CompositeNodeKind, IconSpec, WidgetKind};
use crate::icons::{
    ICON_DEFAULT_SIZE_PX, ICON_DEFAULT_STROKE_X10, ICON_PICKER_CATEGORIES, ICON_STROKE_PRESETS,
    ICON_TINT_SWATCHES, IconSlot, render_lucide_icon, ui_icon,
};
use crate::inputs::labeled_input;
use crate::studio::render_draggable_scrollbar_rail;
use crate::theme::{
    ACCENT, ACCENT_CTA, BG_ELEVATED, BG_INSET, BG_SURFACE, BG_VOID, BORDER_STRONG, BORDER_SUBTLE,
    SCENE_THEME_PRESETS, SEMANTIC_DANGER, SEMANTIC_LUA, SEMANTIC_SUCCESS, SEMANTIC_WARN,
    TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::{ActivePage, BannerTone, ContextMenuTarget, ControlConsole, PaneSplitAxis};

impl ControlConsole {
    // --- Resizable Pane Splitter ---

    pub(crate) fn render_splitter_bar(
        &self,
        id: &'static str,
        axis: PaneSplitAxis,
        vertical: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let dragging = self.is_splitter_dragging(axis);
        let base = div()
            .id(id)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .bg(if dragging {
                rgba(0x38bd_f828)
            } else {
                rgba(0x0000_0000)
            })
            .hover(|s| s.bg(rgba(0x38bd_f81c)))
            .cursor(if vertical {
                CursorStyle::ResizeLeftRight
            } else {
                CursorStyle::ResizeUpDown
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, ev: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    view.start_splitter_drag(axis, ev, window, cx);
                }),
            );

        if vertical {
            base.w(px(6.0))
                .h_full()
                .child(div().w(px(2.0)).h(px(28.0)).rounded_full().bg(if dragging {
                    rgb(ACCENT)
                } else {
                    rgb(BORDER_SUBTLE)
                }))
        } else {
            base.h(px(6.0))
                .w_full()
                .child(div().h(px(2.0)).w(px(32.0)).rounded_full().bg(if dragging {
                    rgb(ACCENT)
                } else {
                    rgb(BORDER_SUBTLE)
                }))
        }
    }

    // --- Operate-Mode Slim Header Bar (40px) ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_console = self.active_page == ActivePage::DeckConsole;
        let is_studio = self.active_page == ActivePage::MetaWidgetStudio;
        let studio_badge = if self.studio.dirty {
            format!("{}*", self.studio.library.len())
        } else {
            self.studio.library.len().to_string()
        };
        let rev_badge = self.health.as_ref().map_or_else(
            || format!(":{}", self.client.base_url().port()),
            |h| format!("r{}", h.scene_revision),
        );

        let (can_undo, can_redo, undo_n) = if is_console {
            (
                self.deck_history.can_undo(),
                self.deck_history.can_redo(),
                self.deck_history.undo_len(),
            )
        } else {
            (
                self.studio_history.can_undo(),
                self.studio_history.can_redo(),
                self.studio_history.undo_len(),
            )
        };

        let target_chips: Vec<_> = self
            .targets
            .iter()
            .enumerate()
            .map(|(idx, target)| {
                let target_id = target.target_id.clone();
                let is_active = self
                    .active_target
                    .as_deref()
                    .map_or(target.active, |id| id == target.target_id);
                let dot_color = if target.online {
                    SEMANTIC_SUCCESS
                } else {
                    TEXT_MUTED
                };

                div()
                    .id(("target-chip", idx))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(if is_active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_active {
                        rgba(0x38bd_f81e)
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
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_active_target(target_id.clone(), cx);
                    }))
                    .child(div().size(px(6.0)).rounded_full().bg(rgb(dot_color)))
                    .child(target.target_id.clone())
            })
            .collect();

        let active_theme = self.scene.as_ref().and_then(|s| s.theme.as_deref());
        let theme_pills: Vec<_> = SCENE_THEME_PRESETS
            .iter()
            .enumerate()
            .map(|(i, preset)| {
                let is_cur = active_theme == Some(preset.id);
                let pid = preset.id;
                div()
                    .id(("scene-theme-pill", i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.0))
                    .bg(if is_cur {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_INSET)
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
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.deck_apply_scene_theme(pid, cx);
                    }))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded_full()
                            .bg(rgb(preset.accent_bg))
                            .border_1()
                            .border_color(rgb(preset.card_bg)),
                    )
                    .child(preset.name)
            })
            .collect();

        div()
            .h(px(40.0))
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
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.0))
                    // Brand mark + revision readout (tabular)
                    .child(
                        div()
                            .h(px(24.0))
                            .px_2()
                            .rounded_md()
                            .bg(rgb(BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(BORDER_STRONG))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(ui_icon(IconName::LayoutDashboard, 13.0, ACCENT))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Platen"),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(rev_badge),
                            ),
                    )
                    // Segmented View Switcher
                    .child(
                        div()
                            .p_0p5()
                            .rounded_md()
                            .bg(rgb(BG_INSET))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                div()
                                    .id("nav-deck-console")
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if is_console {
                                        rgb(ACCENT_CTA)
                                    } else {
                                        rgb(BG_INSET)
                                    })
                                    .text_color(if is_console {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_active_page(ActivePage::DeckConsole, cx);
                                    }))
                                    .child("Deck Console"),
                            )
                            .child(
                                div()
                                    .id("nav-meta-studio")
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if is_studio {
                                        rgb(ACCENT_CTA)
                                    } else {
                                        rgb(BG_INSET)
                                    })
                                    .text_color(if is_studio {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_active_page(ActivePage::MetaWidgetStudio, cx);
                                    }))
                                    .child("Studio")
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .px_1()
                                            .rounded_sm()
                                            .bg(rgba(0x090d_1366))
                                            .text_size(px(9.5))
                                            .text_color(if self.studio.dirty {
                                                rgb(SEMANTIC_WARN)
                                            } else {
                                                rgb(TEXT_SECONDARY)
                                            })
                                            .child(studio_badge),
                                    ),
                            ),
                    )
                    // Undo / Redo toolbar buttons (Ctrl+Z / Ctrl+Y)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                icon_action_btn(
                                    "hdr-undo",
                                    IconName::Undo2,
                                    if undo_n > 0 {
                                        Some(format!("{undo_n}"))
                                    } else {
                                        None
                                    },
                                    can_undo,
                                )
                                .when(can_undo, |el| {
                                    el.on_click(cx.listener(|view, _, window, cx| {
                                        view.trigger_undo(window, cx);
                                    }))
                                }),
                            )
                            .child(
                                icon_action_btn("hdr-redo", IconName::Redo2, None, can_redo).when(
                                    can_redo,
                                    |el| {
                                        el.on_click(cx.listener(|view, _, window, cx| {
                                            view.trigger_redo(window, cx);
                                        }))
                                    },
                                ),
                            ),
                    )
                    // Workspace panel visibility toggles (Left Library + Right Inspector)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child({
                                let left_open = if is_console {
                                    self.workspace_ui.deck_sidebar_open
                                } else {
                                    self.workspace_ui.studio_sidebar_open
                                };
                                panel_toggle_btn(
                                    "hdr-toggle-left",
                                    IconName::PanelLeft,
                                    "Library",
                                    left_open,
                                )
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        if is_console {
                                            view.workspace_ui.deck_sidebar_open =
                                                !view.workspace_ui.deck_sidebar_open;
                                        } else {
                                            view.workspace_ui.studio_sidebar_open =
                                                !view.workspace_ui.studio_sidebar_open;
                                        }
                                        cx.notify();
                                    },
                                ))
                            })
                            .child({
                                let right_open = if is_console {
                                    self.workspace_ui.deck_inspector_open
                                } else {
                                    self.workspace_ui.studio_inspector_open
                                };
                                panel_toggle_btn(
                                    "hdr-toggle-right",
                                    IconName::Inspector,
                                    "Inspector",
                                    right_open,
                                )
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        if is_console {
                                            view.workspace_ui.deck_inspector_open =
                                                !view.workspace_ui.deck_inspector_open;
                                        } else {
                                            view.workspace_ui.studio_inspector_open =
                                                !view.workspace_ui.studio_inspector_open;
                                        }
                                        cx.notify();
                                    },
                                ))
                            }),
                    )
                    // Inline Targets on Deck Console
                    .when(is_console, |el| {
                        el.child(div().w(px(1.0)).h(px(18.0)).bg(rgb(BORDER_SUBTLE)))
                            .child(div().flex().items_center().gap_1().children(
                                if target_chips.is_empty() {
                                    vec![
                                        div()
                                            .id("no-targets-placeholder")
                                            .text_size(px(10.5))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("No targets")
                                            .into_any_element(),
                                    ]
                                } else {
                                    target_chips
                                        .into_iter()
                                        .map(IntoElement::into_any_element)
                                        .collect()
                                },
                            ))
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    // Scene Theme Preset quick switcher (Deck Console)
                    .when(is_console && self.scene.is_some(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(ui_icon(IconName::Palette, 12.0, TEXT_MUTED))
                                .children(theme_pills),
                        )
                        .child(div().w(px(1.0)).h(px(16.0)).bg(rgb(BORDER_SUBTLE)))
                    })
                    .child(self.render_live_data_pill("hdr-live-data", cx))
                    // Connection Status Indicator
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(rgba(self.status.pill_bg_rgba()))
                            .border_1()
                            .border_color(rgb(self.status.dot_color()))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(
                                div()
                                    .size(px(6.0))
                                    .rounded_full()
                                    .bg(rgb(self.status.dot_color())),
                            )
                            .child(self.status.label()),
                    )
                    .child(
                        action_button("btn-ping-toast", "Ping", false).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.send_ping_toast(cx);
                            },
                        )),
                    )
                    .child(
                        icon_action_btn("btn-refresh", IconName::RefreshCw, None, true).on_click(
                            cx.listener(|view, _, _, cx| {
                                view.trigger_refresh(cx);
                            }),
                        ),
                    ),
            )
    }

    pub(crate) fn render_banner(&self) -> Option<impl IntoElement> {
        let (tone, msg) = self.banner.as_ref()?;
        let (border_c, text_c, bg_rgba, icon) = match tone {
            BannerTone::Info => (BORDER_SUBTLE, TEXT_SECONDARY, 0x1016_1fff, IconName::Info),
            BannerTone::Success => (
                SEMANTIC_SUCCESS,
                SEMANTIC_SUCCESS,
                0x22c5_5e14,
                IconName::CircleCheck,
            ),
            BannerTone::Error => (
                SEMANTIC_DANGER,
                SEMANTIC_DANGER,
                0xef44_4418,
                IconName::CircleAlert,
            ),
        };
        Some(
            div()
                .flex_shrink_0()
                .px_2p5()
                .py_1()
                .rounded_md()
                .bg(rgba(bg_rgba))
                .border_1()
                .border_color(rgb(border_c))
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(px(11.0))
                .text_color(rgb(text_c))
                .child(ui_icon(icon, 13.0, text_c))
                .child(msg.clone()),
        )
    }

    pub(crate) fn render_preview_active_pill(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let active = self.preview_active;
        div()
            .id(id)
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
            .bg(if active {
                rgba(0xf59e_0b24)
            } else {
                rgb(BG_ELEVATED)
            })
            .border_color(if active {
                rgb(SEMANTIC_WARN)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .text_color(if active {
                rgb(SEMANTIC_WARN)
            } else {
                rgb(TEXT_SECONDARY)
            })
            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
            .on_click(cx.listener(|view, _, _, cx| {
                view.toggle_preview_active(cx);
            }))
            .child(div().size(px(6.0)).rounded_full().bg(if active {
                rgb(SEMANTIC_WARN)
            } else {
                rgb(TEXT_MUTED)
            }))
            .child(if active {
                "Active State"
            } else {
                "Default State"
            })
    }

    pub(crate) fn render_live_data_pill(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let on = self.live_preview_enabled;
        let has_live = self.live_state.is_some();
        div()
            .id(id)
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
            .bg(if on {
                rgba(0x22c5_5e1e)
            } else {
                rgb(BG_ELEVATED)
            })
            .border_color(if on {
                rgb(SEMANTIC_SUCCESS)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .text_color(if on {
                rgb(SEMANTIC_SUCCESS)
            } else {
                rgb(TEXT_SECONDARY)
            })
            .hover(|s| s.border_color(rgb(BORDER_STRONG)))
            .on_click(cx.listener(|view, _, _, cx| {
                view.toggle_live_preview(cx);
            }))
            .child(div().size(px(6.0)).rounded_full().bg(if on && has_live {
                rgb(SEMANTIC_SUCCESS)
            } else if on {
                rgb(SEMANTIC_WARN)
            } else {
                rgb(TEXT_MUTED)
            }))
            .child(if on { "Live Data: ON" } else { "Live Data" })
    }

    // --- Unified Live Data Binding Picker (Shared by Deck Widgets & Studio Nodes) ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_binding_picker(
        &self,
        id_prefix: &'static str,
        current_bind: Option<&str>,
        for_studio: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let bind_input = if for_studio {
            &self.inputs.node_bind
        } else {
            &self.inputs.widget_bind
        };
        let connected_dev = self.first_connected_device();
        let live_val = current_bind.and_then(|b| {
            self.live_state
                .as_ref()
                .and_then(|ls| resolve_live_binding_text(b, ls, connected_dev))
        });

        let friendly_current = current_bind.map(friendly_binding_label);

        let mut section = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(section_label("Live Data"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when_some(current_bind, |el, _| {
                                el.child(
                                    div()
                                        .id((id_prefix, 901usize))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .bg(rgb(BG_ELEVATED))
                                        .cursor_pointer()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .hover(|s| {
                                            s.border_color(rgb(SEMANTIC_DANGER))
                                                .text_color(rgb(SEMANTIC_DANGER))
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.apply_target_binding(None, window, cx);
                                        }))
                                        .child("Clear"),
                                )
                            })
                            .child(
                                div()
                                    .id((id_prefix, 900usize))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(if self.binding_picker_open {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(BORDER_SUBTLE)
                                    })
                                    .bg(rgb(BG_ELEVATED))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.binding_picker_open = !view.binding_picker_open;
                                        cx.notify();
                                    }))
                                    .child(if self.binding_picker_open {
                                        "Hide List"
                                    } else {
                                        "Choose Data"
                                    })
                                    .child(ui_icon(
                                        if self.binding_picker_open {
                                            IconName::ChevronUp
                                        } else {
                                            IconName::ChevronDown
                                        },
                                        11.0,
                                        TEXT_SECONDARY,
                                    )),
                            ),
                    ),
            )
            .when_some(friendly_current, |el, label| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(rgb(BG_INSET))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(TEXT_PRIMARY))
                                .child(label),
                        )
                        .when_some(live_val.clone(), |row, val| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgba(0x22c5_5e18))
                                    .border_1()
                                    .border_color(rgb(SEMANTIC_SUCCESS))
                                    .font_family("Consolas")
                                    .text_size(px(9.5))
                                    .text_color(rgb(SEMANTIC_SUCCESS))
                                    .child(val),
                            )
                        }),
                )
            })
            .child(
                div().flex().items_center().gap_1().child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(Input::new(bind_input).xsmall()),
                ),
            );

        if self.binding_picker_open {
            let categories = [
                BindingCategory::Media,
                BindingCategory::Audio,
                BindingCategory::System,
                BindingCategory::Clock,
                BindingCategory::HostDeck,
            ];
            let mut cat_blocks = div()
                .p_1p5()
                .rounded_md()
                .bg(rgb(BG_INSET))
                .border_1()
                .border_color(rgb(BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap_1p5();

            for (cat_i, cat) in categories.iter().enumerate() {
                let pills: Vec<_> = DATA_BINDINGS
                    .iter()
                    .enumerate()
                    .filter(|(_, spec)| spec.category == *cat)
                    .map(|(i, spec)| {
                        let is_sel = current_bind == Some(spec.key);
                        let key = spec.key;
                        let live_preview = self
                            .live_state
                            .as_ref()
                            .and_then(|ls| resolve_live_binding_text(key, ls, connected_dev))
                            .unwrap_or_else(|| spec.sample_value.to_owned());

                        div()
                            .id((id_prefix, 1000usize + cat_i * 100 + i))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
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
                            .hover(|s| s.border_color(rgb(ACCENT)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.apply_target_binding(Some(key.to_owned()), window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if is_sel {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .child(spec.label),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(9.0))
                                    .text_color(if self.live_state.is_some() {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    })
                                    .child(live_preview),
                            )
                    })
                    .collect();

                cat_blocks = cat_blocks.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(TEXT_MUTED))
                                .child(cat.label()),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(pills)),
                );
            }
            section = section.child(cat_blocks);
        }

        section
    }

    // --- Unified Full Action Builder (Shared by Deck Widgets & Studio Nodes) ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_action_builder(
        &self,
        id_prefix: &'static str,
        summary: String,
        lua_scripts: Option<&[String]>,
        cx: &mut Context<Self>,
    ) -> Div {
        let draft = &self.action_draft;
        let kind = draft.kind;
        let kind_desc = kind.description();
        let is_release_all = kind == ActionKindChoice::ReleaseAll;
        let lua_badge_text = lua_scripts
            .filter(|scripts| !scripts.is_empty())
            .map(|scripts| {
                let files = scripts
                    .iter()
                    .map(|s| {
                        if std::path::Path::new(s)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
                        {
                            s.clone()
                        } else {
                            format!("{s}.lua")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("Handled by Lua script: {files}")
            });
        let render_desc_card = || {
            div()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(if is_release_all {
                    rgba(0xf59e_0b14)
                } else {
                    rgba(0x161f_2c88)
                })
                .border_1()
                .border_color(if is_release_all {
                    rgb(SEMANTIC_WARN)
                } else {
                    rgb(BORDER_SUBTLE)
                })
                .flex()
                .items_start()
                .gap_1p5()
                .child(div().pt(px(1.0)).child(ui_icon(
                    if is_release_all {
                        IconName::TriangleAlert
                    } else {
                        IconName::Info
                    },
                    11.0,
                    if is_release_all {
                        SEMANTIC_WARN
                    } else {
                        TEXT_MUTED
                    },
                )))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(10.0))
                        .text_color(if is_release_all {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_SECONDARY)
                        })
                        .child(kind_desc),
                )
        };

        let kind_pills: Vec<_> = ActionKindChoice::ALL
            .iter()
            .enumerate()
            .map(|(i, &choice)| {
                let is_sel = kind == choice;
                div()
                    .id((id_prefix, 2000usize + i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(9.5))
                    .font_weight(if is_sel {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_sel {
                        rgb(ACCENT_CTA)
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
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_action_builder_kind(choice, window, cx);
                    }))
                    .child(choice.label())
            })
            .collect();

        let mut section = div()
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
                    .gap_1()
                    .child(section_label("What It Does"))
                    .child(
                        div()
                            .id((id_prefix, 1999usize))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(if self.action_builder_open {
                                rgb(ACCENT)
                            } else {
                                rgb(BORDER_SUBTLE)
                            })
                            .bg(rgb(BG_ELEVATED))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_PRIMARY))
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.action_builder_open = !view.action_builder_open;
                                cx.notify();
                            }))
                            .child(if self.action_builder_open {
                                "Done"
                            } else {
                                "Change Action"
                            })
                            .child(ui_icon(
                                if self.action_builder_open {
                                    IconName::ChevronUp
                                } else {
                                    IconName::ChevronDown
                                },
                                11.0,
                                TEXT_SECONDARY,
                            )),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(BG_INSET))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .text_size(px(10.5))
                    .text_color(if kind == ActionKindChoice::None {
                        rgb(TEXT_MUTED)
                    } else {
                        rgb(TEXT_PRIMARY)
                    })
                    .child(summary),
            )
            .when_some(lua_badge_text, |el, badge| {
                el.child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(rgba(0xa855_f71a))
                        .border_1()
                        .border_color(rgb(SEMANTIC_LUA))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(ui_icon(IconName::SquareTerminal, 11.0, SEMANTIC_LUA))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(SEMANTIC_LUA))
                                .child(badge),
                        ),
                )
            })
            .when(!self.action_builder_open, |el| el.child(render_desc_card()));

        if self.action_builder_open {
            let mut body = div()
                .p_1p5()
                .rounded_md()
                .bg(rgb(BG_INSET))
                .border_1()
                .border_color(rgb(BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(div().flex().flex_wrap().gap_1().children(kind_pills))
                .child(render_desc_card());

            // Variant-specific parameters
            match kind {
                ActionKindChoice::None
                | ActionKindChoice::CycleTarget
                | ActionKindChoice::GetStats
                | ActionKindChoice::ReleaseAll => {}
                ActionKindChoice::Media => {
                    let media_pills: Vec<_> = MEDIA_COMMANDS
                        .iter()
                        .enumerate()
                        .map(|(i, &(cmd, lbl))| {
                            let is_sel = draft.primary == cmd;
                            div()
                                .id((id_prefix, 2100usize + i))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .cursor_pointer()
                                .text_size(px(9.5))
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
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    cmd.clone_into(&mut view.action_draft.primary);
                                    view.sync_action_inputs_now(true, window, cx);
                                    view.apply_current_action_draft(cx);
                                }))
                                .child(lbl)
                        })
                        .collect();
                    body = body.child(div().flex().flex_wrap().gap_1().children(media_pills));
                }
                ActionKindChoice::NamedHotkey => {
                    let presets: Vec<_> = NAMED_HOTKEY_PRESETS
                        .iter()
                        .enumerate()
                        .map(|(i, &hk)| {
                            let is_sel = draft.primary == hk;
                            div()
                                .id((id_prefix, 2150usize + i))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .cursor_pointer()
                                .font_family("Consolas")
                                .text_size(px(9.5))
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
                                .text_color(rgb(TEXT_PRIMARY))
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    hk.clone_into(&mut view.action_draft.primary);
                                    view.sync_action_inputs_now(true, window, cx);
                                    view.apply_current_action_draft(cx);
                                }))
                                .child(hk)
                        })
                        .collect();
                    body = body
                        .child(div().flex().flex_wrap().gap_1().children(presets))
                        .child(labeled_input(
                            "Named Hotkey ID",
                            &self.inputs.action_primary,
                        ));
                }
                ActionKindChoice::Hotkey | ActionKindChoice::HoldKey => {
                    let is_hold = draft.kind == ActionKindChoice::HoldKey;
                    let mod_pills: Vec<_> = HOTKEY_MODIFIERS
                        .iter()
                        .enumerate()
                        .map(|(i, &(code, lbl))| {
                            let on = draft.modifiers.iter().any(|m| m == code);
                            div()
                                .id((id_prefix, 2200usize + i))
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .cursor_pointer()
                                .text_size(px(9.5))
                                .bg(if on {
                                    rgba(0x38bd_f822)
                                } else {
                                    rgb(BG_ELEVATED)
                                })
                                .border_color(if on { rgb(ACCENT) } else { rgb(BORDER_SUBTLE) })
                                .text_color(if on {
                                    rgb(TEXT_PRIMARY)
                                } else {
                                    rgb(TEXT_SECONDARY)
                                })
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    if let Some(pos) =
                                        view.action_draft.modifiers.iter().position(|m| m == code)
                                    {
                                        view.action_draft.modifiers.remove(pos);
                                    } else {
                                        view.action_draft.modifiers.push(code.to_owned());
                                    }
                                    view.apply_current_action_draft(cx);
                                }))
                                .child(lbl)
                        })
                        .collect();
                    let label = if is_hold {
                        "Held Key(s) (e.g. f13, a, space)"
                    } else {
                        "Physical Key (e.g. f13, c, 5, space)"
                    };
                    body = body
                        .child(div().flex().flex_wrap().gap_1().children(mod_pills))
                        .child(labeled_input(label, &self.inputs.action_primary));
                }
                ActionKindChoice::TypeText => {
                    body = body.child(labeled_input("Text to Type", &self.inputs.action_primary));
                }
                ActionKindChoice::LaunchApp => {
                    body = body.child(labeled_input(
                        "App ID or Name (e.g. spotify, obs)",
                        &self.inputs.action_primary,
                    ));
                }
                ActionKindChoice::RunProcess => {
                    body = body
                        .child(labeled_input(
                            "Executable Path / Binary",
                            &self.inputs.action_primary,
                        ))
                        .child(labeled_input(
                            "Arguments (space-separated)",
                            &self.inputs.action_secondary,
                        ));
                }
                ActionKindChoice::RunShell => {
                    body = body.child(labeled_input("Shell Command", &self.inputs.action_primary));
                }
                ActionKindChoice::VolumeStep => {
                    body = body.child(
                        div()
                            .flex()
                            .gap_1p5()
                            .child(labeled_input(
                                "Delta (-1000..1000)",
                                &self.inputs.action_number,
                            ))
                            .child(labeled_input(
                                "Target App (blank = master)",
                                &self.inputs.action_secondary,
                            )),
                    );
                }
                ActionKindChoice::VolumeSet => {
                    body = body.child(
                        div()
                            .flex()
                            .gap_1p5()
                            .child(labeled_input("Level (0..1000)", &self.inputs.action_number))
                            .child(labeled_input(
                                "Target App (blank = master)",
                                &self.inputs.action_secondary,
                            )),
                    );
                }
                ActionKindChoice::VolumeSlider => {
                    body = body.child(labeled_input(
                        "Target App (blank = master)",
                        &self.inputs.action_secondary,
                    ));
                }
                ActionKindChoice::SwitchTab => {
                    let tab_pills: Vec<_> = self.scene.as_ref().map_or_default(|s| {
                        s.tabs
                            .iter()
                            .enumerate()
                            .map(|(i, t)| {
                                let tid = t.id.clone();
                                let is_sel = draft.primary == t.id;
                                div()
                                    .id((id_prefix, 2250usize + i))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .text_size(px(9.5))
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
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.action_draft.primary.clone_from(&tid);
                                        view.sync_action_inputs_now(true, window, cx);
                                        view.apply_current_action_draft(cx);
                                    }))
                                    .child(format!("{} ({})", t.title, t.id))
                            })
                            .collect::<Vec<_>>()
                    });
                    body = body
                        .child(div().flex().flex_wrap().gap_1().children(tab_pills))
                        .child(labeled_input("Tab ID", &self.inputs.action_primary));
                }
                ActionKindChoice::SwitchTarget => {
                    let target_pills: Vec<_> = self
                        .targets
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            let tid = t.target_id.clone();
                            let is_sel = draft.primary == t.target_id;
                            div()
                                .id((id_prefix, 2300usize + i))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .cursor_pointer()
                                .text_size(px(9.5))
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
                                .text_color(rgb(TEXT_PRIMARY))
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.action_draft.primary.clone_from(&tid);
                                    view.sync_action_inputs_now(true, window, cx);
                                    view.apply_current_action_draft(cx);
                                }))
                                .child(t.target_id.clone())
                        })
                        .collect();
                    body = body
                        .child(div().flex().flex_wrap().gap_1().children(target_pills))
                        .child(labeled_input("Target ID", &self.inputs.action_primary));
                }
            }

            body = body.child(div().flex().justify_end().child(
                action_button((id_prefix, 2399usize), "Apply Action", true).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.apply_current_action_draft(cx);
                    },
                )),
            ));

            section = section.child(body);
        }

        section
    }

    #[allow(clippy::too_many_lines)]
    fn render_icon_picker_panel(&self, id_prefix: &'static str, cx: &mut Context<Self>) -> Div {
        let filtered = self.icon_picker.filtered_items();
        let total_matches = filtered.len();
        let shown = total_matches.min(self.icon_picker.visible_limit);

        let category_chips: Vec<_> = ICON_PICKER_CATEGORIES
            .iter()
            .enumerate()
            .map(|(i, &cat)| {
                let sel = self.icon_picker.category.eq_ignore_ascii_case(cat);
                div()
                    .id((id_prefix, 400usize + i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(9.5))
                    .bg(if sel {
                        rgb(ACCENT_CTA)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if sel { rgb(ACCENT) } else { rgb(BORDER_SUBTLE) })
                    .text_color(if sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_icon_picker_category(cat, cx);
                    }))
                    .child(cat)
            })
            .collect();

        let icon_tiles: Vec<_> = filtered
            .into_iter()
            .take(shown)
            .enumerate()
            .map(|(i, item)| {
                let name = item.name.clone();
                let spec = IconSpec::named(&name);
                let short_lbl: String = name.chars().take(10).collect();
                div()
                    .id((id_prefix, 500usize + i))
                    .w(px(58.0))
                    .h(px(46.0))
                    .p_1()
                    .rounded_sm()
                    .bg(rgb(BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_0p5()
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.apply_picked_icon_name(&name, cx);
                    }))
                    .child(render_lucide_icon(
                        &spec,
                        18.0,
                        1.0,
                        TEXT_PRIMARY,
                        &self.asset_source,
                    ))
                    .child(
                        div()
                            .text_size(px(8.5))
                            .text_color(rgb(TEXT_SECONDARY))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(short_lbl),
                    )
            })
            .collect();

        div()
            .p_1p5()
            .rounded_md()
            .bg(rgb(BG_VOID))
            .border_1()
            .border_color(rgb(BORDER_STRONG))
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div().flex_1().min_w(px(0.0)).child(
                            Input::new(&self.inputs.icon_search)
                                .xsmall()
                                .cleanable(true),
                        ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family("Consolas")
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("{shown}/{total_matches}")),
                    ),
            )
            .child(div().flex().flex_wrap().gap_1().children(category_chips))
            .child(
                div()
                    .h(px(164.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .id((id_prefix, 41usize))
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.icon_picker.grid_scroll)
                            .flex()
                            .flex_wrap()
                            .content_start()
                            .gap_1()
                            .pb_2()
                            .children(icon_tiles)
                            .when(shown < total_matches, |el| {
                                el.child(
                                    div()
                                        .id((id_prefix, 42usize))
                                        .w_full()
                                        .py_1()
                                        .rounded_sm()
                                        .bg(rgb(BG_ELEVATED))
                                        .border_1()
                                        .border_color(rgb(BORDER_STRONG))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(rgb(ACCENT))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.icon_picker_show_more(cx);
                                        }))
                                        .child(format!(
                                            "Show more ({} remaining)",
                                            total_matches - shown
                                        )),
                                )
                            }),
                    )
                    .child(render_draggable_scrollbar_rail(
                        "rail-icon-picker",
                        self.icon_picker.grid_scroll.clone(),
                        self.is_scrollbar_dragging("rail-icon-picker"),
                        |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                        cx,
                    )),
            )
    }

    // --- Progressive-Disclosure Default Icon Row (Open in Basics / Element) ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_default_icon_editor(
        &self,
        id_prefix: &'static str,
        default_icon: Option<&IconSpec>,
        cx: &mut Context<Self>,
    ) -> Div {
        let picker_here = self.icon_picker.open && self.icon_picker.slot == IconSlot::Default;
        let current_size = default_icon
            .and_then(|s| s.size_px)
            .unwrap_or(ICON_DEFAULT_SIZE_PX);
        let current_stroke = default_icon
            .and_then(|s| s.stroke_width_x10)
            .unwrap_or(ICON_DEFAULT_STROKE_X10);
        let current_tint = default_icon.and_then(|s| s.color_rgb);

        let tint_swatches: Vec<_> = ICON_TINT_SWATCHES
            .iter()
            .enumerate()
            .map(|(i, &(_name, color))| {
                let is_sel = current_tint == Some(color);
                div()
                    .id((id_prefix, 100usize + i))
                    .size(px(15.0))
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
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.icon_picker.slot = IconSlot::Default;
                        view.set_target_icon_tint(Some(color), cx);
                    }))
            })
            .collect();

        let stroke_pills: Vec<_> = ICON_STROKE_PRESETS
            .iter()
            .enumerate()
            .map(|(i, &(label, sw_x10))| {
                let is_sel = current_stroke == sw_x10;
                div()
                    .id((id_prefix, 200usize + i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(9.5))
                    .bg(if is_sel {
                        rgb(ACCENT_CTA)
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
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.icon_picker.slot = IconSlot::Default;
                        view.set_target_icon_stroke(sw_x10, cx);
                    }))
                    .child(label)
            })
            .collect();

        let mut section = div().flex().flex_col().gap_1p5().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.0))
                        .child(if let Some(spec) = default_icon {
                            div()
                                .size(px(26.0))
                                .rounded_sm()
                                .bg(rgb(BG_INSET))
                                .border_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(render_lucide_icon(
                                    spec,
                                    18.0,
                                    1.0,
                                    TEXT_PRIMARY,
                                    &self.asset_source,
                                ))
                                .into_any_element()
                        } else {
                            div()
                                .size(px(26.0))
                                .rounded_sm()
                                .bg(rgb(BG_INSET))
                                .border_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(ui_icon(IconName::Frame, 12.0, TEXT_MUTED))
                                .into_any_element()
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .child("Icon"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if default_icon.is_some() {
                                            rgb(TEXT_PRIMARY)
                                        } else {
                                            rgb(TEXT_MUTED)
                                        })
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(
                                            default_icon.map_or_else(
                                                || "None".to_owned(),
                                                |s| s.name.clone(),
                                            ),
                                        ),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            action_button(
                                (id_prefix, 20usize),
                                if picker_here { "Done" } else { "Choose Icon" },
                                false,
                            )
                            .on_click(cx.listener(
                                |view, _, window, cx| {
                                    if view.icon_picker.open
                                        && view.icon_picker.slot == IconSlot::Default
                                    {
                                        view.icon_picker.open = false;
                                        cx.notify();
                                    } else {
                                        view.icon_picker.slot = IconSlot::Default;
                                        if view.icon_picker.open {
                                            cx.notify();
                                        } else {
                                            view.toggle_icon_picker(window, cx);
                                        }
                                    }
                                },
                            )),
                        )
                        .when(default_icon.is_some(), |el| {
                            el.child(
                                icon_action_btn((id_prefix, 21usize), IconName::Close, None, true)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.icon_picker.slot = IconSlot::Default;
                                        view.clear_target_icon(cx);
                                    })),
                            )
                        }),
                ),
        );

        if default_icon.is_some() {
            section =
                section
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
                                            .child("Size"),
                                    )
                                    .child(
                                        icon_step_btn((id_prefix, 22usize), IconName::Minus)
                                            .on_click(cx.listener(|v, _, _, cx| {
                                                v.icon_picker.slot = IconSlot::Default;
                                                v.step_target_icon_size(-4, cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(format!("{current_size}px")),
                                    )
                                    .child(
                                        icon_step_btn((id_prefix, 23usize), IconName::Plus)
                                            .on_click(cx.listener(|v, _, _, cx| {
                                                v.icon_picker.slot = IconSlot::Default;
                                                v.step_target_icon_size(4, cx);
                                            })),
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
                                            .child("Stroke"),
                                    )
                                    .children(stroke_pills),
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
                                    .child("Tint"),
                            )
                            .children(tint_swatches)
                            .child(
                                div()
                                    .id((id_prefix, 199usize))
                                    .px_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .cursor_pointer()
                                    .text_size(px(9.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.icon_picker.slot = IconSlot::Default;
                                        v.set_target_icon_tint(None, cx);
                                    }))
                                    .child("Auto"),
                            ),
                    );
        }

        if picker_here {
            section = section.child(self.render_icon_picker_panel(id_prefix, cx));
        }

        section
    }

    // --- Progressive-Disclosure Active State Overrides (Collapsed by Default) ---

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn render_active_state_editor(
        &self,
        id_prefix: &'static str,
        active_icon: Option<&IconSpec>,
        active_surface_rgb: Option<u32>,
        active_text_rgb: Option<u32>,
        for_studio: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let picker_here = self.icon_picker.open && self.icon_picker.slot == IconSlot::Active;
        let active_label_input = if for_studio {
            &self.inputs.node_active_label
        } else {
            &self.inputs.widget_active_label
        };

        let surface_active_swatches: Vec<_> = [
            0x001E_293B,
            0x0025_63EB,
            0x0005_9669,
            0x00B4_5309,
            0x0099_1B1B,
            0x007C_3AED,
        ]
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let is_sel = active_surface_rgb == Some(c);
            div()
                .id((id_prefix, 300usize + i))
                .size(px(15.0))
                .rounded_sm()
                .bg(rgb(c))
                .border_1()
                .border_color(if is_sel {
                    rgb(TEXT_PRIMARY)
                } else {
                    rgb(BORDER_STRONG)
                })
                .cursor_pointer()
                .hover(|s| s.border_color(rgb(ACCENT)))
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.set_target_active_bg(Some(c), cx);
                }))
        })
        .collect();

        let ink_active_swatches: Vec<_> = [0x00F8_FAFC, 0x0038_BDF8, 0x0022_C55E, 0x00F5_9E0B]
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                let is_sel = active_text_rgb == Some(c);
                div()
                    .id((id_prefix, 350usize + i))
                    .size(px(15.0))
                    .rounded_sm()
                    .bg(rgb(c))
                    .border_1()
                    .border_color(if is_sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(BORDER_STRONG)
                    })
                    .cursor_pointer()
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_target_active_fg(Some(c), cx);
                    }))
            })
            .collect();

        let mut section = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.0))
                            .child(if let Some(spec) = active_icon {
                                div()
                                    .size(px(24.0))
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(render_lucide_icon(
                                        spec,
                                        16.0,
                                        1.0,
                                        TEXT_PRIMARY,
                                        &self.asset_source,
                                    ))
                                    .into_any_element()
                            } else {
                                div()
                                    .size(px(24.0))
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(ui_icon(IconName::Frame, 11.0, TEXT_MUTED))
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if active_icon.is_some() {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    })
                                    .child(active_icon.map_or_else(
                                        || "Active icon: None".to_owned(),
                                        |s| format!("Active: {}", s.name),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                action_button(
                                    (id_prefix, 620usize),
                                    if picker_here { "Done" } else { "Pick Active" },
                                    false,
                                )
                                .on_click(cx.listener(
                                    |view, _, window, cx| {
                                        if view.icon_picker.open
                                            && view.icon_picker.slot == IconSlot::Active
                                        {
                                            view.icon_picker.open = false;
                                            cx.notify();
                                        } else {
                                            view.icon_picker.slot = IconSlot::Active;
                                            if view.icon_picker.open {
                                                cx.notify();
                                            } else {
                                                view.toggle_icon_picker(window, cx);
                                            }
                                        }
                                    },
                                )),
                            )
                            .when(active_icon.is_some(), |el| {
                                el.child(
                                    icon_action_btn(
                                        (id_prefix, 621usize),
                                        IconName::Close,
                                        None,
                                        true,
                                    )
                                    .on_click(cx.listener(
                                        |view, _, _, cx| {
                                            view.icon_picker.slot = IconSlot::Active;
                                            view.clear_target_icon(cx);
                                        },
                                    )),
                                )
                            }),
                    ),
            )
            .child(labeled_input("Active Label", active_label_input))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_MUTED))
                            .child("Active BG"),
                    )
                    .children(surface_active_swatches)
                    .child(
                        div()
                            .id((id_prefix, 349usize))
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .cursor_pointer()
                            .text_size(px(9.0))
                            .text_color(rgb(TEXT_MUTED))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.set_target_active_bg(None, cx);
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
                            .child("Active FG"),
                    )
                    .children(ink_active_swatches)
                    .child(
                        div()
                            .id((id_prefix, 399usize))
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .cursor_pointer()
                            .text_size(px(9.0))
                            .text_color(rgb(TEXT_MUTED))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.set_target_active_fg(None, cx);
                            }))
                            .child("None"),
                    ),
            );

        if picker_here {
            section = section.child(self.render_icon_picker_panel(id_prefix, cx));
        }

        section
    }

    // --- Root-Layer Viewport-Clamped Right-Click Context Menu Overlay ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_context_menu_overlay(
        &self,
        vp: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let menu = self.context_menu.as_ref()?;
        let vp_w = f32::from(vp.width).max(320.0);
        let vp_h = f32::from(vp.height).max(240.0);

        let (menu_w, est_h, items_body) = match &menu.target {
            ContextMenuTarget::DeckWidget { widget_id } => {
                let wid = widget_id.clone();
                let widget = self
                    .active_tab()
                    .and_then(|t| t.widgets.iter().find(|w| w.id == wid));
                let is_composite = widget.is_some_and(|w| w.kind == WidgetKind::Composite);
                let has_style_clip = self.style_clipboard.is_some();
                let other_tabs: Vec<(String, String)> = self.scene.as_ref().map_or_default(|s| {
                    let cur_id = self.active_tab().map(|t| t.id.as_str());
                    s.tabs
                        .iter()
                        .filter(|t| Some(t.id.as_str()) != cur_id)
                        .map(|t| (t.id.clone(), t.title.clone()))
                        .collect()
                });

                let mut col = div().flex().flex_col().gap_0p5();
                let mut rows = 6usize;

                if is_composite {
                    rows += 1;
                    col = col.child(
                        ctx_menu_item("ctx-dw-studio", "Edit Layout in Studio", None, false, true)
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.edit_selected_composite_in_studio(window, cx);
                            })),
                    );
                }

                col = col
                    .child(
                        ctx_menu_item("ctx-dw-dup", "Duplicate", Some("Ctrl+D"), false, true)
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_duplicate_selected_widget(window, cx);
                            })),
                    )
                    .child({
                        let wid_save = wid.clone();
                        ctx_menu_item("ctx-dw-save-lib", "Save to Library", None, false, true)
                            .on_click(cx.listener(move |v, _, _, cx| {
                                v.close_context_menu(cx);
                                v.deck_save_widget_to_library(&wid_save, cx);
                            }))
                    })
                    .child(ctx_menu_divider())
                    .child({
                        let wid_c = wid.clone();
                        ctx_menu_item("ctx-dw-copy-style", "Copy Style", None, false, true)
                            .on_click(cx.listener(move |v, _, _, cx| {
                                v.close_context_menu(cx);
                                v.deck_copy_widget_style(&wid_c, cx);
                            }))
                    })
                    .child({
                        let wid_p = wid.clone();
                        ctx_menu_item(
                            "ctx-dw-paste-style",
                            "Paste Style",
                            None,
                            false,
                            has_style_clip,
                        )
                        .when(has_style_clip, |el| {
                            el.on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_paste_widget_style(&wid_p, window, cx);
                            }))
                        })
                    })
                    .child({
                        let wid_r = wid.clone();
                        ctx_menu_item("ctx-dw-reset-colors", "Reset Colors", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_reset_widget_colors(&wid_r, window, cx);
                            }))
                    });

                if !other_tabs.is_empty() {
                    rows += other_tabs.len() + 1;
                    col = col
                        .child(ctx_menu_divider())
                        .child(ctx_menu_heading("Move to Tab"));
                    for (i, (tid, title)) in other_tabs.into_iter().enumerate() {
                        let wid_m = wid.clone();
                        col = col.child(
                            ctx_menu_item(
                                ("ctx-dw-move-tab", i),
                                format!("-> {title}"),
                                None,
                                false,
                                true,
                            )
                            .on_click(cx.listener(
                                move |v, _, window, cx| {
                                    v.close_context_menu(cx);
                                    v.deck_move_widget_to_tab(&wid_m, &tid, window, cx);
                                },
                            )),
                        );
                    }
                }

                col = col.child(ctx_menu_divider()).child(
                    ctx_menu_item("ctx-dw-del", "Delete Widget", Some("Del"), true, true).on_click(
                        cx.listener(|v, _, window, cx| {
                            v.close_context_menu(cx);
                            v.deck_delete_selected_widget(window, cx);
                        }),
                    ),
                );

                (224.0f32, (rows as f32 * 28.0 + 36.0).min(420.0), col)
            }
            ContextMenuTarget::DeckEmptyCell { col: ec, row: er } => {
                let (c, r) = (*ec, *er);
                let col = div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(ctx_menu_heading(format!("Cell ({c}, {r})")))
                    .child(
                        ctx_menu_item("ctx-ec-btn", "Add Button Here", None, false, true).on_click(
                            cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_add_basic_widget_at(WidgetKind::Button, c, r, window, cx);
                            }),
                        ),
                    )
                    .child(
                        ctx_menu_item("ctx-ec-sld", "Add Volume Slider Here", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_add_basic_widget_at(WidgetKind::Slider, c, r, window, cx);
                            })),
                    )
                    .child(
                        ctx_menu_item("ctx-ec-gauge", "Add Gauge Here", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_add_basic_widget_at(WidgetKind::Gauge, c, r, window, cx);
                            })),
                    )
                    .child(
                        ctx_menu_item("ctx-ec-clock", "Add Clock Here", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_add_basic_widget_at(WidgetKind::Clock, c, r, window, cx);
                            })),
                    )
                    .child(ctx_menu_divider())
                    .child(ctx_menu_heading("Place Starter Widget"))
                    .child(
                        ctx_menu_item("ctx-ec-media", "Place Media Player", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_drop_template_at_cell("media_player", c, r, window, cx);
                            })),
                    )
                    .child(
                        ctx_menu_item("ctx-ec-vol", "Place Volume Strip", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_drop_template_at_cell("volume_strip", c, r, window, cx);
                            })),
                    )
                    .child(
                        ctx_menu_item("ctx-ec-sys", "Place System Monitor", None, false, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.deck_drop_template_at_cell("sys_monitor", c, r, window, cx);
                            })),
                    );
                (224.0f32, 260.0f32, col)
            }
            ContextMenuTarget::StudioNode { node_idx } => {
                let idx = *node_idx;
                let node = self.studio.draft.nodes.get(idx);
                let is_container = node.is_some_and(|n| n.kind.is_container());
                let is_non_root = idx > 0;
                let add_heading = if is_container {
                    "Add Child"
                } else {
                    "Insert After"
                };

                let add_chips: Vec<_> = [
                    (CompositeNodeKind::Button, "Button"),
                    (CompositeNodeKind::Label, "Label"),
                    (CompositeNodeKind::Image, "Image"),
                    (CompositeNodeKind::Slider, "Slider"),
                    (CompositeNodeKind::Bar, "Bar"),
                    (CompositeNodeKind::Row, "Row"),
                    (CompositeNodeKind::Col, "Col"),
                    (CompositeNodeKind::Spacer, "Spacer"),
                ]
                .into_iter()
                .enumerate()
                .map(|(i, (kind, lbl))| {
                    div()
                        .id(("ctx-sn-add", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(rgb(BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .cursor_pointer()
                        .text_size(px(10.0))
                        .text_color(rgb(TEXT_PRIMARY))
                        .hover(|s| s.border_color(rgb(ACCENT)).bg(rgba(0x38bd_f81c)))
                        .on_click(cx.listener(move |v, _, window, cx| {
                            v.close_context_menu(cx);
                            v.studio_insert_child_or_after(idx, kind, window, cx);
                        }))
                        .child(lbl)
                })
                .collect();

                let mut col = div().flex().flex_col().gap_0p5();
                if is_non_root {
                    col = col.child(
                        ctx_menu_item("ctx-sn-dup", "Duplicate Node", Some("Ctrl+D"), false, true)
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.studio_duplicate_selected(window, cx);
                            })),
                    );
                }
                col = col
                    .child(
                        ctx_menu_item("ctx-sn-wrap-row", "Wrap in Row", None, false, true)
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.studio_wrap_selected(CompositeNodeKind::Row, window, cx);
                            })),
                    )
                    .child(
                        ctx_menu_item("ctx-sn-wrap-col", "Wrap in Column", None, false, true)
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.studio_wrap_selected(CompositeNodeKind::Col, window, cx);
                            })),
                    );
                if is_container {
                    col = col.child(
                        ctx_menu_item("ctx-sn-flip", "Flip Row <-> Column", None, false, true)
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.close_context_menu(cx);
                                v.studio_flip_selected(cx);
                            })),
                    );
                }
                if is_container && is_non_root {
                    col = col.child(
                        ctx_menu_item("ctx-sn-unwrap", "Unwrap Container", None, false, true)
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.studio_unwrap_selected(window, cx);
                            })),
                    );
                }
                col =
                    col.child(ctx_menu_divider())
                        .child(ctx_menu_heading(add_heading))
                        .child(
                            div()
                                .px_1()
                                .py_0p5()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .children(add_chips),
                        )
                        .child(ctx_menu_divider())
                        .child(
                            ctx_menu_item("ctx-sn-reset", "Reset Styling", None, false, true)
                                .on_click(cx.listener(move |v, _, window, cx| {
                                    v.close_context_menu(cx);
                                    v.studio_reset_node_styling(idx, window, cx);
                                })),
                        );
                if is_non_root {
                    col = col.child(
                        ctx_menu_item("ctx-sn-del", "Delete Node", Some("Del"), true, true)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.close_context_menu(cx);
                                v.studio_delete_node(idx, window, cx);
                            })),
                    );
                }

                (236.0f32, 330.0f32, col)
            }
        };

        let clamped_x = f32::from(menu.pos.x).clamp(8.0, (vp_w - menu_w - 8.0).max(8.0));
        let clamped_y = f32::from(menu.pos.y).clamp(8.0, (vp_h - est_h - 8.0).max(8.0));

        Some(
            div()
                .id("ctx-menu-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _, _, cx| {
                        v.close_context_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|v, _, _, cx| {
                        v.close_context_menu(cx);
                    }),
                )
                .child(
                    div()
                        .id("ctx-menu-surface")
                        .absolute()
                        .left(px(clamped_x))
                        .top(px(clamped_y))
                        .w(px(menu_w))
                        .p_1p5()
                        .rounded_lg()
                        .bg(rgb(BG_SURFACE))
                        .border_1()
                        .border_color(rgb(BORDER_STRONG))
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(items_body),
                ),
        )
    }
}

// --- Shared Operate-Mode Atomic UI Controls ---

pub(crate) fn panel_toggle_btn(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    label: &'static str,
    active: bool,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .border_1()
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(10.5))
        .font_weight(FontWeight::MEDIUM)
        .bg(if active {
            rgba(0x38bd_f818)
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
        .child(ui_icon(
            icon,
            12.0,
            if active { ACCENT } else { TEXT_MUTED },
        ))
        .child(label)
}

pub(crate) fn disclosure_header(
    id: impl Into<gpui::ElementId>,
    title: &'static str,
    is_open: bool,
    summary_badge: Option<String>,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .py_1()
        .px_1p5()
        .rounded_sm()
        .cursor_pointer()
        .bg(if is_open {
            rgb(BG_ELEVATED)
        } else {
            rgb(BG_INSET)
        })
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .hover(|s| s.border_color(rgb(BORDER_STRONG)))
        .flex()
        .items_center()
        .justify_between()
        .gap_1p5()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w(px(0.0))
                .child(ui_icon(
                    if is_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    },
                    11.0,
                    TEXT_SECONDARY,
                ))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child(title),
                ),
        )
        .when_some(summary_badge, |el, badge| {
            el.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(150.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgba(0x38bd_f818))
                    .text_size(px(9.0))
                    .text_color(rgb(ACCENT))
                    .child(badge),
            )
        })
}

fn ctx_menu_item(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
    danger: bool,
    enabled: bool,
) -> gpui::Stateful<Div> {
    let text_c = if !enabled {
        TEXT_MUTED
    } else if danger {
        SEMANTIC_DANGER
    } else {
        TEXT_PRIMARY
    };
    div()
        .id(id)
        .w_full()
        .px_2()
        .py_1()
        .rounded_sm()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(text_c))
        .when(enabled, |el| {
            el.cursor_pointer().hover(move |s| {
                s.bg(if danger {
                    rgba(0xef44_4424)
                } else {
                    rgb(BG_ELEVATED)
                })
            })
        })
        .child(label.into())
        .when_some(shortcut, |el, sc| {
            el.child(
                div()
                    .font_family("Consolas")
                    .text_size(px(9.5))
                    .text_color(rgb(TEXT_MUTED))
                    .child(sc),
            )
        })
}

fn ctx_menu_divider() -> Div {
    div().my_0p5().h(px(1.0)).w_full().bg(rgb(BORDER_SUBTLE))
}

fn ctx_menu_heading(label: impl Into<SharedString>) -> Div {
    div()
        .px_2()
        .py_0p5()
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT_MUTED))
        .child(label.into())
}

pub(crate) fn section_label(title: &'static str) -> Div {
    div()
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT_PRIMARY))
        .child(title)
}

pub(crate) fn action_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    primary: bool,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .cursor_pointer()
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .bg(if primary {
            rgb(ACCENT_CTA)
        } else {
            rgb(BG_ELEVATED)
        })
        .border_color(if primary {
            rgb(ACCENT)
        } else {
            rgb(BORDER_SUBTLE)
        })
        .text_color(rgb(TEXT_PRIMARY))
        .hover(|s| {
            s.border_color(rgb(if primary { ACCENT } else { BORDER_STRONG }))
                .bg(if primary {
                    rgb(0x1d_4e_d8)
                } else {
                    rgb(0x1c_27_38)
                })
        })
        .child(label.into())
}

pub(crate) fn danger_button(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    label: &'static str,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(rgb(SEMANTIC_DANGER))
        .bg(rgba(0xef44_4418))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(SEMANTIC_DANGER))
        .hover(|s| s.bg(rgba(0xef44_4430)))
        .child(ui_icon(icon, 12.0, SEMANTIC_DANGER))
        .child(label)
}

pub(crate) fn icon_action_btn(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    label: Option<String>,
    enabled: bool,
) -> gpui::Stateful<Div> {
    let icon_color = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
    div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .bg(rgb(BG_ELEVATED))
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|s| s.border_color(rgb(BORDER_STRONG)))
        })
        .flex()
        .items_center()
        .gap_1()
        .child(ui_icon(icon, 12.0, icon_color))
        .when_some(label, |el, txt| {
            el.child(
                div()
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .text_color(rgb(icon_color))
                    .child(txt),
            )
        })
}

pub(crate) fn icon_step_btn(id: impl Into<gpui::ElementId>, icon: IconName) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .size(px(20.0))
        .rounded_sm()
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .bg(rgb(BG_ELEVATED))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(|s| s.border_color(rgb(BORDER_STRONG)))
        .child(ui_icon(icon, 11.0, TEXT_PRIMARY))
}

pub(crate) fn mini_step_btn(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .bg(rgb(BG_ELEVATED))
        .cursor_pointer()
        .text_size(px(9.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(TEXT_SECONDARY))
        .hover(|s| {
            s.border_color(rgb(BORDER_STRONG))
                .text_color(rgb(TEXT_PRIMARY))
        })
        .child(label.into())
}

pub(crate) fn kv_row(key: &'static str, value: String) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_xs()
        .child(div().text_color(rgb(TEXT_MUTED)).child(key))
        .child(
            div()
                .font_family("Consolas")
                .text_color(rgb(TEXT_PRIMARY))
                .font_weight(FontWeight::MEDIUM)
                .child(value),
        )
}
