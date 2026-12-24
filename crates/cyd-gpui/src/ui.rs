//! Native GPU-accelerated GPUI Control Console (`docs/ARCHITECTURE.md` §8.3).
//!
//! Renders a dark-studio desktop console matching `web/app/`'s slate/cyan palette:
//! - Header bar with live Hub status pill, active target switcher chips, Refresh, and Ping Toast.
//! - Proportional `1024x600` interactive Deck Preview with tab pills and click-to-inspect widgets.
//! - Widget Inspector with live color preset edits, value steppers, Push Scene (`PUT /api/v1/scene`),
//!   and deck resync triggers.
//! - Hub `wss://` pairing metadata card (port + SHA-256 leaf cert fingerprint, never secrets).
//! - Live Devices & Telemetry strip with SRAM/PSRAM, RGB underruns, RSSI, latency percentiles,
//!   and one-click `Resync`, `Release COM`, and `Reclaim COM` buttons.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{Context, Div, FontWeight, SharedString, Task, Window, div, px, rgb, rgba};

use crate::hub_client::{
    ActiveTransport, DeviceSnapshot, HealthResponse, HubClient, HubClientError, HubPairingInfo,
    LatencyStats, MAX_RGB_COLOR, SceneDocument, TabDef, TargetInfo, WidgetDef, WidgetKind,
    summarize_action,
};

/// Background polling cadence (2 seconds, non-blocking via GPUI background executor).
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Default lease TTL in seconds for `Release COM` (5 minutes, matching `cyd-hub`).
const RELEASE_SERIAL_TTL_SECS: u64 = 300;

/// Exact `1024:600` aspect-ratio deck canvas dimensions (`640 / 375 == 1024 / 600`).
const DECK_CANVAS_W: f32 = 640.0;
const DECK_CANVAS_H: f32 = 375.0;
const DECK_CHROME_H: f32 = 28.0;
const DECK_PADDING: f32 = 12.0;
const DECK_GRID_GAP: f32 = 6.0;

/// Grid dimension upper bounds matching `crates/cyd-hub/src/scene.rs` (`protocol/schema.cddl`).
const MAX_COLS_PER_TAB: u8 = 16;
const MAX_ROWS_PER_TAB: u8 = 12;

// --- Dark-Studio Palette (matching web/app/src/styles.css) ---
const BG_APP: u32 = 0x07_0b_11;
const BG_SURFACE: u32 = 0x0e_15_22;
const BG_CARD: u32 = 0x12_1b_2c;
const BG_SUBTLE: u32 = 0x0a_10_1a;
const BORDER: u32 = 0x22_30_47;
const BORDER_STRONG: u32 = 0x32_46_66;
const TEXT_PRIMARY: u32 = 0xee_f2_f7;
const TEXT_MUTED: u32 = 0x94_a3_b8;
const TEXT_DIM: u32 = 0x64_74_8b;
const ACCENT: u32 = 0x38_bd_f8;
const ACCENT_STRONG: u32 = 0x25_63_eb;
const SUCCESS: u32 = 0x22_c5_5e;
const WARN: u32 = 0xf5_9e_0b;
const DANGER: u32 = 0xef_44_44;
const PURPLE: u32 = 0xa8_55_f7;

/// Curated dark-studio RGB color presets for quick widget styling in the inspector.
const COLOR_PRESETS: [(&str, u32); 7] = [
    ("Slate", 0x001E_293B),
    ("Cobalt", 0x0025_63EB),
    ("Cyan", 0x0008_91B2),
    ("Emerald", 0x0005_9669),
    ("Amber", 0x00B4_5309),
    ("Crimson", 0x0099_1B1B),
    ("Violet", 0x007C_3AED),
];

/// Connection health state displayed in the header pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionStatus {
    Connecting,
    Connected,
    AuthError,
    Offline,
}

impl ConnectionStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::AuthError => "Auth Error",
            Self::Offline => "Offline",
        }
    }

    const fn dot_color(self) -> u32 {
        match self {
            Self::Connecting => ACCENT,
            Self::Connected => SUCCESS,
            Self::AuthError => DANGER,
            Self::Offline => WARN,
        }
    }

    const fn pill_bg_rgba(self) -> u32 {
        match self {
            Self::Connecting => 0x38bd_f824,
            Self::Connected => 0x22c5_5e24,
            Self::AuthError => 0xef44_4428,
            Self::Offline => 0xf59e_0b24,
        }
    }
}

/// Visual severity for the bottom activity / status banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BannerTone {
    Info,
    Success,
    Error,
}

/// Snapshot produced on a background executor thread during each poll cycle.
#[derive(Debug)]
struct PollSnapshot {
    health: Result<HealthResponse, HubClientError>,
    devices: Option<Vec<DeviceSnapshot>>,
    targets: Option<(Option<String>, Vec<TargetInfo>)>,
    scene: Option<SceneDocument>,
    pairing: Option<HubPairingInfo>,
}

/// Tracks concurrent background request flags cleanly without overlapping duplicate calls.
#[derive(Debug, Default)]
struct RequestState {
    periodic_poll: bool,
    manual_refresh: bool,
    mutation: bool,
}

/// Root GPUI view entity for the `cyd-deck` native Control Console.
pub struct ControlConsole {
    client: HubClient,
    status: ConnectionStatus,
    health: Option<HealthResponse>,
    devices: Vec<DeviceSnapshot>,
    targets: Vec<TargetInfo>,
    active_target: Option<String>,
    scene: Option<SceneDocument>,
    server_scene: Option<SceneDocument>,
    scene_dirty: bool,
    scene_edit_gen: u64,
    poll_epoch: u64,
    pairing: Option<HubPairingInfo>,
    active_tab_id: Option<String>,
    selected_widget_id: Option<String>,
    banner: Option<(BannerTone, String)>,
    in_flight: RequestState,
    _poll_task: Task<()>,
}

impl ControlConsole {
    /// Construct a new [`ControlConsole`] entity and start its non-blocking 2s background poller.
    pub fn new(client: HubClient, cx: &mut Context<Self>) -> Self {
        let initial_banner = format!(
            "Connecting to loopback Hub Control API on port {}...",
            client.base_url().port()
        );
        let poll_client = client.clone();
        let poll_task = cx.spawn(async move |this, cx| {
            loop {
                let start_info = this.update(cx, |view, _| {
                    if view.in_flight.periodic_poll {
                        return None;
                    }
                    view.in_flight.periodic_poll = true;
                    Some(view.poll_epoch)
                });

                let Ok(maybe_epoch) = start_info else {
                    break;
                };

                if let Some(started_epoch) = maybe_epoch {
                    let c = poll_client.clone();
                    let snapshot = cx
                        .background_executor()
                        .spawn(async move { fetch_poll_snapshot(&c) })
                        .await;

                    let keep_running = this
                        .update(cx, |view, cx| {
                            view.apply_poll_snapshot(snapshot, started_epoch, false);
                            cx.notify();
                        })
                        .is_ok();

                    if !keep_running {
                        break;
                    }
                }

                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        });

        Self {
            client,
            status: ConnectionStatus::Connecting,
            health: None,
            devices: Vec::new(),
            targets: Vec::new(),
            active_target: None,
            scene: None,
            server_scene: None,
            scene_dirty: false,
            scene_edit_gen: 0,
            poll_epoch: 0,
            pairing: None,
            active_tab_id: None,
            selected_widget_id: None,
            banner: Some((BannerTone::Info, initial_banner)),
            in_flight: RequestState::default(),
            _poll_task: poll_task,
        }
    }

    fn apply_poll_snapshot(&mut self, snapshot: PollSnapshot, started_epoch: u64, is_manual: bool) {
        if is_manual {
            self.in_flight.manual_refresh = false;
        } else {
            self.in_flight.periodic_poll = false;
        }
        let is_current_epoch = started_epoch == self.poll_epoch;
        match snapshot.health {
            Ok(health) => {
                let was_disconnected = self.status != ConnectionStatus::Connected;
                self.status = ConnectionStatus::Connected;
                if is_current_epoch {
                    self.active_target.clone_from(&health.active_target);
                }
                self.health = Some(health);

                if is_current_epoch {
                    if let Some(devices) = snapshot.devices {
                        self.devices = devices;
                    }
                    if let Some((active_target, targets)) = snapshot.targets {
                        self.active_target = active_target;
                        self.targets = targets;
                    }
                    if let Some(scene) = snapshot.scene {
                        self.server_scene = Some(scene.clone());
                        if !self.scene_dirty || self.scene.is_none() {
                            self.scene = Some(scene);
                            self.reconcile_selection();
                        }
                    }
                }
                if let Some(pairing) = snapshot.pairing {
                    self.pairing = Some(pairing);
                }

                if is_manual {
                    self.set_banner(BannerTone::Success, "Refreshed state from cyd-hub");
                } else if was_disconnected {
                    self.set_banner(
                        BannerTone::Success,
                        format!("Connected to {}", self.client.base_url()),
                    );
                }
            }
            Err(err) => {
                self.status = if err.is_auth_error() {
                    ConnectionStatus::AuthError
                } else {
                    ConnectionStatus::Offline
                };
                self.set_banner(BannerTone::Error, err.to_string());
            }
        }
    }

    fn reconcile_selection(&mut self) {
        let Some(ref scene) = self.scene else {
            self.active_tab_id = None;
            self.selected_widget_id = None;
            return;
        };

        let tab_exists = self
            .active_tab_id
            .as_deref()
            .is_some_and(|id| scene.tabs.iter().any(|t| t.id == id));
        if !tab_exists {
            if scene.tabs.iter().any(|t| t.id == scene.active_tab) {
                self.active_tab_id = Some(scene.active_tab.clone());
            } else {
                self.active_tab_id = scene.tabs.first().map(|t| t.id.clone());
            }
        }

        let active_tab = self.active_tab();
        let widget_exists = self
            .selected_widget_id
            .as_deref()
            .is_some_and(|wid| active_tab.is_some_and(|t| t.widgets.iter().any(|w| w.id == wid)));
        if !widget_exists {
            self.selected_widget_id =
                active_tab.and_then(|t| t.widgets.first().map(|w| w.id.clone()));
        }
    }

    fn active_tab(&self) -> Option<&TabDef> {
        let scene = self.scene.as_ref()?;
        let tab_id = self
            .active_tab_id
            .as_deref()
            .unwrap_or(scene.active_tab.as_str());
        scene
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .or_else(|| scene.tabs.first())
    }

    fn selected_widget(&self) -> Option<&WidgetDef> {
        let tab = self.active_tab()?;
        let widget_id = self.selected_widget_id.as_deref()?;
        tab.widgets.iter().find(|w| w.id == widget_id)
    }

    fn selected_widget_mut(&mut self) -> Option<&mut WidgetDef> {
        let tab_id = self.active_tab_id.clone()?;
        let widget_id = self.selected_widget_id.clone()?;
        let scene = self.scene.as_mut()?;
        let tab = scene.tabs.iter_mut().find(|t| t.id == tab_id)?;
        tab.widgets.iter_mut().find(|w| w.id == widget_id)
    }

    fn set_banner(&mut self, tone: BannerTone, message: impl Into<String>) {
        self.banner = Some((tone, message.into()));
    }

    fn handle_mutation_error(&mut self, err: &HubClientError) {
        if err.is_auth_error() {
            self.status = ConnectionStatus::AuthError;
        }
        self.set_banner(BannerTone::Error, err.to_string());
    }

    fn bump_poll_epoch(&mut self) {
        self.poll_epoch = self.poll_epoch.wrapping_add(1);
    }

    fn bump_scene_edit_gen(&mut self) {
        self.scene_edit_gen = self.scene_edit_gen.wrapping_add(1);
    }

    // --- Interactive Actions (Non-Blocking Background Executor) ---

    fn trigger_refresh(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.manual_refresh {
            return;
        }
        self.in_flight.manual_refresh = true;
        let started_epoch = self.poll_epoch;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { fetch_poll_snapshot(&client) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.apply_poll_snapshot(snapshot, started_epoch, true);
                cx.notify();
            });
        })
        .detach();
    }

    fn select_tab(&mut self, tab_id: String, cx: &mut Context<Self>) {
        self.active_tab_id = Some(tab_id);
        self.selected_widget_id = self
            .active_tab()
            .and_then(|t| t.widgets.first().map(|w| w.id.clone()));
        cx.notify();
    }

    fn select_widget(&mut self, widget_id: String, cx: &mut Context<Self>) {
        self.selected_widget_id = Some(widget_id);
        cx.notify();
    }

    fn set_active_target(&mut self, target_id: String, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.set_active_target(&target_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) => {
                        view.bump_poll_epoch();
                        view.active_target = Some(resp.active_target.clone());
                        for t in &mut view.targets {
                            t.active = t.target_id == resp.active_target;
                        }
                        view.set_banner(
                            BannerTone::Success,
                            format!("Active target switched to `{}`", resp.active_target),
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn send_ping_toast(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.send_toast("Ping from cyd-gpui", 2500, None) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) => {
                        let msg = if resp.sent {
                            format!("Ping toast delivered to {} deck(s)", resp.delivered_devices)
                        } else {
                            "Ping toast accepted (0 connected decks)".to_owned()
                        };
                        view.set_banner(BannerTone::Success, msg);
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_preset_to_selected(&mut self, preset_rgb: u32, cx: &mut Context<Self>) {
        if let Some(widget) = self.selected_widget_mut() {
            apply_color_preset(widget, preset_rgb);
            self.scene_dirty = true;
            self.bump_scene_edit_gen();
            self.set_banner(
                BannerTone::Info,
                "Updated widget color locally — click Push Scene to apply to deck",
            );
            cx.notify();
        }
    }

    fn step_selected_value(&mut self, delta_pct: i32, cx: &mut Context<Self>) {
        if let Some(widget) = self.selected_widget_mut()
            && step_widget_value(widget, delta_pct)
        {
            self.scene_dirty = true;
            self.bump_scene_edit_gen();
            self.set_banner(
                BannerTone::Info,
                "Updated widget value locally — click Push Scene to apply to deck",
            );
            cx.notify();
        }
    }

    fn discard_local_scene_edits(&mut self, cx: &mut Context<Self>) {
        if let Some(ref server) = self.server_scene {
            self.scene = Some(server.clone());
            self.scene_dirty = false;
            self.bump_scene_edit_gen();
            self.reconcile_selection();
            self.set_banner(BannerTone::Info, "Discarded unsaved local scene edits");
            cx.notify();
        }
    }

    fn push_scene(&mut self, cx: &mut Context<Self>) {
        let Some(scene_to_push) = self.scene.clone() else {
            return;
        };
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let pushed_gen = self.scene_edit_gen;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.put_scene(&scene_to_push) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(updated) => {
                        let rev = updated.revision;
                        view.bump_poll_epoch();
                        view.server_scene = Some(updated.clone());
                        if view.scene_edit_gen == pushed_gen {
                            view.scene = Some(updated);
                            view.scene_dirty = false;
                            view.reconcile_selection();
                            view.set_banner(
                                BannerTone::Success,
                                format!("Scene pushed & broadcast to decks (rev {rev})"),
                            );
                        } else {
                            view.set_banner(
                                BannerTone::Info,
                                format!("Scene rev {rev} pushed; newer local edits remain unsaved"),
                            );
                        }
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn resync_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.resync_scene(&device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) => view.set_banner(
                        BannerTone::Success,
                        format!(
                            "Queued scene rev {} resync for `{}`",
                            resp.scene_revision, resp.device_id
                        ),
                    ),
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn resync_all_connected(&mut self, cx: &mut Context<Self>) {
        let connected_ids: Vec<String> = self
            .devices
            .iter()
            .filter(|d| d.connected)
            .map(|d| d.device_id.clone())
            .collect();
        if connected_ids.is_empty() {
            self.set_banner(BannerTone::Info, "No connected decks available to resync");
            cx.notify();
            return;
        }
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let mut ok_count = 0usize;
                    let mut last_err = None;
                    for id in connected_ids {
                        match client.resync_scene(&id) {
                            Ok(_) => ok_count += 1,
                            Err(err) => last_err = Some(err),
                        }
                    }
                    (ok_count, last_err)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match outcome {
                    (count, None) => view.set_banner(
                        BannerTone::Success,
                        format!("Queued scene resync for {count} connected deck(s)"),
                    ),
                    (count, Some(err)) => {
                        if err.is_auth_error() {
                            view.status = ConnectionStatus::AuthError;
                        }
                        view.set_banner(
                            BannerTone::Error,
                            format!("Resynced {count} deck(s); error: {err}"),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn release_device_serial(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.release_serial(&device_id, RELEASE_SERIAL_TTL_SECS) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) => {
                        view.bump_poll_epoch();
                        if let Some(dev) = view
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == resp.device_id)
                        {
                            dev.serial_released = true;
                        }
                        if resp.all_handles_closed {
                            view.set_banner(
                                BannerTone::Success,
                                format!(
                                    "Released COM for `{}` ({}s lease, closed {} session(s))",
                                    resp.device_id, resp.ttl_secs, resp.closed_sessions
                                ),
                            );
                        } else {
                            view.set_banner(
                                BannerTone::Error,
                                format!(
                                    "COM lease active for `{}` ({}s), but not all OS handles closed before timeout — wait before flashing",
                                    resp.device_id, resp.ttl_secs
                                ),
                            );
                        }
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reclaim_device_serial(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.reclaim_serial(&device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) => {
                        view.bump_poll_epoch();
                        if let Some(dev) = view
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == resp.device_id)
                        {
                            dev.serial_released = false;
                        }
                        view.set_banner(
                            BannerTone::Success,
                            format!("Reclaimed COM ownership for `{}`", resp.device_id),
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- UI Rendering Helpers ---

    #[allow(clippy::too_many_lines)]
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hub_meta = self.health.as_ref().map_or_else(
            || format!("Hub: {}", self.client.base_url()),
            |h| {
                format!(
                    "{} · {} · rev {}",
                    h.hub_id,
                    self.client.base_url(),
                    h.scene_revision
                )
            },
        );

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
                let dot_color = if target.online { SUCCESS } else { TEXT_DIM };

                div()
                    .id(("target-chip", idx))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(if is_active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .bg(if is_active {
                        rgba(0x38bd_f824)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if is_active { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if is_active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_active_target(target_id.clone(), cx);
                    }))
                    .child(div().size(px(7.0)).rounded_full().bg(rgb(dot_color)))
                    .child(target.target_id.clone())
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_2p5()
            .p_3p5()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .size(px(34.0))
                                    .rounded_lg()
                                    .bg(rgb(ACCENT_STRONG))
                                    .border_1()
                                    .border_color(rgb(ACCENT))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("CYD"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child("cyd-deck Native Control Console"),
                                    )
                                    .child(
                                        div().text_xs().text_color(rgb(TEXT_MUTED)).child(hub_meta),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_full()
                                    .bg(rgba(self.status.pill_bg_rgba()))
                                    .border_1()
                                    .border_color(rgb(self.status.dot_color()))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(
                                        div()
                                            .size(px(7.0))
                                            .rounded_full()
                                            .bg(rgb(self.status.dot_color())),
                                    )
                                    .child(self.status.label()),
                            )
                            .child(
                                action_button("btn-ping-toast", "Send Ping Toast", true).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.send_ping_toast(cx);
                                    }),
                                ),
                            )
                            .child(action_button("btn-refresh", "Refresh", false).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.trigger_refresh(cx);
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_DIM))
                            .child("ACTIVE TARGET:"),
                    )
                    .children(if target_chips.is_empty() {
                        vec![
                            div()
                                .id("no-targets-placeholder")
                                .text_xs()
                                .text_color(rgb(TEXT_DIM))
                                .child("No registered target agents")
                                .into_any_element(),
                        ]
                    } else {
                        target_chips
                            .into_iter()
                            .map(IntoElement::into_any_element)
                            .collect()
                    }),
            )
    }

    #[allow(clippy::too_many_lines)]
    fn render_deck_preview(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ref scene) = self.scene else {
            return div()
                .flex_1()
                .p_4()
                .rounded_xl()
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(BORDER))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .min_h(px(DECK_CANVAS_H + 60.0))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(TEXT_MUTED))
                        .child("Waiting for SceneDocument from cyd-hub..."),
                );
        };

        let active_tab = self.active_tab();
        let active_tab_id = active_tab.map(|t| t.id.as_str());

        let tab_pills: Vec<_> = scene
            .tabs
            .iter()
            .enumerate()
            .map(|(idx, tab)| {
                let is_active = active_tab_id == Some(tab.id.as_str());
                let tab_id = tab.id.clone();
                div()
                    .id(("tab-pill", idx))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if is_active {
                        rgb(ACCENT_STRONG)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if is_active { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if is_active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.select_tab(tab_id.clone(), cx);
                    }))
                    .child(tab.title.clone())
                    .child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(rgba(0x070b_1155))
                            .text_color(rgb(TEXT_MUTED))
                            .child(tab.scope.badge_label()),
                    )
            })
            .collect();

        let grid_w = DECK_CANVAS_W - (DECK_PADDING * 2.0);
        let grid_h = DECK_CANVAS_H - DECK_CHROME_H - (DECK_PADDING * 2.0);

        let widget_elements: Vec<_> = active_tab.map_or_else(Vec::new, |tab| {
            tab.widgets
                .iter()
                .enumerate()
                .map(|(idx, widget)| {
                    let is_selected =
                        self.selected_widget_id.as_deref() == Some(widget.id.as_str());
                    let (x, y, w, h) = compute_widget_rect(
                        widget.col,
                        widget.row,
                        widget.col_span,
                        widget.row_span,
                        tab.cols,
                        tab.rows,
                        grid_w,
                        grid_h,
                        DECK_GRID_GAP,
                    );
                    let widget_id = widget.id.clone();
                    render_widget_tile(idx, widget, x, y, w, h, is_selected).on_click(cx.listener(
                        move |view, _, _, cx| {
                            view.select_widget(widget_id.clone(), cx);
                        },
                    ))
                })
                .collect()
        });

        let chrome_right = format!(
            "{}×{} · rev {}{}",
            scene.screen_w,
            scene.screen_h,
            scene.revision,
            if self.scene_dirty { " (modified)" } else { "" }
        );

        div()
            .flex_1()
            .p_3p5()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_3()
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
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Interactive Deck Preview"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_DIM))
                                    .child("1024×600 aspect · click widget to inspect"),
                            ),
                    )
                    .child(div().flex().items_center().gap_1p5().children(tab_pills)),
            )
            .child(
                // Hardware Bezel Frame (exact 1024:600 proportion)
                div()
                    .w(px(DECK_CANVAS_W))
                    .h(px(DECK_CANVAS_H))
                    .rounded_xl()
                    .bg(rgb(BG_SUBTLE))
                    .border_2()
                    .border_color(rgb(BORDER_STRONG))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        // Top Deck Chrome Bar
                        div()
                            .h(px(DECK_CHROME_H))
                            .px_3()
                            .bg(rgb(0x0b_12_20))
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(ACCENT))
                                            .child(scene.name.clone()),
                                    )
                                    .child(
                                        div().text_color(rgb(TEXT_MUTED)).child(
                                            active_tab.map_or("—".to_owned(), |t| {
                                                format!("/ {}", t.title)
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_color(if self.scene_dirty {
                                        rgb(WARN)
                                    } else {
                                        rgb(TEXT_DIM)
                                    })
                                    .child(chrome_right),
                            ),
                    )
                    .child(
                        // Proportional Absolute-Positioned Widget Grid
                        div().flex_1().p(px(DECK_PADDING)).child(
                            div()
                                .relative()
                                .w(px(grid_w))
                                .h(px(grid_h))
                                .children(widget_elements),
                        ),
                    ),
            )
    }

    fn render_inspector_and_pairing(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(390.0))
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_widget_inspector(cx))
            .child(self.render_pairing_card())
    }

    #[allow(clippy::too_many_lines)]
    fn render_widget_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut card = div()
            .p_3p5()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Widget Inspector"),
                    )
                    .when(self.scene_dirty, |el| {
                        el.child(
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded_full()
                                .bg(rgba(0xf59e_0b24))
                                .border_1()
                                .border_color(rgb(WARN))
                                .text_xs()
                                .text_color(rgb(WARN))
                                .child("Unsaved edits"),
                        )
                    }),
            );

        if let (Some(scene), Some(widget)) = (self.scene.as_ref(), self.selected_widget()) {
            let bg_val = widget.bg_rgb.unwrap_or(0x001E_293B) & MAX_RGB_COLOR;
            let fg_val = widget.fg_rgb.unwrap_or(0x00F8_FAFC) & MAX_RGB_COLOR;
            let action_summary = summarize_action(scene.actions.get(&widget.id));
            let supports_value = matches!(widget.kind, WidgetKind::Slider | WidgetKind::Gauge);

            let preset_swatches: Vec<_> = COLOR_PRESETS
                .iter()
                .enumerate()
                .map(|(idx, (name, color))| {
                    let color_val = *color;
                    let active_color =
                        if matches!(widget.kind, WidgetKind::Slider | WidgetKind::Gauge) {
                            fg_val
                        } else {
                            bg_val
                        };
                    let is_current = active_color == color_val;

                    div()
                        .id(("color-preset", idx))
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1p5()
                        .py_0p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(rgb(BG_CARD))
                        .border_1()
                        .border_color(if is_current { rgb(ACCENT) } else { rgb(BORDER) })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.apply_preset_to_selected(color_val, cx);
                        }))
                        .child(div().size(px(11.0)).rounded_sm().bg(rgb(color_val)))
                        .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(*name))
                })
                .collect();

            card = card
                .child(
                    div()
                        .p_2p5()
                        .rounded_lg()
                        .bg(rgb(BG_CARD))
                        .border_1()
                        .border_color(rgb(BORDER))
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
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child(widget.label.clone()),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(rgba(0x38bd_f820))
                                        .text_xs()
                                        .text_color(rgb(ACCENT))
                                        .child(widget.kind.display_name()),
                                ),
                        )
                        .child(kv_row("Widget ID", widget.id.clone()))
                        .child(kv_row(
                            "Grid / Span",
                            format!(
                                "col {}, row {} ({}×{})",
                                widget.col, widget.row, widget.col_span, widget.row_span
                            ),
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_xs()
                                .child(div().text_color(rgb(TEXT_DIM)).child("Colors"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(color_chip("BG", bg_val))
                                        .child(color_chip("FG", fg_val)),
                                ),
                        )
                        .when_some(widget.value, |el, val| {
                            let range = format!(
                                "{val} ({}..{})",
                                widget.min_value.unwrap_or(0),
                                widget.max_value.unwrap_or(1000)
                            );
                            el.child(kv_row("Value", range))
                        })
                        .when_some(widget.img_hash16.as_ref(), |el, hash| {
                            el.child(kv_row("Asset", truncate_asset_hash(hash)))
                        })
                        .child(kv_row("Bound Action", action_summary)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(TEXT_DIM))
                                .child(if supports_value {
                                    "Accent Color Preset:"
                                } else {
                                    "Background Color Preset:"
                                }),
                        )
                        .child(div().flex().flex_wrap().gap_1p5().children(preset_swatches)),
                )
                .when(supports_value, |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(TEXT_DIM)).child("Value:"))
                            .child(action_button("btn-val-dec", "-10%", false).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.step_selected_value(-10, cx);
                                }),
                            ))
                            .child(action_button("btn-val-inc", "+10%", false).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.step_selected_value(10, cx);
                                }),
                            )),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pt_1()
                        .child(
                            action_button("btn-push-scene", "Push Scene", true).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.push_scene(cx);
                                }),
                            ),
                        )
                        .when(self.scene_dirty, |el| {
                            el.child(
                                action_button("btn-discard-scene", "Discard", false).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.discard_local_scene_edits(cx);
                                    }),
                                ),
                            )
                        })
                        .child(
                            action_button("btn-resync-all", "Resync Deck", false).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.resync_all_connected(cx);
                                }),
                            ),
                        ),
                );
        } else {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("Select any widget on the Deck Preview to inspect and edit it."),
            );
        }

        card
    }

    fn render_pairing_card(&self) -> impl IntoElement {
        let port_text = self.pairing.as_ref().and_then(|p| p.wss_port).map_or_else(
            || "Not enabled".to_owned(),
            |p| format!("wss://:<{p}> (TCP {p})"),
        );

        let fingerprint_text = self
            .pairing
            .as_ref()
            .and_then(|p| p.cert_sha256_hex.as_deref())
            .map_or_else(
                || "No TLS leaf certificate configured".to_owned(),
                format_fingerprint_grouped,
            );

        div()
            .p_3p5()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Hub wss:// Pairing"),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(rgba(0xa855_f722))
                            .text_xs()
                            .text_color(rgb(PURPLE))
                            .child("ECDSA P-256"),
                    ),
            )
            .child(kv_row("WSS Port", port_text))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_DIM))
                            .child("SHA-256 Leaf Cert Fingerprint:"),
                    )
                    .child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(rgb(BG_SUBTLE))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .child(fingerprint_text),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_DIM))
                    .child("Public TLS pinning info only — PSKs & API tokens are never displayed."),
            )
    }

    fn render_devices_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cards: Vec<_> = self
            .devices
            .iter()
            .enumerate()
            .map(|(idx, dev)| Self::render_device_card(idx, dev, cx))
            .collect();

        div()
            .p_3p5()
            .rounded_xl()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(format!(
                                "Paired Devices & Live Telemetry ({})",
                                self.devices.len()
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_DIM))
                            .child("Polled every 2s over authenticated loopback API"),
                    ),
            )
            .child(if cards.is_empty() {
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(BG_CARD))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("No paired decks reported by cyd-hub yet.")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .children(cards)
                    .into_any_element()
            })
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
            (true, Some(ActiveTransport::Wifi)) => SUCCESS,
            _ => TEXT_DIM,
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
            "Latency p50/p95/p99: {} · Events: {} (dedup {}) · Errs: {}/{}",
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
            .p_3()
            .rounded_lg()
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(if dev.connected {
                rgb(BORDER_STRONG)
            } else {
                rgb(BORDER)
            })
            .flex()
            .flex_col()
            .gap_2()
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
                            .gap_2()
                            .child(div().size(px(8.0)).rounded_full().bg(rgb(if dev.connected {
                                SUCCESS
                            } else {
                                TEXT_DIM
                            })))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(dev.name.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_DIM))
                                    .child(dev.device_id.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(dev.serial_released, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(rgba(0xf59e_0b24))
                                        .text_xs()
                                        .text_color(rgb(WARN))
                                        .child("COM RELEASED"),
                                )
                            })
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(BG_SUBTLE))
                                    .border_1()
                                    .border_color(rgb(transport_color))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(transport_color))
                                    .child(transport_label),
                            ),
                    ),
            )
            .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(format!(
                "Port: {port} · FW: {fw} · Panel: {res} · Scene: {rev}"
            )))
            .child(
                div()
                    .text_xs()
                    .text_color(if has_underruns {
                        rgb(DANGER)
                    } else {
                        rgb(ACCENT)
                    })
                    .child(telemetry_line),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_DIM))
                    .child(latency_line),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_1()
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

    fn render_banner(&self) -> Option<impl IntoElement> {
        let (tone, msg) = self.banner.as_ref()?;
        let (border_c, text_c, bg_rgba) = match tone {
            BannerTone::Info => (BORDER_STRONG, TEXT_MUTED, 0x0e15_22ff),
            BannerTone::Success => (SUCCESS, SUCCESS, 0x22c5_5e18),
            BannerTone::Error => (DANGER, DANGER, 0xef44_441c),
        };
        Some(
            div()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .bg(rgba(bg_rgba))
                .border_1()
                .border_color(rgb(border_c))
                .text_xs()
                .text_color(rgb(text_c))
                .child(msg.clone()),
        )
    }
}

impl Render for ControlConsole {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("cyd-gpui-root")
            .size_full()
            .overflow_y_scroll()
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .p_4()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(self.render_header(cx))
            .children(self.render_banner())
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_3p5()
                    .child(self.render_deck_preview(cx))
                    .child(self.render_inspector_and_pairing(cx)),
            )
            .child(self.render_devices_strip(cx))
    }
}

// --- Background Polling Helper ---

fn fetch_poll_snapshot(client: &HubClient) -> PollSnapshot {
    let health = client.health();
    if health.is_err() {
        return PollSnapshot {
            health,
            devices: None,
            targets: None,
            scene: None,
            pairing: None,
        };
    }

    let devices = client.devices().ok().map(|r| r.devices);
    let targets = client.targets().ok().map(|r| (r.active_target, r.targets));
    let scene = client.get_scene().ok();
    let pairing = client.hub_pairing().ok();

    PollSnapshot {
        health,
        devices,
        targets,
        scene,
        pairing,
    }
}

// --- Pure UI Components & Layout/Formatting Helpers ---

fn action_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    primary: bool,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px_2p5()
        .py_1()
        .rounded_md()
        .border_1()
        .cursor_pointer()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .bg(if primary {
            rgb(ACCENT_STRONG)
        } else {
            rgb(BG_CARD)
        })
        .border_color(if primary { rgb(ACCENT) } else { rgb(BORDER) })
        .text_color(rgb(TEXT_PRIMARY))
        .hover(|s| {
            s.border_color(rgb(ACCENT)).bg(if primary {
                rgb(0x1d_4e_d8)
            } else {
                rgb(0x18_25_3d)
            })
        })
        .child(label.into())
}

fn kv_row(key: &'static str, value: String) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_xs()
        .child(div().text_color(rgb(TEXT_DIM)).child(key))
        .child(
            div()
                .text_color(rgb(TEXT_PRIMARY))
                .font_weight(FontWeight::MEDIUM)
                .child(value),
        )
}

fn color_chip(prefix: &'static str, rgb_val: u32) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .size(px(10.0))
                .rounded_sm()
                .bg(rgb(rgb_val & MAX_RGB_COLOR))
                .border_1()
                .border_color(rgb(BORDER_STRONG)),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child(format!("{prefix} {}", format_rgb_hex(rgb_val))),
        )
}

#[allow(clippy::too_many_lines)]
fn render_widget_tile(
    idx: usize,
    widget: &WidgetDef,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    selected: bool,
) -> gpui::Stateful<Div> {
    let bg_color = widget.bg_rgb.unwrap_or(0x001E_293B) & MAX_RGB_COLOR;
    let fg_color = widget.fg_rgb.unwrap_or(0x00F8_FAFC) & MAX_RGB_COLOR;
    let fill_ratio = compute_value_ratio(widget);

    let mut tile = div()
        .id(("deck-widget", idx))
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .p_2()
        .rounded_lg()
        .bg(rgb(bg_color))
        .border_2()
        .border_color(if selected {
            rgb(ACCENT)
        } else {
            rgb(0x2a_3a_54)
        })
        .cursor_pointer()
        .overflow_hidden()
        .flex()
        .flex_col()
        .justify_between();

    match widget.kind {
        WidgetKind::Button => {
            tile = tile
                .items_center()
                .justify_center()
                .gap_0p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(fg_color))
                        .child(widget.label.clone()),
                )
                .when_some(widget.sublabel.as_ref(), |el, sub| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(sub.clone()),
                    )
                });
        }
        WidgetKind::Slider => {
            let is_vertical = widget.row_span > widget.col_span;
            tile = tile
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
                                .child(widget.label.clone()),
                        )
                        .when_some(widget.sublabel.as_ref(), |el, sub| {
                            el.child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(fg_color))
                                    .child(sub.clone()),
                            )
                        }),
                )
                .child(if is_vertical {
                    let track_h = (h - 44.0).max(24.0);
                    let fill_h = (track_h * fill_ratio).clamp(4.0, track_h);
                    div()
                        .flex_1()
                        .flex()
                        .items_end()
                        .justify_center()
                        .pt_1()
                        .child(
                            div()
                                .w(px(18.0))
                                .h(px(track_h))
                                .rounded_full()
                                .bg(rgb(BG_CARD))
                                .border_1()
                                .border_color(rgb(BORDER))
                                .flex()
                                .flex_col()
                                .justify_end()
                                .overflow_hidden()
                                .child(div().w_full().h(px(fill_h)).bg(rgb(fg_color))),
                        )
                } else {
                    let track_w = (w - 20.0).max(24.0);
                    let fill_w = (track_w * fill_ratio).clamp(4.0, track_w);
                    div()
                        .w(px(track_w))
                        .h(px(10.0))
                        .rounded_full()
                        .bg(rgb(BG_CARD))
                        .overflow_hidden()
                        .child(div().h_full().w(px(fill_w)).bg(rgb(fg_color)))
                });
        }
        WidgetKind::Gauge => {
            let track_w = (w - 20.0).max(24.0);
            let fill_w = (track_w * fill_ratio).clamp(2.0, track_w);
            tile = tile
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
                                .child(widget.label.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(fg_color))
                                .child(widget.sublabel.clone().unwrap_or_else(|| {
                                    format!("{}%", (fill_ratio * 100.0).round() as i32)
                                })),
                        ),
                )
                .child(
                    div()
                        .w(px(track_w))
                        .h(px(8.0))
                        .rounded_full()
                        .bg(rgb(BG_CARD))
                        .overflow_hidden()
                        .child(div().h_full().w(px(fill_w)).bg(rgb(fg_color))),
                );
        }
        WidgetKind::Clock => {
            tile = tile
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(fg_color))
                        .child(widget.sublabel.clone().unwrap_or_else(|| "RTC".to_owned())),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_MUTED))
                        .child(widget.label.clone()),
                );
        }
        WidgetKind::MediaCard => {
            tile = tile
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(ACCENT))
                        .child("MEDIA"),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(fg_color))
                        .child(widget.label.clone()),
                )
                .when_some(widget.sublabel.as_ref(), |el, sub| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(sub.clone()),
                    )
                });
        }
    }

    tile
}

/// Compute proportional `(x, y, width, height)` in pixels for a widget placed on a
/// `cols × rows` deck grid, clamping all coordinates and spans safely inside `(grid_w, grid_h)`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn compute_widget_rect(
    col: u8,
    row: u8,
    col_span: u8,
    row_span: u8,
    cols: u8,
    rows: u8,
    grid_w: f32,
    grid_h: f32,
    gap: f32,
) -> (f32, f32, f32, f32) {
    let cols = cols.clamp(1, MAX_COLS_PER_TAB);
    let rows = rows.clamp(1, MAX_ROWS_PER_TAB);
    let col = col.min(cols - 1);
    let row = row.min(rows - 1);
    let col_span = col_span.clamp(1, cols - col);
    let row_span = row_span.clamp(1, rows - row);

    let grid_w = grid_w.max(1.0);
    let grid_h = grid_h.max(1.0);
    let gap = gap.max(0.0);

    let cols_f = f32::from(cols);
    let rows_f = f32::from(rows);
    let cspan_f = f32::from(col_span);
    let rspan_f = f32::from(row_span);

    let cell_w = ((grid_w - gap * (cols_f - 1.0)) / cols_f).max(1.0);
    let cell_h = ((grid_h - gap * (rows_f - 1.0)) / rows_f).max(1.0);

    let x = (f32::from(col) * (cell_w + gap)).clamp(0.0, (grid_w - 1.0).max(0.0));
    let y = (f32::from(row) * (cell_h + gap)).clamp(0.0, (grid_h - 1.0).max(0.0));
    let w = ((cspan_f * cell_w) + ((cspan_f - 1.0) * gap)).clamp(1.0, (grid_w - x).max(1.0));
    let h = ((rspan_f * cell_h) + ((rspan_f - 1.0) * gap)).clamp(1.0, (grid_h - y).max(1.0));

    (x, y, w, h)
}

/// Compute normalized `0.0..=1.0` ratio for a slider or gauge widget using overflow-safe `i64` math.
#[must_use]
pub fn compute_value_ratio(widget: &WidgetDef) -> f32 {
    let min_i32 = widget.min_value.unwrap_or(0);
    let max_i32 = widget.max_value.unwrap_or(1000);
    let min_v = i64::from(min_i32);
    let max_v = i64::from(max_i32);
    let span = max_v - min_v;
    if span <= 0 {
        return 0.0;
    }
    let val = i64::from(widget.value.unwrap_or(min_i32)).clamp(min_v, max_v);
    (((val - min_v) as f64) / (span as f64)).clamp(0.0, 1.0) as f32
}

/// Apply a dark-studio color preset to a widget (sets `fg_rgb` for slider/gauge accent or
/// `bg_rgb` for buttons/cards/clocks).
pub fn apply_color_preset(widget: &mut WidgetDef, preset_rgb: u32) {
    let masked = preset_rgb & MAX_RGB_COLOR;
    match widget.kind {
        WidgetKind::Slider | WidgetKind::Gauge => widget.fg_rgb = Some(masked),
        WidgetKind::Button | WidgetKind::Clock | WidgetKind::MediaCard => {
            widget.bg_rgb = Some(masked);
        }
    }
}

/// Step a slider or gauge widget's `value` by `delta_pct` percent of its `(min..=max)` range
/// using overflow-safe `i64`/`i128` arithmetic. Returns `true` only when the value actually changed.
pub fn step_widget_value(widget: &mut WidgetDef, delta_pct: i32) -> bool {
    if !matches!(widget.kind, WidgetKind::Slider | WidgetKind::Gauge) || delta_pct == 0 {
        return false;
    }
    let min_i32 = widget.min_value.unwrap_or(0);
    let max_i32 = widget.max_value.unwrap_or(1000);
    let min_v = i64::from(min_i32);
    let max_v = i64::from(max_i32);
    let span = max_v - min_v;
    if span <= 0 {
        return false;
    }
    let mut step = ((i128::from(span) * i128::from(delta_pct)) / 100)
        .clamp(i128::from(-span), i128::from(span)) as i64;
    if step == 0 {
        step = if delta_pct > 0 { 1 } else { -1 };
    }
    let current = i64::from(widget.value.unwrap_or(min_i32)).clamp(min_v, max_v);
    let next = current.saturating_add(step).clamp(min_v, max_v);
    if next == current && widget.value == Some(next as i32) {
        return false;
    }
    widget.value = Some(next as i32);
    let pct = ((i128::from(next - min_v) * 100) / i128::from(span)).clamp(0, 100);
    widget.sublabel = Some(format!("{pct}%"));
    true
}

/// Safely truncate an asset hash to at most 12 Unicode scalar values without slicing mid-codepoint.
#[must_use]
pub fn truncate_asset_hash(hash: &str) -> String {
    let mut chars = hash.chars();
    let prefix: String = chars.by_ref().take(12).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Format a 24-bit RGB integer as `#RRGGBB`.
#[must_use]
pub fn format_rgb_hex(rgb_val: u32) -> String {
    format!("#{:06X}", rgb_val & MAX_RGB_COLOR)
}

/// Format [`LatencyStats`] into `p50 / p95 / p99 ms` or `—` when no samples exist.
#[must_use]
pub fn format_latency_ms(stats: &LatencyStats) -> String {
    if stats.sample_count == 0 {
        return "—".to_owned();
    }
    format!(
        "{:.1} / {:.1} / {:.1} ms",
        stats.p50_us as f64 / 1000.0,
        stats.p95_us as f64 / 1000.0,
        stats.p99_us as f64 / 1000.0
    )
}

/// Format byte sizes cleanly in KiB or MiB for telemetry cards.
#[must_use]
pub fn format_bytes_human(bytes: u32) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", f64::from(bytes) / (1024.0 * 1024.0))
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

/// Format a 64-character SHA-256 hex digest in space-separated 8-character chunks for readability.
#[must_use]
pub fn format_fingerprint_grouped(hex: &str) -> String {
    let trimmed = hex.trim();
    if trimmed.is_empty() {
        return "—".to_owned();
    }
    trimmed
        .as_bytes()
        .chunks(8)
        .filter_map(|chunk| std::str::from_utf8(chunk).ok())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deck_canvas_preserves_exact_1024_by_600_aspect_ratio() {
        assert_eq!(DECK_CANVAS_W as u32 * 600, DECK_CANVAS_H as u32 * 1024);
    }

    #[test]
    fn compute_widget_rect_spans_grid_cells_accurately() {
        let (x, y, w, h) = compute_widget_rect(0, 0, 2, 1, 5, 4, 500.0, 300.0, 10.0);
        assert!((x - 0.0).abs() < 1e-4);
        assert!((y - 0.0).abs() < 1e-4);
        // cell_w = (500 - 40) / 5 = 92; 2 cells + 1 gap = 194
        assert!((w - 194.0).abs() < 1e-4);
        // cell_h = (300 - 30) / 4 = 67.5
        assert!((h - 67.5).abs() < 1e-4);
    }

    #[test]
    fn step_widget_value_clamps_within_bounds_and_updates_sublabel() {
        let mut slider = WidgetDef {
            id: "slider_master".to_owned(),
            kind: WidgetKind::Slider,
            label: "Master".to_owned(),
            sublabel: Some("50%".to_owned()),
            row: 0,
            col: 4,
            row_span: 3,
            col_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x0038_BDF8),
            min_value: Some(0),
            max_value: Some(1000),
            value: Some(950),
            long_press_ms: None,
            img_hash16: None,
        };

        assert!(step_widget_value(&mut slider, 10));
        assert_eq!(slider.value, Some(1000));
        assert_eq!(slider.sublabel.as_deref(), Some("100%"));

        assert!(step_widget_value(&mut slider, -25));
        assert_eq!(slider.value, Some(750));
        assert_eq!(slider.sublabel.as_deref(), Some("75%"));
    }

    #[test]
    fn formatting_helpers_handle_edge_cases() {
        assert_eq!(format_rgb_hex(0x0038_BDF8), "#38BDF8");
        assert_eq!(format_latency_ms(&LatencyStats::default()), "—");
        assert_eq!(
            format_latency_ms(&LatencyStats {
                sample_count: 10,
                p50_us: 1500,
                p95_us: 4200,
                p99_us: 8900,
                max_us: 9000,
            }),
            "1.5 / 4.2 / 8.9 ms"
        );
        assert_eq!(format_bytes_human(196_608), "192 KiB");
        assert_eq!(format_bytes_human(3_145_728), "3.00 MiB");
        assert_eq!(
            format_fingerprint_grouped("0123456789abcdef"),
            "01234567 89abcdef"
        );
    }

    #[test]
    fn apply_color_preset_targets_bg_for_buttons_and_fg_for_sliders() {
        let mut button = WidgetDef {
            id: "btn_1".to_owned(),
            kind: WidgetKind::Button,
            label: "Mute".to_owned(),
            sublabel: None,
            row: 0,
            col: 0,
            row_span: 1,
            col_span: 1,
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            min_value: None,
            max_value: None,
            value: None,
            long_press_ms: None,
            img_hash16: None,
        };
        apply_color_preset(&mut button, 0xFF7C_3AED);
        assert_eq!(button.bg_rgb, Some(0x007C_3AED));
        assert_eq!(button.fg_rgb, Some(0x00F8_FAFC));

        let mut gauge = button;
        gauge.kind = WidgetKind::Gauge;
        apply_color_preset(&mut gauge, 0x0022_C55E);
        assert_eq!(gauge.fg_rgb, Some(0x0022_C55E));
    }

    #[test]
    fn value_math_handles_full_i32_min_to_max_range_without_overflow() {
        let mut extreme = WidgetDef {
            id: "slider_extreme".to_owned(),
            kind: WidgetKind::Slider,
            label: "Extreme".to_owned(),
            sublabel: None,
            row: 0,
            col: 0,
            row_span: 1,
            col_span: 1,
            bg_rgb: None,
            fg_rgb: None,
            min_value: Some(i32::MIN),
            max_value: Some(i32::MAX),
            value: Some(0),
            long_press_ms: None,
            img_hash16: None,
        };

        let ratio = compute_value_ratio(&extreme);
        assert!((ratio - 0.5).abs() < 1e-4, "expected ~0.5, got {ratio}");

        assert!(step_widget_value(&mut extreme, 10));
        assert!(extreme.value.expect("val") > 0);
        assert_eq!(extreme.sublabel.as_deref(), Some("60%"));

        extreme.value = Some(i32::MAX);
        assert!((compute_value_ratio(&extreme) - 1.0).abs() < 1e-6);
        assert!(
            !step_widget_value(&mut extreme, 10),
            "at upper bound must return false"
        );

        extreme.value = Some(i32::MIN);
        assert!((compute_value_ratio(&extreme) - 0.0).abs() < 1e-6);
        assert!(
            !step_widget_value(&mut extreme, -10),
            "at lower bound must return false"
        );

        // Small span uses minimum +-1 step and does not dirty once clamped.
        extreme.min_value = Some(0);
        extreme.max_value = Some(5);
        extreme.value = Some(4);
        assert!(step_widget_value(&mut extreme, 10));
        assert_eq!(extreme.value, Some(5));
        assert_eq!(extreme.sublabel.as_deref(), Some("100%"));
        assert!(!step_widget_value(&mut extreme, 10));
    }

    #[test]
    fn compute_widget_rect_clamps_out_of_bounds_grid_inputs() {
        let grid_w = 616.0;
        let grid_h = 325.0;
        let (x, y, w, h) = compute_widget_rect(99, 99, 50, 50, 200, 200, grid_w, grid_h, 6.0);
        assert!(x >= 0.0 && y >= 0.0);
        assert!(w >= 1.0 && h >= 1.0);
        assert!(x + w <= grid_w + 1e-3);
        assert!(y + h <= grid_h + 1e-3);

        let (x0, y0, w0, h0) = compute_widget_rect(0, 0, 0, 0, 0, 0, grid_w, grid_h, 6.0);
        assert!((x0 - 0.0).abs() < 1e-4);
        assert!((y0 - 0.0).abs() < 1e-4);
        assert!((w0 - grid_w).abs() < 1e-3);
        assert!((h0 - grid_h).abs() < 1e-3);
    }

    #[test]
    fn truncate_asset_hash_is_utf8_safe() {
        assert_eq!(truncate_asset_hash("0123456789ab"), "0123456789ab");
        assert_eq!(truncate_asset_hash("0123456789abcdef"), "0123456789ab…");
        assert_eq!(
            truncate_asset_hash("🔥🚀✨🎵🎛️🎚️🔊🔇💻🖥️📱⚡🌟"),
            "🔥🚀✨🎵🎛\u{fe0f}🎚\u{fe0f}🔊🔇💻🖥…"
        );
    }
}
