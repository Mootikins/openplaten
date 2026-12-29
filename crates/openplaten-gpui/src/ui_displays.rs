//! Multi-Display Profiles & Per-Device Display Power Policy view (`ActivePage::Displays`),
//! plus the root-layer Layout Profile switcher popover used inside the Deck Console Designer.

use std::time::Instant;

use gpui::prelude::*;
use gpui::{Context, Div, FontWeight, MouseButton, div, px, relative, rgb, rgba};
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::input::Input;

use crate::hub_client::{
    ActiveTransport, DEFAULT_PROFILE_ID, DeviceDisplayPowerConfig, DeviceSnapshot,
    DisplaySleepMode, MAX_BRIGHTNESS_PCT, MAX_IDLE_DIM_PCT, MIN_BRIGHTNESS_PCT, ProfileSummary,
    sanitize_profile_slug,
};
use crate::icons::ui_icon;
use crate::studio::render_draggable_scrollbar_rail;
use crate::theme::{
    ACCENT, ACCENT_CTA, BG_ELEVATED, BG_INSET, BG_SURFACE, BORDER_STRONG, BORDER_SUBTLE,
    SEMANTIC_DANGER, SEMANTIC_SUCCESS, SEMANTIC_WARN, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::{ActivePage, ControlConsole, format_latency_ms, format_power_pill};
use crate::ui_shared::{action_button, icon_action_btn, icon_step_btn, section_label};

/// Active brightness preset chips (`%`).
pub(crate) const BRIGHTNESS_PRESETS: [u8; 4] = [25, 50, 75, 100];

/// Idle dim level preset chips (`%`).
pub(crate) const IDLE_DIM_PRESETS: [u8; 4] = [10, 20, 35, 50];

/// Minimum interactive UI floor for idle dim `-` steppers (Hub still permits `1..=100`).
pub(crate) const MIN_UI_IDLE_DIM_PCT: u8 = 5;

/// Dim-after inactivity timeout presets (seconds).
pub(crate) const DIM_TIMEOUT_PRESETS_S: [u32; 5] = [15, 30, 60, 300, 900];

/// Turn-off-after inactivity timeout presets (seconds).
pub(crate) const BLANK_TIMEOUT_PRESETS_S: [u32; 5] = [60, 120, 300, 900, 1800];

/// Per-device optimistic save status badge shown next to each Display Card header.
#[derive(Debug, Clone)]
pub(crate) enum DeviceSaveFeedback {
    Saving,
    Saved { at: Instant },
    Error { message: String },
}

/// Format an inactivity timeout in seconds into a crisp human chip label (`15s`, `1m`, `5m`, `30m`).
#[must_use]
pub(crate) fn format_timeout_label(seconds: u32) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

/// Return a concise, honest dimming hint tailored to 7B/PWM vs 5B hardware.
#[must_use]
pub(crate) fn device_dim_hint(dev: &DeviceSnapshot) -> &'static str {
    let id_lower = dev.device_id.to_ascii_lowercase();
    let name_lower = dev.name.to_ascii_lowercase();
    if id_lower.contains("7b") || name_lower.contains("7b") {
        "7B PWM backlight: 10–20% gives a gentle standby glow."
    } else if id_lower.contains("5b") || name_lower.contains("5b") {
        "5B panels may step sharply at low % — test 20–35% first."
    } else {
        "Dimming depth varies by panel (7B PWM dims smoothly; 5B steps more sharply)."
    }
}

/// Step a percentage setting safely by `delta` (`-5` / `+5`) within `[min_pct, max_pct]`.
#[must_use]
pub(crate) fn step_pct(current: u8, delta: i16, min_pct: u8, max_pct: u8) -> u8 {
    let next = i16::from(current) + delta;
    next.clamp(i16::from(min_pct), i16::from(max_pct)) as u8
}

/// Human-friendly display name for a profile (`"Default"` for built-in `"default"`).
#[must_use]
pub(crate) fn profile_display_label(profile_id: &str, profiles: &[ProfileSummary]) -> String {
    if let Some(p) = profiles.iter().find(|p| p.id == profile_id) {
        if p.name.trim().is_empty() {
            if p.is_default {
                "Default".to_owned()
            } else {
                p.id.clone()
            }
        } else {
            p.name.clone()
        }
    } else if profile_id == DEFAULT_PROFILE_ID {
        "Default".to_owned()
    } else {
        profile_id.to_owned()
    }
}

/// Concise assigned-decks summary for headers/dropdowns (`"2 decks"`, `"Platen 7B"`, `"Unassigned"`).
#[must_use]
pub(crate) fn profile_assignment_summary(
    profile: &ProfileSummary,
    devices: &[DeviceSnapshot],
) -> String {
    match profile.assigned_devices.len() {
        0 => "Unassigned".to_owned(),
        1 => {
            let dev_id = &profile.assigned_devices[0];
            devices
                .iter()
                .find(|d| d.device_id == *dev_id)
                .map_or_else(|| dev_id.clone(), |d| d.name.clone())
        }
        n => format!("{n} decks"),
    }
}

/// Concise deck name lookup for device pill badges.
#[must_use]
fn device_short_name(dev_id: &str, devices: &[DeviceSnapshot]) -> String {
    devices
        .iter()
        .find(|d| d.device_id == dev_id)
        .map_or_else(|| dev_id.to_owned(), |d| d.name.clone())
}

/// Plain-language status describing whether `device` shares its profile with other decks.
#[must_use]
pub(crate) fn device_sharing_copy(
    profile_id: &str,
    profile_name: &str,
    devices: &[DeviceSnapshot],
) -> String {
    let count = devices
        .iter()
        .filter(|d| d.scene_profile == profile_id)
        .count();
    if count <= 1 {
        if profile_id == DEFAULT_PROFILE_ID {
            "Using Default — only this screen is assigned to it.".to_owned()
        } else {
            "Independent layout — edits only affect this screen.".to_owned()
        }
    } else {
        format!("Sharing {profile_name} with {count} decks — edits apply to all {count}.")
    }
}

impl ControlConsole {
    /// Available profiles list, synthesizing the built-in `default` profile when the Hub hasn't
    /// responded to `GET /api/v1/profiles` yet so the UI never flickers empty.
    pub(crate) fn effective_profiles(&self) -> Vec<ProfileSummary> {
        if !self.profiles.is_empty() {
            return self.profiles.clone();
        }
        let assigned: Vec<String> = self
            .devices
            .iter()
            .filter(|d| d.scene_profile == DEFAULT_PROFILE_ID)
            .map(|d| d.device_id.clone())
            .collect();
        let (revision, screen_w, screen_h) = self
            .scene
            .as_ref()
            .map_or((1, 1024, 600), |s| (s.revision, s.screen_w, s.screen_h));
        vec![ProfileSummary {
            id: DEFAULT_PROFILE_ID.to_owned(),
            name: "Default".to_owned(),
            revision,
            screen_w,
            screen_h,
            is_default: true,
            assigned_devices: assigned,
        }]
    }

    // --- Layout Designer Profile Switcher Trigger & Root-Layer Popover ---

    pub(crate) fn render_deck_profile_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profiles = self.effective_profiles();
        let active_name = profile_display_label(&self.editing_profile_id, &profiles);
        let summary = profiles
            .iter()
            .find(|p| p.id == self.editing_profile_id)
            .map_or_else(
                || "Default".to_owned(),
                |p| profile_assignment_summary(p, &self.devices),
            );
        let pop_open = self.profile_popover_open;
        let is_custom = self.editing_profile_id != DEFAULT_PROFILE_ID;

        div()
            .id("deck-profile-switcher-btn")
            .px_2()
            .py_0p5()
            .rounded_md()
            .border_1()
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1p5()
            .text_size(px(10.5))
            .font_weight(FontWeight::MEDIUM)
            .bg(if pop_open {
                rgba(0x38bd_f81e)
            } else if is_custom {
                rgba(0x2563_eb22)
            } else {
                rgb(BG_ELEVATED)
            })
            .border_color(if pop_open || is_custom {
                rgb(ACCENT)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .text_color(rgb(TEXT_PRIMARY))
            .hover(|s| s.border_color(rgb(ACCENT)))
            .on_click(cx.listener(|view, _, _, cx| {
                view.profile_popover_open = !view.profile_popover_open;
                if view.profile_popover_open {
                    view.theme_popover_open = false;
                }
                view.pending_profile_switch = None;
                cx.notify();
            }))
            .child(div().text_color(rgb(TEXT_MUTED)).child("Layout:"))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(active_name))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_SECONDARY))
                    .child(format!("({summary})")),
            )
            .child(ui_icon(
                if pop_open {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                },
                10.5,
                TEXT_SECONDARY,
            ))
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_profile_popover_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        if !self.profile_popover_open || self.active_page != ActivePage::DeckConsole {
            return None;
        }
        let profiles = self.effective_profiles();
        let pending_id = self.pending_profile_switch.clone();
        let left_offset = if self.workspace_ui.deck_sidebar_open {
            self.pane_layout.deck_left_w + 26.0
        } else {
            54.0
        };
        let top_offset = 86.0
            + if self.banner.is_some() { 32.0 } else { 0.0 }
            + if self.updates_modal.should_show_banner() {
                32.0
            } else {
                0.0
            };

        let rows: Vec<_> = profiles
            .iter()
            .enumerate()
            .map(|(idx, prof)| {
                let is_active = prof.id == self.editing_profile_id;
                let summary = profile_assignment_summary(prof, &self.devices);
                let target_id = prof.id.clone();
                let label = if prof.name.trim().is_empty() {
                    prof.id.clone()
                } else {
                    prof.name.clone()
                };
                div()
                    .id(("profile-pop-item", idx))
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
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
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.request_switch_editing_profile(target_id.clone(), window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(label),
                                    )
                                    .when(prof.is_default, |el| {
                                        el.child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(BG_INSET))
                                                .text_size(px(9.0))
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("Default"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child(format!(
                                        "{summary} · {}×{} · r{}",
                                        prof.screen_w, prof.screen_h, prof.revision
                                    )),
                            ),
                    )
                    .when(is_active, |el| {
                        el.child(ui_icon(IconName::CircleCheck, 12.0, ACCENT))
                    })
            })
            .collect();

        Some(
            div()
                .id("profile-popover-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|view, _, _, cx| {
                        view.profile_popover_open = false;
                        view.pending_profile_switch = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("profile-popover-card")
                        .absolute()
                        .top(px(top_offset))
                        .left(px(left_offset))
                        .w(px(286.0))
                        .p_2p5()
                        .rounded_lg()
                        .bg(rgb(BG_SURFACE))
                        .border_1()
                        .border_color(rgb(BORDER_STRONG))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(section_label("Switch Editing Layout"))
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_MUTED))
                                        .child(format!("{} total", profiles.len())),
                                ),
                        )
                        .child(div().flex().flex_col().gap_1().children(rows))
                        .when_some(pending_id, |el, target_id| {
                            let target_save = target_id.clone();
                            let target_discard = target_id;
                            let target_name = profile_display_label(&target_save, &profiles);
                            el.child(
                                div()
                                    .p_2()
                                    .rounded_md()
                                    .bg(rgba(0xf59e_0b1a))
                                    .border_1()
                                    .border_color(rgb(SEMANTIC_WARN))
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(format!(
                                                "Unsaved changes before switching to {target_name}."
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                action_button(
                                                    "profile-pop-save-switch",
                                                    "Save & Switch",
                                                    true,
                                                )
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.save_and_switch_editing_profile(
                                                            target_save.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .child(
                                                action_button(
                                                    "profile-pop-discard-switch",
                                                    "Discard",
                                                    false,
                                                )
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.switch_editing_profile(
                                                            target_discard.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            ),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .pt_1()
                                .border_t_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .id("profile-pop-manage-link")
                                        .cursor_pointer()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(ACCENT))
                                        .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.profile_popover_open = false;
                                            view.pending_profile_switch = None;
                                            view.set_active_page(ActivePage::Displays, cx);
                                        }))
                                        .child("Manage Displays & Profiles →"),
                                ),
                        ),
                ),
        )
    }

    // --- Full Displays & Layout Profiles Page ---

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_displays_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profiles = self.effective_profiles();
        let connected_count = self.devices.iter().filter(|d| d.connected).count();

        let device_cards: Vec<_> = self
            .devices
            .iter()
            .enumerate()
            .map(|(idx, dev)| self.render_display_device_card(idx, dev, &profiles, cx))
            .collect();

        let profile_rows: Vec<_> = profiles
            .iter()
            .enumerate()
            .map(|(idx, prof)| self.render_profile_manager_row(idx, prof, cx))
            .collect();

        div()
            .flex_1()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .w_full()
            .flex()
            .flex_row()
            .gap_1()
            .overflow_hidden()
            .child(
                div()
                    .id("displays-page-scroll")
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.displays_scroll)
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_5()
                    // Top Toolbar Row
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .justify_between()
                            .flex_wrap()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(px(18.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(TEXT_PRIMARY))
                                                    .child("Displays"),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_full()
                                                    .bg(if connected_count > 0 {
                                                        rgba(0x22c5_5e1c)
                                                    } else {
                                                        rgb(BG_ELEVATED)
                                                    })
                                                    .font_family("Consolas")
                                                    .text_size(px(10.0))
                                                    .text_color(if connected_count > 0 {
                                                        rgb(SEMANTIC_SUCCESS)
                                                    } else {
                                                        rgb(TEXT_MUTED)
                                                    })
                                                    .child(format!(
                                                        "{connected_count}/{} online",
                                                        self.devices.len()
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(TEXT_SECONDARY))
                                            .child("Assign layouts and tune brightness and sleep for each connected screen."),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        action_button(
                                            "displays-new-profile-btn",
                                            "+ New Profile",
                                            true,
                                        )
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.open_new_profile_form(window, cx);
                                        })),
                                    )
                                    .child(
                                        action_button(
                                            "displays-flash-btn",
                                            "Flash Firmware",
                                            false,
                                        )
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.open_flash_modal(window, cx);
                                        })),
                                    )
                                    .child(
                                        icon_action_btn(
                                            "displays-refresh-btn",
                                            IconName::RefreshCw,
                                            None,
                                            true,
                                        )
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.trigger_refresh(cx);
                                        })),
                                    ),
                            ),
                    )
                    // Connected & Paired Displays Section
                    .child(if device_cards.is_empty() {
                        div()
                            .w_full()
                            .p_6()
                            .rounded_xl()
                            .bg(rgb(BG_SURFACE))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(ui_icon(IconName::Cpu, 28.0, TEXT_MUTED))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("No displays paired yet"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("Connect an OpenPlaten deck over USB or Wi-Fi, or flash firmware to pair a new screen."),
                            )
                            .child(
                                div()
                                    .pt_1()
                                    .child(
                                        action_button(
                                            "displays-empty-flash-btn",
                                            "Flash Firmware",
                                            true,
                                        )
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.open_flash_modal(window, cx);
                                        })),
                                    ),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .gap_4()
                            .children(device_cards)
                            .into_any_element()
                    })
                    // Layout Profiles Manager Section
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_baseline()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(px(14.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(TEXT_PRIMARY))
                                                    .child("Layout Profiles"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(TEXT_MUTED))
                                                    .child(format!(
                                                        "{} saved · assign multiple decks to share one layout",
                                                        profiles.len()
                                                    )),
                                            ),
                                    )
                                    .when(!self.new_profile_form_open, |el| {
                                        el.child(
                                            action_button(
                                                "profiles-inline-add-btn",
                                                "+ New Profile",
                                                false,
                                            )
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                view.open_new_profile_form(window, cx);
                                            })),
                                        )
                                    }),
                            )
                            .when(self.new_profile_form_open, |el| {
                                el.child(self.render_new_profile_form(&profiles, cx))
                            })
                            .child(
                                div()
                                    .w_full()
                                    .rounded_xl()
                                    .bg(rgb(BG_SURFACE))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .overflow_hidden()
                                    .flex()
                                    .flex_col()
                                    .children(profile_rows),
                            ),
                    )
                    // Bottom breathing room
                    .child(div().h(px(12.0))),
            )
            .child(render_draggable_scrollbar_rail(
                "rail-displays-page",
                self.displays_scroll.clone(),
                self.is_scrollbar_dragging("rail-displays-page"),
                |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                cx,
            ))
    }

    #[allow(clippy::too_many_lines)]
    fn render_display_device_card(
        &self,
        idx: usize,
        dev: &DeviceSnapshot,
        profiles: &[ProfileSummary],
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let status_label = match (dev.connected, dev.transport) {
            (true, Some(ActiveTransport::Usb)) => dev.port_name.as_deref().map_or_else(
                || "Online · USB".to_owned(),
                |p| format!("Online · USB {p}"),
            ),
            (true, Some(ActiveTransport::Wifi)) => "Online · Wi-Fi".to_owned(),
            (true, _) => "Online".to_owned(),
            (false, _) => "Offline".to_owned(),
        };
        let status_color = match (dev.connected, dev.transport) {
            (true, Some(ActiveTransport::Usb)) => ACCENT,
            (true, _) => SEMANTIC_SUCCESS,
            (false, _) => TEXT_MUTED,
        };
        let res_text = match (dev.screen_w, dev.screen_h) {
            (Some(w), Some(h)) => format!("{w}×{h}"),
            _ => "—".to_owned(),
        };
        let fw_text = dev
            .fw_version
            .as_deref()
            .map_or_else(String::new, |v| format!("v{v}"));
        let power_pill = dev
            .latest_telemetry
            .as_ref()
            .map(|t| format_power_pill(Some(&t.power)));
        let feedback = self.device_save_feedback.get(&dev.device_id);

        let cur_profile = if dev.scene_profile.is_empty() {
            DEFAULT_PROFILE_ID
        } else {
            dev.scene_profile.as_str()
        };
        let cur_profile_name = profile_display_label(cur_profile, profiles);
        let sharing_copy = device_sharing_copy(cur_profile, &cur_profile_name, &self.devices);
        let shared_count = self
            .devices
            .iter()
            .filter(|d| d.scene_profile == cur_profile)
            .count();
        let show_make_independent = cur_profile == DEFAULT_PROFILE_ID || shared_count > 1;
        let show_mirror_default = cur_profile != DEFAULT_PROFILE_ID;

        let dev_id_clone_btn = dev.device_id.clone();
        let dev_name_clone_btn = dev.name.clone();
        let cur_profile_clone_btn = cur_profile.to_owned();
        let dev_id_mirror = dev.device_id.clone();
        let edit_profile_id = cur_profile.to_owned();

        let profile_chips: Vec<_> = profiles
            .iter()
            .enumerate()
            .map(|(pidx, prof)| {
                let is_assigned = prof.id == cur_profile;
                let dev_id_assign = dev.device_id.clone();
                let pid_assign = prof.id.clone();
                let chip_label = if prof.is_default {
                    "Shared Default".to_owned()
                } else {
                    prof.name.clone()
                };
                div()
                    .id(("disp-prof-chip", idx * 100 + pidx))
                    .px_2p5()
                    .py_1()
                    .rounded_full()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(if is_assigned {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_assigned {
                        rgba(0x38bd_f822)
                    } else {
                        rgb(BG_INSET)
                    })
                    .border_color(if is_assigned {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if is_assigned {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.assign_device_profile(
                            dev_id_assign.clone(),
                            Some(pid_assign.as_str()),
                            cx,
                        );
                    }))
                    .child(chip_label)
            })
            .collect();

        let cfg = dev.display_power;
        let show_dim_controls = cfg.mode != DisplaySleepMode::AlwaysOn;
        let show_blank_timeout = cfg.mode == DisplaySleepMode::Sleep;
        let timeout_order_warn =
            cfg.mode == DisplaySleepMode::Sleep && cfg.dim_timeout_s >= cfg.blank_timeout_s;

        let dev_id_resync = dev.device_id.clone();
        let dev_id_release = dev.device_id.clone();
        let dev_id_reclaim = dev.device_id.clone();

        div()
            .id(("display-card", idx))
            .min_w(px(450.0))
            .flex_1()
            .p_4()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(if dev.connected {
                rgb(BORDER_STRONG)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .flex()
            .flex_col()
            .gap_3p5()
            // Card Header
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .size(px(8.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(rgb(status_color)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(dev.name.clone()),
                                    )
                                    .when_some(feedback, |el, fb| match fb {
                                        DeviceSaveFeedback::Saving => el.child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(ACCENT))
                                                .child("Saving..."),
                                        ),
                                        DeviceSaveFeedback::Saved { at }
                                            if at.elapsed().as_secs() < 4 =>
                                        {
                                            el.child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_0p5()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(SEMANTIC_SUCCESS))
                                                    .child(ui_icon(
                                                        IconName::CircleCheck,
                                                        10.0,
                                                        SEMANTIC_SUCCESS,
                                                    ))
                                                    .child("Saved"),
                                            )
                                        }
                                        DeviceSaveFeedback::Error { message } => el.child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(SEMANTIC_DANGER))
                                                .child(message.clone()),
                                        ),
                                        DeviceSaveFeedback::Saved { .. } => el,
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .text_size(px(11.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(div().font_family("Consolas").child(dev.device_id.clone()))
                                    .child(div().child("·"))
                                    .child(div().font_family("Consolas").child(res_text))
                                    .when(!fw_text.is_empty(), |el| {
                                        el.child(div().child("·"))
                                            .child(div().font_family("Consolas").child(fw_text))
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1p5()
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(rgba(if dev.connected {
                                        0x22c5_5e18
                                    } else {
                                        0x7384_9b18
                                    }))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(status_color))
                                    .child(status_label),
                            )
                            .when_some(power_pill, |el, pp| {
                                el.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(rgba(pp.bg_rgba))
                                        .border_1()
                                        .border_color(rgb(pp.border_rgb))
                                        .font_family("Consolas")
                                        .text_size(px(10.0))
                                        .text_color(rgb(pp.fg_rgb))
                                        .child(pp.label),
                                )
                            }),
                    ),
            )
            // Layout Assignment Section
            .child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap_2()
                            .child(section_label("Layout"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .when(show_make_independent, |el| {
                                        el.child(
                                            action_button(
                                                ("disp-make-indep", idx),
                                                "Make Independent Copy",
                                                false,
                                            )
                                            .on_click(cx.listener(move |view, _, window, cx| {
                                                view.make_independent_profile_copy(
                                                    dev_id_clone_btn.clone(),
                                                    &dev_name_clone_btn,
                                                    cur_profile_clone_btn.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .when(show_mirror_default, |el| {
                                        el.child(
                                            action_button(
                                                ("disp-mirror-default", idx),
                                                "Mirror Default",
                                                false,
                                            )
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.assign_device_profile(
                                                    dev_id_mirror.clone(),
                                                    None,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        action_button(
                                            ("disp-edit-layout", idx),
                                            "Edit Layout →",
                                            true,
                                        )
                                        .on_click(cx.listener(move |view, _, window, cx| {
                                            view.open_profile_in_designer(
                                                edit_profile_id.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                    ),
                            ),
                    )
                    .child(div().flex().flex_wrap().gap_1p5().children(profile_chips))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(sharing_copy),
                    ),
            )
            // Display Power & Sleep Section
            .child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(section_label("Display Power & Sleep"))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(cfg.mode.description()),
                            ),
                    )
                    // 3-Option Segmented Mode Selector
                    .child(
                        div()
                            .w_full()
                            .p_1()
                            .rounded_lg()
                            .bg(rgb(BG_INSET))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(DisplaySleepMode::ALL.into_iter().enumerate().map(
                                |(midx, mode)| {
                                    let active = cfg.mode == mode;
                                    let dev_id = dev.device_id.clone();
                                    let next_cfg = DeviceDisplayPowerConfig { mode, ..cfg };
                                    div()
                                        .id(("disp-mode", idx * 10 + midx))
                                        .flex_1()
                                        .px_2()
                                        .py_1p5()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(11.5))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .bg(if active {
                                            rgb(ACCENT_CTA)
                                        } else {
                                            rgba(0x0000_0000)
                                        })
                                        .text_color(if active {
                                            rgb(TEXT_PRIMARY)
                                        } else {
                                            rgb(TEXT_SECONDARY)
                                        })
                                        .hover(|s| {
                                            if active {
                                                s
                                            } else {
                                                s.bg(rgb(BG_ELEVATED))
                                                    .text_color(rgb(TEXT_PRIMARY))
                                            }
                                        })
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            view.update_device_display_power(
                                                dev_id.clone(),
                                                next_cfg,
                                                cx,
                                            );
                                        }))
                                        .child(mode.label())
                                },
                            )),
                    )
                    // Active Brightness Row
                    .child(Self::render_pct_control_row(
                        "Active Brightness",
                        idx * 10,
                        cfg.brightness_pct,
                        MIN_BRIGHTNESS_PCT,
                        MAX_BRIGHTNESS_PCT,
                        BRIGHTNESS_PRESETS,
                        ACCENT,
                        &dev.device_id,
                        move |pct| DeviceDisplayPowerConfig {
                            brightness_pct: pct,
                            ..cfg
                        },
                        cx,
                    ))
                    // Idle Dim Level (hidden when Always On)
                    .when(show_dim_controls, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(Self::render_pct_control_row(
                                    "Idle Dim Level",
                                    idx * 10 + 1,
                                    cfg.idle_dim_pct,
                                    MIN_UI_IDLE_DIM_PCT.min(cfg.idle_dim_pct.max(1)),
                                    MAX_IDLE_DIM_PCT,
                                    IDLE_DIM_PRESETS,
                                    SEMANTIC_WARN,
                                    &dev.device_id,
                                    move |pct| DeviceDisplayPowerConfig {
                                        idle_dim_pct: pct,
                                        ..cfg
                                    },
                                    cx,
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(TEXT_MUTED))
                                        .child(device_dim_hint(dev)),
                                ),
                        )
                    })
                    // Timeouts (progressively disclosed by mode)
                    .when(show_dim_controls, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(Self::render_timeout_row(
                                    "Dim after",
                                    idx * 20,
                                    cfg.dim_timeout_s,
                                    &DIM_TIMEOUT_PRESETS_S,
                                    &dev.device_id,
                                    move |secs| DeviceDisplayPowerConfig {
                                        dim_timeout_s: secs,
                                        ..cfg
                                    },
                                    cx,
                                ))
                                .when(show_blank_timeout, |el2| {
                                    el2.child(Self::render_timeout_row(
                                        "Turn off after",
                                        idx * 20 + 10,
                                        cfg.blank_timeout_s,
                                        &BLANK_TIMEOUT_PRESETS_S,
                                        &dev.device_id,
                                        move |secs| DeviceDisplayPowerConfig {
                                            blank_timeout_s: secs,
                                            ..cfg
                                        },
                                        cx,
                                    ))
                                })
                                .when(timeout_order_warn, |el2| {
                                    el2.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .text_size(px(10.5))
                                            .text_color(rgb(SEMANTIC_WARN))
                                            .child(ui_icon(
                                                IconName::TriangleAlert,
                                                11.0,
                                                SEMANTIC_WARN,
                                            ))
                                            .child("Set Turn off longer than Dim after so dimming runs before sleep."),
                                    )
                                }),
                        )
                    }),
            )
            // Quiet Diagnostics & Serial Actions Footer
            .child(
                div()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!(
                                "Applied r{} · Latency {} · Events {}",
                                dev.applied_scene_rev
                                    .map_or_else(|| "—".to_owned(), |r| r.to_string()),
                                format_latency_ms(&dev.latency),
                                dev.events_processed
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                action_button(("disp-resync", idx), "Resync Layout", false)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.resync_device(dev_id_resync.clone(), cx);
                                    })),
                            )
                            .when(
                                dev.serial_released || dev.transport == Some(ActiveTransport::Usb),
                                |el| {
                                    if dev.serial_released {
                                        el.child(
                                            action_button(
                                                ("disp-reclaim", idx),
                                                "Reclaim COM",
                                                false,
                                            )
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.reclaim_device_serial(
                                                    dev_id_reclaim.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    } else {
                                        el.child(
                                            action_button(
                                                ("disp-release", idx),
                                                "Release COM",
                                                false,
                                            )
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.release_device_serial(
                                                    dev_id_release.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    }
                                },
                            ),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn render_pct_control_row(
        label: &'static str,
        id_seed: usize,
        value: u8,
        min_pct: u8,
        max_pct: u8,
        presets: [u8; 4],
        bar_color: u32,
        dev_id: &str,
        make_cfg: impl Fn(u8) -> DeviceDisplayPowerConfig + Copy + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let dev_dec = dev_id.to_owned();
        let dev_inc = dev_id.to_owned();
        let next_dec = step_pct(value, -5, min_pct, max_pct);
        let next_inc = step_pct(value, 5, min_pct, max_pct);
        let ratio = (f32::from(value) / 100.0).clamp(0.02, 1.0);

        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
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
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(label),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(bar_color))
                                    .child(format!("{value}%")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(presets.iter().enumerate().map(|(pidx, &pct)| {
                                let active = value == pct;
                                let d = dev_id.to_owned();
                                div()
                                    .id(("disp-pct-preset", id_seed * 10 + pidx))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .font_family("Consolas")
                                    .text_size(px(10.0))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .bg(if active {
                                        rgba(0x38bd_f822)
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
                                        view.update_device_display_power(
                                            d.clone(),
                                            make_cfg(pct),
                                            cx,
                                        );
                                    }))
                                    .child(format!("{pct}%"))
                            }))
                            .child(
                                icon_step_btn(("disp-pct-dec", id_seed), IconName::Minus).on_click(
                                    cx.listener(move |view, _, _, cx| {
                                        view.update_device_display_power(
                                            dev_dec.clone(),
                                            make_cfg(next_dec),
                                            cx,
                                        );
                                    }),
                                ),
                            )
                            .child(
                                icon_step_btn(("disp-pct-inc", id_seed), IconName::Plus).on_click(
                                    cx.listener(move |view, _, _, cx| {
                                        view.update_device_display_power(
                                            dev_inc.clone(),
                                            make_cfg(next_inc),
                                            cx,
                                        );
                                    }),
                                ),
                            ),
                    ),
            )
            // Proportional Level Bar
            .child(
                div()
                    .w_full()
                    .h(px(6.0))
                    .rounded_full()
                    .bg(rgb(BG_INSET))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(ratio))
                            .rounded_full()
                            .bg(rgb(bar_color)),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_timeout_row(
        label: &'static str,
        id_seed: usize,
        value_s: u32,
        presets: &[u32; 5],
        dev_id: &str,
        make_cfg: impl Fn(u32) -> DeviceDisplayPowerConfig + Copy + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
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
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(label),
                    )
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format_timeout_label(value_s)),
                    ),
            )
            .child(div().flex().items_center().flex_wrap().gap_1().children(
                presets.iter().enumerate().map(|(pidx, &secs)| {
                    let active = value_s == secs;
                    let d = dev_id.to_owned();
                    div()
                        .id(("disp-timeout-chip", id_seed * 10 + pidx))
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .font_family("Consolas")
                        .text_size(px(10.5))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .bg(if active {
                            rgba(0x38bd_f822)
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
                            view.update_device_display_power(d.clone(), make_cfg(secs), cx);
                        }))
                        .child(format_timeout_label(secs))
                }),
            ))
    }

    // --- Inline "+ New Profile" Form & Profiles List ---

    #[allow(clippy::too_many_lines)]
    fn render_new_profile_form(&self, profiles: &[ProfileSummary], cx: &mut Context<Self>) -> Div {
        let slug_preview = sanitize_profile_slug(&self.new_profile_name);
        let slug_invalid = slug_preview.is_empty() && !self.new_profile_name.trim().is_empty();
        let slug_reserved = slug_preview == DEFAULT_PROFILE_ID;
        let slug_taken = !slug_preview.is_empty() && profiles.iter().any(|p| p.id == slug_preview);

        let preview_text = if self.new_profile_name.trim().is_empty() {
            "ID will be created from name".to_owned()
        } else if slug_invalid {
            "Add letters or numbers to form an ID".to_owned()
        } else if slug_reserved {
            "ID `default` is reserved — pick another name".to_owned()
        } else if slug_taken {
            format!("ID `{slug_preview}` already exists")
        } else {
            format!("ID: {slug_preview}")
        };
        let preview_color = if slug_invalid || slug_reserved || slug_taken {
            SEMANTIC_WARN
        } else {
            TEXT_MUTED
        };

        let clone_chips: Vec<_> = profiles
            .iter()
            .enumerate()
            .map(|(idx, prof)| {
                let is_sel = self.new_profile_clone_from == prof.id;
                let cid = prof.id.clone();
                div()
                    .id(("new-prof-clone-chip", idx))
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(10.5))
                    .font_weight(if is_sel {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_sel {
                        rgba(0x38bd_f822)
                    } else {
                        rgb(BG_INSET)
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
                        view.new_profile_clone_from.clone_from(&cid);
                        cx.notify();
                    }))
                    .child(prof.name.clone())
            })
            .collect();

        div()
            .w_full()
            .p_3p5()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(ACCENT))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_label("Create Layout Profile"))
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(10.5))
                            .text_color(rgb(preview_color))
                            .child(preview_text),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        div()
                            .w(px(260.0))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("Profile Name"),
                            )
                            .child(Input::new(&self.inputs.profile_name).small()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.0))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("Clone layout from"),
                            )
                            .child(div().flex().flex_wrap().gap_1p5().children(clone_chips)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                action_button("new-prof-cancel-btn", "Cancel", false).on_click(
                                    cx.listener(|view, _, window, cx| {
                                        view.close_new_profile_form(window, cx);
                                    }),
                                ),
                            )
                            .child(
                                action_button("new-prof-create-btn", "Create Profile", true)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.submit_new_profile_form(window, cx);
                                    })),
                            ),
                    ),
            )
            .when_some(self.new_profile_error.as_ref(), |el, msg| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.0))
                        .text_color(rgb(SEMANTIC_DANGER))
                        .child(ui_icon(IconName::CircleAlert, 12.0, SEMANTIC_DANGER))
                        .child(msg.clone()),
                )
            })
    }

    #[allow(clippy::too_many_lines)]
    fn render_profile_manager_row(
        &self,
        idx: usize,
        prof: &ProfileSummary,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let is_editing = self.editing_profile_id == prof.id;
        let is_confirming_delete = self.confirm_delete_profile_id.as_deref() == Some(&prof.id);
        let pid_edit = prof.id.clone();
        let pid_confirm_open = prof.id.clone();
        let pid_delete = prof.id.clone();
        let reassigned_count = prof.assigned_devices.len();

        let device_pills: Vec<_> = prof
            .assigned_devices
            .iter()
            .map(|dev_id| {
                let name = device_short_name(dev_id, &self.devices);
                let connected = self
                    .devices
                    .iter()
                    .find(|d| d.device_id == *dev_id)
                    .is_some_and(|d| d.connected);
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(rgb(BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.5))
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(div().size(px(5.5)).rounded_full().bg(rgb(if connected {
                        SEMANTIC_SUCCESS
                    } else {
                        TEXT_MUTED
                    })))
                    .child(name)
            })
            .collect();

        div()
            .id(("profile-mgr-row", idx))
            .w_full()
            .px_4()
            .py_3()
            .when(idx > 0, |el| {
                el.border_t_1().border_color(rgb(BORDER_SUBTLE))
            })
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_3()
            .hover(|s| s.bg(rgb(BG_INSET)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_3()
                    .min_w(px(260.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(prof.name.clone()),
                                    )
                                    .when(prof.is_default, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgb(BG_ELEVATED))
                                                .text_size(px(9.5))
                                                .text_color(rgb(TEXT_SECONDARY))
                                                .child("Built-in"),
                                        )
                                    })
                                    .when(is_editing, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgba(0x38bd_f820))
                                                .text_size(px(9.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(ACCENT))
                                                .child("Editing"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(format!(
                                        "{} · {}×{} · r{}",
                                        prof.id, prof.screen_w, prof.screen_h, prof.revision
                                    )),
                            ),
                    )
                    .child(div().flex().items_center().flex_wrap().gap_1p5().children(
                        if device_pills.is_empty() {
                            vec![
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Unassigned")
                                    .into_any_element(),
                            ]
                        } else {
                            device_pills
                                .into_iter()
                                .map(IntoElement::into_any_element)
                                .collect()
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(is_confirming_delete, |el| {
                        let note = if reassigned_count == 0 {
                            "Delete this layout?".to_owned()
                        } else if reassigned_count == 1 {
                            "1 deck reverts to Default.".to_owned()
                        } else {
                            format!("{reassigned_count} decks revert to Default.")
                        };
                        el.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(SEMANTIC_WARN))
                                .child(note),
                        )
                        .child(
                            action_button(("prof-del-cancel", idx), "Cancel", false).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.confirm_delete_profile_id = None;
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            div()
                                .id(("prof-del-confirm", idx))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(SEMANTIC_DANGER))
                                .bg(rgba(0xef44_4428))
                                .cursor_pointer()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(SEMANTIC_DANGER))
                                .hover(|s| s.bg(rgba(0xef44_4444)))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.delete_profile(pid_delete.clone(), cx);
                                }))
                                .child("Delete"),
                        )
                    })
                    .when(!is_confirming_delete, |el| {
                        el.child(
                            action_button(("prof-edit-btn", idx), "Edit Layout →", is_editing)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.open_profile_in_designer(pid_edit.clone(), window, cx);
                                })),
                        )
                        .when(!prof.is_default, |el2| {
                            el2.child(
                                div()
                                    .id(("prof-del-btn", idx))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .bg(rgb(BG_ELEVATED))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(11.0))
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .hover(|s| {
                                        s.border_color(rgb(SEMANTIC_DANGER))
                                            .text_color(rgb(SEMANTIC_DANGER))
                                    })
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.confirm_delete_profile_id =
                                            Some(pid_confirm_open.clone());
                                        cx.notify();
                                    }))
                                    .child(ui_icon(IconName::Delete, 11.5, TEXT_MUTED))
                                    .child("Delete"),
                            )
                        })
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_client::LatencyStats;

    fn test_device(id: &str, name: &str, profile: &str) -> DeviceSnapshot {
        DeviceSnapshot {
            device_id: id.to_owned(),
            name: name.to_owned(),
            connected: true,
            session_id: Some(1),
            transport: Some(ActiveTransport::Wifi),
            port_name: None,
            fw_version: Some("0.2.0".to_owned()),
            screen_w: Some(1024),
            screen_h: Some(600),
            applied_scene_rev: Some(1),
            scene_profile: profile.to_owned(),
            display_power: DeviceDisplayPowerConfig::default(),
            serial_released: false,
            latest_telemetry: None,
            latency: LatencyStats::default(),
            framing_errors: 0,
            protocol_errors: 0,
            events_processed: 0,
            events_deduplicated: 0,
        }
    }

    #[test]
    fn timeout_labels_and_pct_stepping_format_cleanly() {
        assert_eq!(format_timeout_label(15), "15s");
        assert_eq!(format_timeout_label(30), "30s");
        assert_eq!(format_timeout_label(60), "1m");
        assert_eq!(format_timeout_label(90), "90s");
        assert_eq!(format_timeout_label(300), "5m");
        assert_eq!(format_timeout_label(1800), "30m");

        assert_eq!(step_pct(100, 5, 10, 100), 100);
        assert_eq!(step_pct(12, -5, 10, 100), 10);
        assert_eq!(step_pct(25, -5, 5, 100), 20);
        assert_eq!(step_pct(5, -5, 5, 100), 5);
    }

    #[test]
    fn profile_assignment_and_panel_hints_are_accurate() {
        let d5 = test_device("platen-5b", "Desk 5B", "default");
        let d7 = test_device("platen-7b", "Studio 7B", "default");
        let devices = vec![d5.clone(), d7.clone()];

        assert!(device_dim_hint(&d7).contains("7B"));
        assert!(device_dim_hint(&d5).contains("5B"));

        let shared = ProfileSummary {
            id: "default".to_owned(),
            name: "Default".to_owned(),
            revision: 3,
            screen_w: 1024,
            screen_h: 600,
            is_default: true,
            assigned_devices: vec!["platen-5b".to_owned(), "platen-7b".to_owned()],
        };
        let single = ProfileSummary {
            id: "7b-studio".to_owned(),
            name: "7B Studio".to_owned(),
            revision: 1,
            screen_w: 1024,
            screen_h: 600,
            is_default: false,
            assigned_devices: vec!["platen-7b".to_owned()],
        };
        let empty = ProfileSummary {
            id: "spare".to_owned(),
            name: "Spare".to_owned(),
            revision: 1,
            screen_w: 1024,
            screen_h: 600,
            is_default: false,
            assigned_devices: vec![],
        };

        assert_eq!(profile_assignment_summary(&shared, &devices), "2 decks");
        assert_eq!(profile_assignment_summary(&single, &devices), "Studio 7B");
        assert_eq!(profile_assignment_summary(&empty, &devices), "Unassigned");
        assert!(device_sharing_copy("default", "Default", &devices).contains("Sharing Default"));
    }
}
