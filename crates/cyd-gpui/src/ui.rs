//! Native GPU-accelerated GPUI Control Console (`docs/ARCHITECTURE.md` §8.3).
//!
//! Renders a dark-studio desktop console matching `web/app/`'s slate/cyan palette:
//! - Header bar with live Hub status pill, active target switcher chips, Refresh, and Ping Toast.
//! - Proportional `1024x600` interactive Deck Preview with tab pills and click-to-inspect widgets.
//! - Widget Inspector with live color preset edits, value steppers, Push Scene (`PUT /api/v1/scene`),
//!   and deck resync triggers.
//! - Hub `wss://` pairing metadata card (port + SHA-256 leaf cert fingerprint, never secrets)
//!   with 1-click USB Wi-Fi & WSS provisioning.
//! - Live Devices & Telemetry strip with SRAM/PSRAM, RGB underruns, RSSI, latency percentiles,
//!   and one-click `Resync`, `Release COM`, and `Reclaim COM` buttons.

use std::fmt::{self, Write as _};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Context, CursorStyle, Div, FocusHandle, FontWeight, KeyDownEvent, MouseButton, MouseMoveEvent,
    MouseUpEvent, Point, ScrollHandle, SharedString, Task, Window, div, px, rgb, rgba,
};
use zeroize::{Zeroize as _, Zeroizing};

use crate::hub_client::{
    ActiveTransport, CompositeNodeKind, DeviceSnapshot, HealthResponse, HubClient, HubClientError,
    HubPairingInfo, IconSpec, LatencyStats, MAX_HUB_WSS_URL_LEN, MAX_NODE_GROW,
    MAX_NODES_PER_COMPOSITE, MAX_RGB_COLOR, MAX_WIFI_PASS_LEN, MAX_WIFI_SSID_LEN, MetaWidgetSource,
    MetaWidgetTemplate, PowerTelemetry, ProvisionNetRequest, SceneDocument, TabDef, TargetInfo,
    WidgetDef, WidgetKind, generate_lua_preview, summarize_action, validate_hub_wss_url,
    validate_provision_net_request,
};
use crate::icons::{
    HubIconAssetSource, ICON_DEFAULT_SIZE_PX, ICON_DEFAULT_STROKE_X10, ICON_FETCH_BATCH_SIZE,
    ICON_MAX_SIZE_PX, ICON_MIN_SIZE_PX, ICON_PICKER_CATEGORIES, ICON_PICKER_PAGE_STEP,
    ICON_STROKE_PRESETS, ICON_TINT_SWATCHES, IconPickerState, IconSlot,
    collect_referenced_icon_names, render_lucide_icon,
};
use crate::studio::{
    ActionPreset, DeckWidgetDrag, DragGhost, FONT_SIZE_PRESETS, GROW_PRESETS, PaletteKindDrag,
    SIZE_PX_PRESETS, SPACING_PRESETS, SPAN_PRESETS, STUDIO_BG_SWATCHES, STUDIO_FG_SWATCHES,
    ScrollbarDragState, StudioCanvasCallbacks, StudioNodeDrag, StudioState, TEMPLATE_NAME_PRESETS,
    TemplateToDeckDrag, TreeDropMode, allocate_unique_template_id, compute_node_depths,
    compute_scroll_offset_from_drag, delete_node_subtree, ensure_node_id, insert_node,
    insert_node_at, instantiate_meta_widget_at, instantiate_meta_widget_into_scene, is_builtin_id,
    is_grid_rect_open, label_id_presets_for_kind, move_node_sibling,
    render_composite_tree_interactive, render_composite_tree_readonly,
    render_draggable_scrollbar_rail, reparent_or_reorder_node, set_node_gap, set_node_grow,
    set_node_h_px, set_node_pad, set_node_w_px, step_node_gap_px, step_node_h_px, step_node_pad_px,
    step_node_value, step_node_w_px,
};

/// Background polling cadence (2 seconds, non-blocking via GPUI background executor).
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Default lease TTL in seconds for `Release COM` (5 minutes, matching `cyd-hub`).
const RELEASE_SERIAL_TTL_SECS: u64 = 300;

/// Exact `1024:600` aspect-ratio deck canvas baseline dimensions (`640 / 375 == 1024 / 600`).
const DECK_CANVAS_W: f32 = 640.0;
const DECK_CANVAS_H: f32 = 375.0;
const DECK_CHROME_H: f32 = 24.0;
const DECK_PADDING: f32 = 8.0;
const DECK_GRID_GAP: f32 = 5.0;

/// Grid dimension protocol upper bounds matching `crates/cyd-hub/src/scene.rs` (`protocol/schema.cddl`).
const MAX_COLS_PER_TAB: u8 = 16;
const MAX_ROWS_PER_TAB: u8 = 12;

/// Interactive UI grid dimension bounds (supports up to `12×8` dense pro layouts).
pub const MIN_UI_COLS_PER_TAB: u8 = 2;
pub const MAX_UI_COLS_PER_TAB: u8 = 12;
pub const MIN_UI_ROWS_PER_TAB: u8 = 2;
pub const MAX_UI_ROWS_PER_TAB: u8 = 8;

/// Quick tab grid dimension presets (`(cols, rows)`).
pub const DECK_GRID_PRESETS: [(u8, u8); 5] = [(4, 3), (5, 3), (6, 4), (8, 4), (8, 6)];

/// Maximum byte length for a widget or node `active_label` text override.
const MAX_ACTIVE_LABEL_LEN: usize = 64;

/// Resizable pane split axes across Deck Console and Meta-Widget Studio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneSplitAxis {
    DeckLeft,
    DeckRight,
    DeckBottom,
    StudioLeft,
    StudioRight,
    StudioCanvas,
    StudioLua,
    StudioPalette,
}

/// Persisted-in-view resizable split pane dimensions with strict pro-desktop min/max clamps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneLayout {
    pub deck_left_w: f32,
    pub deck_right_w: f32,
    pub deck_bottom_h: f32,
    pub studio_left_w: f32,
    pub studio_right_w: f32,
    pub studio_canvas_h: f32,
    pub studio_lua_h: f32,
    pub studio_palette_h: f32,
}

impl Default for PaneLayout {
    fn default() -> Self {
        Self {
            deck_left_w: 204.0,
            deck_right_w: 356.0,
            deck_bottom_h: 128.0,
            studio_left_w: 224.0,
            studio_right_w: 332.0,
            studio_canvas_h: 224.0,
            studio_lua_h: 184.0,
            studio_palette_h: 176.0,
        }
    }
}

impl PaneLayout {
    /// Current dimension for `axis`.
    #[must_use]
    pub const fn value(&self, axis: PaneSplitAxis) -> f32 {
        match axis {
            PaneSplitAxis::DeckLeft => self.deck_left_w,
            PaneSplitAxis::DeckRight => self.deck_right_w,
            PaneSplitAxis::DeckBottom => self.deck_bottom_h,
            PaneSplitAxis::StudioLeft => self.studio_left_w,
            PaneSplitAxis::StudioRight => self.studio_right_w,
            PaneSplitAxis::StudioCanvas => self.studio_canvas_h,
            PaneSplitAxis::StudioLua => self.studio_lua_h,
            PaneSplitAxis::StudioPalette => self.studio_palette_h,
        }
    }

    /// `(min_px, max_px)` clamp bounds for `axis`.
    #[must_use]
    pub const fn bounds(axis: PaneSplitAxis) -> (f32, f32) {
        match axis {
            PaneSplitAxis::DeckLeft => (160.0, 340.0),
            PaneSplitAxis::DeckRight => (270.0, 520.0),
            PaneSplitAxis::DeckBottom => (84.0, 280.0),
            PaneSplitAxis::StudioLeft => (176.0, 360.0),
            PaneSplitAxis::StudioRight => (264.0, 520.0),
            PaneSplitAxis::StudioCanvas => (136.0, 440.0),
            PaneSplitAxis::StudioLua => (110.0, 380.0),
            PaneSplitAxis::StudioPalette => (124.0, 320.0),
        }
    }

    /// Apply a pointer delta (in pixels, already signed for direction) from `start_val` and clamp.
    pub fn apply_delta(&mut self, axis: PaneSplitAxis, start_val: f32, delta_px: f32) {
        let (min_v, max_v) = Self::bounds(axis);
        let next = (start_val + delta_px).clamp(min_v, max_v);
        match axis {
            PaneSplitAxis::DeckLeft => self.deck_left_w = next,
            PaneSplitAxis::DeckRight => self.deck_right_w = next,
            PaneSplitAxis::DeckBottom => self.deck_bottom_h = next,
            PaneSplitAxis::StudioLeft => self.studio_left_w = next,
            PaneSplitAxis::StudioRight => self.studio_right_w = next,
            PaneSplitAxis::StudioCanvas => self.studio_canvas_h = next,
            PaneSplitAxis::StudioLua => self.studio_lua_h = next,
            PaneSplitAxis::StudioPalette => self.studio_palette_h = next,
        }
    }

    /// Return a viewport-clamped copy of `self` so `left_w + right_w` always leaves at least
    /// `300px` for the center column and vertical splits never exceed `vp_h - chrome - sibling_min_h`.
    #[must_use]
    pub fn clamped_for_viewport(self, vp_w: f32, vp_h: f32) -> Self {
        const MIN_CENTER_W: f32 = 300.0;
        const HORIZ_CHROME_PX: f32 = 28.0; // outer padding + two 6px splitters
        const VERT_CHROME_PX: f32 = 88.0; // header + banner + padding + splitter

        fn clamp_pair(
            left: f32,
            right: f32,
            left_axis: PaneSplitAxis,
            right_axis: PaneSplitAxis,
            avail_side_w: f32,
        ) -> (f32, f32) {
            let (l_min, l_max) = PaneLayout::bounds(left_axis);
            let (r_min, r_max) = PaneLayout::bounds(right_axis);
            let mut l = left.clamp(l_min, l_max);
            let mut r = right.clamp(r_min, r_max);
            let budget = avail_side_w.max(0.0);
            if l + r > budget {
                let total = (l + r).max(1.0);
                let scale = budget / total;
                l = (l * scale).floor().max(0.0);
                r = (budget - l).max(0.0);
            }
            (l, r)
        }

        fn clamp_vertical(
            value: f32,
            axis: PaneSplitAxis,
            body_h: f32,
            sibling_reserve: f32,
            floor_cap: f32,
        ) -> f32 {
            let (min_h, max_h) = PaneLayout::bounds(axis);
            let cap = (body_h - sibling_reserve).max(floor_cap).min(max_h);
            value.clamp(min_h.min(cap), cap)
        }

        let avail_side_w = (vp_w - HORIZ_CHROME_PX - MIN_CENTER_W).max(0.0);
        let (deck_left_w, deck_right_w) = clamp_pair(
            self.deck_left_w,
            self.deck_right_w,
            PaneSplitAxis::DeckLeft,
            PaneSplitAxis::DeckRight,
            avail_side_w,
        );
        let (studio_left_w, studio_right_w) = clamp_pair(
            self.studio_left_w,
            self.studio_right_w,
            PaneSplitAxis::StudioLeft,
            PaneSplitAxis::StudioRight,
            avail_side_w,
        );

        let body_h = (vp_h - VERT_CHROME_PX).max(160.0);
        let deck_bottom_h = clamp_vertical(
            self.deck_bottom_h,
            PaneSplitAxis::DeckBottom,
            body_h,
            180.0,
            60.0,
        );
        // Reserve ~76px for studio toolbar + 120px minimum for Node Tree
        let studio_canvas_h = clamp_vertical(
            self.studio_canvas_h,
            PaneSplitAxis::StudioCanvas,
            body_h,
            196.0,
            80.0,
        );
        // Reserve 160px minimum for Primitive Inspector
        let studio_lua_h = clamp_vertical(
            self.studio_lua_h,
            PaneSplitAxis::StudioLua,
            body_h,
            160.0,
            80.0,
        );
        // Reserve 120px minimum for Library list
        let studio_palette_h = clamp_vertical(
            self.studio_palette_h,
            PaneSplitAxis::StudioPalette,
            body_h,
            120.0,
            80.0,
        );

        Self {
            deck_left_w,
            deck_right_w,
            deck_bottom_h,
            studio_left_w,
            studio_right_w,
            studio_canvas_h,
            studio_lua_h,
            studio_palette_h,
        }
    }
}

/// Active pointer-capture state for dragging a pane splitter bar.
#[derive(Debug, Clone, Copy)]
struct SplitterDragState {
    axis: PaneSplitAxis,
    start_x: f32,
    start_y: f32,
    start_val: f32,
}

/// Active pointer-capture state for resizing a widget directly via its bottom-right grid handle.
#[derive(Debug, Clone)]
struct DeckWidgetResizeState {
    widget_id: String,
    start_col_span: u8,
    start_row_span: u8,
    start_x: f32,
    start_y: f32,
    cell_w: f32,
    cell_h: f32,
    gap: f32,
    max_col_span: u8,
    max_row_span: u8,
}

/// Unified window-wide pointer capture state (splitters, scrollbars, and Deck widget resize handle).
enum PointerDrag {
    Splitter(SplitterDragState),
    Scrollbar(ScrollbarDragState),
    DeckWidgetResize(DeckWidgetResizeState),
}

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

/// Top-level page selected in the navigation bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePage {
    DeckConsole,
    MetaWidgetStudio,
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
    meta_widgets: Option<Vec<MetaWidgetTemplate>>,
}

/// Tracks concurrent background request flags cleanly without overlapping duplicate calls.
#[derive(Debug, Default)]
struct RequestState {
    periodic_poll: bool,
    manual_refresh: bool,
    mutation: bool,
}

/// Interactive text input fields in the "Wi-Fi & WSS Setup (USB)" card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProvisionField {
    Ssid,
    Password,
    WssUrl,
}

impl ProvisionField {
    const fn next(self) -> Self {
        match self {
            Self::Ssid => Self::Password,
            Self::Password => Self::WssUrl,
            Self::WssUrl => Self::Ssid,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Ssid => Self::WssUrl,
            Self::Password => Self::Ssid,
            Self::WssUrl => Self::Password,
        }
    }
}

/// Normalized keyboard action extracted from a GPUI [`KeyDownEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProvisionKeyAction {
    Insert(String),
    Backspace,
    ClearField,
    Paste,
    Tab { reverse: bool },
    Submit,
    Escape,
    Ignore,
}

/// State for the interactive 1-click USB Wi-Fi & WSS provisioning form.
///
/// `wifi_pass` is held strictly inside [`Zeroizing<String>`], redacted in `Debug`, rendered
/// exclusively as bullet dots (`•`), and zeroized & cleared immediately upon clicking Provision.
struct ProvisionFormState {
    wifi_ssid: String,
    wifi_pass: Zeroizing<String>,
    hub_wss_url: String,
    wss_url_custom: bool,
    selected_usb_device_id: Option<String>,
    submitting: bool,
    ssid_focus: FocusHandle,
    pass_focus: FocusHandle,
    wss_url_focus: FocusHandle,
}

impl fmt::Debug for ProvisionFormState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvisionFormState")
            .field("wifi_ssid", &self.wifi_ssid)
            .field("wifi_pass", &"[REDACTED]")
            .field("hub_wss_url", &self.hub_wss_url)
            .field("wss_url_custom", &self.wss_url_custom)
            .field("selected_usb_device_id", &self.selected_usb_device_id)
            .field("submitting", &self.submitting)
            .finish_non_exhaustive()
    }
}

impl ProvisionFormState {
    fn new(cx: &mut Context<ControlConsole>) -> Self {
        Self {
            wifi_ssid: String::new(),
            wifi_pass: Zeroizing::new(String::new()),
            hub_wss_url: String::new(),
            wss_url_custom: false,
            selected_usb_device_id: None,
            submitting: false,
            ssid_focus: cx.focus_handle(),
            pass_focus: cx.focus_handle(),
            wss_url_focus: cx.focus_handle(),
        }
    }

    const fn focus_handle(&self, field: ProvisionField) -> &FocusHandle {
        match field {
            ProvisionField::Ssid => &self.ssid_focus,
            ProvisionField::Password => &self.pass_focus,
            ProvisionField::WssUrl => &self.wss_url_focus,
        }
    }

    fn sync_from_pairing(&mut self, pairing: Option<&HubPairingInfo>) {
        if !self.wss_url_custom {
            self.hub_wss_url = pairing
                .and_then(|p| p.suggested_wss_urls.first())
                .cloned()
                .unwrap_or_default();
        }
    }

    fn reset_wss_url_to_auto(&mut self, pairing: Option<&HubPairingInfo>) {
        self.wss_url_custom = false;
        self.sync_from_pairing(pairing);
    }

    fn clear_password(&mut self) {
        self.wifi_pass.zeroize();
    }
}

/// Root GPUI view entity for the `cyd-deck` native Control Console.
pub struct ControlConsole {
    client: HubClient,
    asset_source: HubIconAssetSource,
    active_page: ActivePage,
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
    pairing_expanded: bool,
    provision: ProvisionFormState,
    active_tab_id: Option<String>,
    selected_widget_id: Option<String>,
    preview_active: bool,
    icon_picker: IconPickerState,
    active_label_focus: FocusHandle,
    pane_layout: PaneLayout,
    pointer_drag: Option<PointerDrag>,
    deck_sidebar_scroll: ScrollHandle,
    deck_inspector_scroll: ScrollHandle,
    deck_devices_scroll: ScrollHandle,
    studio: StudioState,
    studio_edit_gen: u64,
    banner: Option<(BannerTone, String)>,
    in_flight: RequestState,
    _poll_task: Task<()>,
}

impl ControlConsole {
    /// Construct a new [`ControlConsole`] entity and start its non-blocking 2s background poller.
    pub fn new(
        client: HubClient,
        asset_source: HubIconAssetSource,
        cx: &mut Context<Self>,
    ) -> Self {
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
                            view.apply_poll_snapshot(snapshot, started_epoch, false, cx);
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

        let icon_picker = IconPickerState::new(cx);
        let active_label_focus = cx.focus_handle();

        Self {
            client,
            asset_source,
            active_page: ActivePage::DeckConsole,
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
            pairing_expanded: false,
            provision: ProvisionFormState::new(cx),
            active_tab_id: None,
            selected_widget_id: None,
            preview_active: false,
            icon_picker,
            active_label_focus,
            pane_layout: PaneLayout::default(),
            pointer_drag: None,
            deck_sidebar_scroll: ScrollHandle::new(),
            deck_inspector_scroll: ScrollHandle::new(),
            deck_devices_scroll: ScrollHandle::new(),
            studio: StudioState::new(),
            studio_edit_gen: 0,
            banner: Some((BannerTone::Info, initial_banner)),
            in_flight: RequestState::default(),
            _poll_task: poll_task,
        }
    }

    fn apply_poll_snapshot(
        &mut self,
        snapshot: PollSnapshot,
        started_epoch: u64,
        is_manual: bool,
        cx: &mut Context<Self>,
    ) {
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
                if was_disconnected || is_manual {
                    self.asset_source.clear_failed();
                }
                if is_current_epoch {
                    self.active_target.clone_from(&health.active_target);
                }
                self.health = Some(health);

                if is_current_epoch {
                    if let Some(devices) = snapshot.devices {
                        self.devices = devices;
                        reconcile_usb_device_selection(
                            &mut self.provision.selected_usb_device_id,
                            &self.devices,
                        );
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
                    if let Some(templates) = snapshot.meta_widgets {
                        self.studio.sync_library(templates);
                    }
                }
                if let Some(pairing) = snapshot.pairing {
                    self.pairing = Some(pairing);
                    self.provision.sync_from_pairing(self.pairing.as_ref());
                }

                if !self.icon_picker.catalog_loaded && !self.icon_picker.catalog_fetching {
                    self.fetch_icon_catalog(cx);
                }
                self.prefetch_visible_icons(cx);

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

    fn fetch_icon_catalog(&mut self, cx: &mut Context<Self>) {
        if self.icon_picker.catalog_fetching {
            return;
        }
        self.icon_picker.catalog_fetching = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.list_icons(None, None, Some(2500), Some(0)) })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(resp) => {
                        view.icon_picker.apply_catalog(resp.items);
                        view.prefetch_visible_icons(cx);
                    }
                    Err(_) => {
                        view.icon_picker.catalog_fetching = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Queue a non-blocking background batch fetch for any uncached Lucide SVGs referenced by
    /// the active Scene, Studio draft, or visible Icon Picker page, triggering `cx.notify()` as
    /// soon as SVGs arrive so GPUI rasterizes them onto the GPU sprite atlas.
    fn prefetch_visible_icons(&mut self, cx: &mut Context<Self>) {
        if self.status != ConnectionStatus::Connected {
            return;
        }
        let mut wanted = collect_referenced_icon_names(self.scene.as_ref(), &self.studio.draft);
        wanted.extend(self.icon_picker.visible_icon_names());
        let batch = self
            .asset_source
            .take_missing_for_fetch(&wanted, ICON_FETCH_BATCH_SIZE);
        if batch.is_empty() {
            return;
        }
        let source = self.asset_source.clone();
        cx.spawn(async move |this, cx| {
            let added = cx
                .background_executor()
                .spawn(async move { source.fetch_batch_blocking(&batch) })
                .await;
            if added > 0 {
                let _ = this.update(cx, |view, cx| {
                    // Continue fetching remaining visible icons in small non-blocking batches
                    view.prefetch_visible_icons(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // --- Window-Wide Pointer Capture (Splitters, Draggable Scrollbars, Deck Widget Resize) ---

    fn start_splitter_drag(
        &mut self,
        axis: PaneSplitAxis,
        ev: &gpui::MouseDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let vp = window.viewport_size();
        let clamped = self
            .pane_layout
            .clamped_for_viewport(f32::from(vp.width), f32::from(vp.height));
        self.pointer_drag = Some(PointerDrag::Splitter(SplitterDragState {
            axis,
            start_x: f32::from(ev.position.x),
            start_y: f32::from(ev.position.y),
            start_val: clamped.value(axis),
        }));
        cx.notify();
    }

    fn start_scrollbar_drag(&mut self, drag: ScrollbarDragState, cx: &mut Context<Self>) {
        self.pointer_drag = Some(PointerDrag::Scrollbar(drag));
        cx.notify();
    }

    fn start_deck_widget_resize(&mut self, drag: DeckWidgetResizeState, cx: &mut Context<Self>) {
        self.pointer_drag = Some(PointerDrag::DeckWidgetResize(drag));
        cx.notify();
    }

    fn handle_root_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.pointer_drag.is_none() {
            return;
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            self.pointer_drag = None;
            cx.notify();
            return;
        }
        let Some(ref drag) = self.pointer_drag else {
            return;
        };
        let px_x = f32::from(ev.position.x);
        let px_y = f32::from(ev.position.y);

        match drag {
            PointerDrag::Splitter(sp) => {
                let delta = match sp.axis {
                    PaneSplitAxis::DeckLeft | PaneSplitAxis::StudioLeft => px_x - sp.start_x,
                    PaneSplitAxis::DeckRight | PaneSplitAxis::StudioRight => sp.start_x - px_x,
                    PaneSplitAxis::StudioCanvas | PaneSplitAxis::StudioPalette => px_y - sp.start_y,
                    PaneSplitAxis::DeckBottom | PaneSplitAxis::StudioLua => sp.start_y - px_y,
                };
                self.pane_layout.apply_delta(sp.axis, sp.start_val, delta);
                let vp = window.viewport_size();
                self.pane_layout = self
                    .pane_layout
                    .clamped_for_viewport(f32::from(vp.width), f32::from(vp.height));
                cx.notify();
            }
            PointerDrag::Scrollbar(sb) => {
                let max_y = f32::from(sb.handle.max_offset().y).max(0.0);
                let next_y = compute_scroll_offset_from_drag(
                    px_y,
                    sb.track_origin_y,
                    sb.track_h,
                    sb.grab_offset_px,
                    sb.thumb_h_px,
                    max_y,
                );
                let cur_x = sb.handle.offset().x;
                sb.handle.set_offset(Point {
                    x: cur_x,
                    y: px(next_y),
                });
                cx.notify();
            }
            PointerDrag::DeckWidgetResize(rs) => {
                let (target_col_span, target_row_span) = pointer_delta_to_span(
                    rs.start_col_span,
                    rs.start_row_span,
                    px_x - rs.start_x,
                    px_y - rs.start_y,
                    rs.cell_w,
                    rs.cell_h,
                    rs.gap,
                    rs.max_col_span,
                    rs.max_row_span,
                );
                let wid = rs.widget_id.clone();
                if let Some(tab) = self.active_tab_mut()
                    && let Some(cur) = tab.widgets.iter().find(|w| w.id == wid)
                    && (cur.col_span != target_col_span || cur.row_span != target_row_span)
                    && resize_widget_span(tab, &wid, target_col_span, target_row_span).is_ok()
                {
                    self.scene_dirty = true;
                    self.bump_scene_edit_gen();
                    cx.notify();
                }
            }
        }
    }

    fn handle_root_mouse_up(&mut self, _ev: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.pointer_drag.take().is_some() {
            cx.notify();
        }
    }

    fn is_scrollbar_dragging(&self, rail_id: &'static str) -> bool {
        matches!(
            self.pointer_drag,
            Some(PointerDrag::Scrollbar(ref sb)) if sb.rail_id == rail_id
        )
    }

    fn is_splitter_dragging(&self, axis: PaneSplitAxis) -> bool {
        matches!(
            self.pointer_drag,
            Some(PointerDrag::Splitter(ref sp)) if sp.axis == axis
        )
    }

    fn active_tab_mut(&mut self) -> Option<&mut TabDef> {
        let tab_id = self.active_tab_id.clone()?;
        let scene = self.scene.as_mut()?;
        scene.tabs.iter_mut().find(|t| t.id == tab_id)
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
                view.apply_poll_snapshot(snapshot, started_epoch, true, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_preview_active(&mut self, cx: &mut Context<Self>) {
        self.preview_active = !self.preview_active;
        cx.notify();
    }

    fn toggle_pairing_expanded(&mut self, cx: &mut Context<Self>) {
        self.pairing_expanded = !self.pairing_expanded;
        cx.notify();
    }

    // --- Deck Grid Dimensions, Drag-Move, Corner-Resize, & Template Drop ---

    fn deck_resize_tab_grid(&mut self, new_cols: u8, new_rows: u8, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        match resize_tab_grid(tab, new_cols, new_rows) {
            Ok(()) => {
                self.scene_dirty = true;
                self.bump_scene_edit_gen();
                self.set_banner(
                    BannerTone::Info,
                    format!("Tab grid updated to {new_cols}×{new_rows} — click Push Scene"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    fn deck_step_tab_cols(&mut self, delta: i8, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let next_cols = (i16::from(tab.cols) + i16::from(delta)).clamp(
            i16::from(MIN_UI_COLS_PER_TAB),
            i16::from(MAX_UI_COLS_PER_TAB),
        ) as u8;
        let rows = tab.rows;
        self.deck_resize_tab_grid(next_cols, rows, cx);
    }

    fn deck_step_tab_rows(&mut self, delta: i8, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let cols = tab.cols;
        let next_rows = (i16::from(tab.rows) + i16::from(delta)).clamp(
            i16::from(MIN_UI_ROWS_PER_TAB),
            i16::from(MAX_UI_ROWS_PER_TAB),
        ) as u8;
        self.deck_resize_tab_grid(cols, next_rows, cx);
    }

    fn deck_move_widget(
        &mut self,
        widget_id: &str,
        dest_col: u8,
        dest_row: u8,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let prev_pos = tab
            .widgets
            .iter()
            .find(|w| w.id == widget_id)
            .map(|w| (w.col, w.row));
        match move_widget_to_cell(tab, widget_id, dest_col, dest_row) {
            Ok((final_col, final_row)) => {
                self.selected_widget_id = Some(widget_id.to_owned());
                if prev_pos != Some((final_col, final_row)) {
                    self.scene_dirty = true;
                    self.bump_scene_edit_gen();
                    self.set_banner(
                        BannerTone::Info,
                        format!(
                            "Moved `{widget_id}` to ({final_col}, {final_row}) — Push Scene to save"
                        ),
                    );
                }
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    fn deck_resize_selected_span(
        &mut self,
        new_col_span: u8,
        new_row_span: u8,
        cx: &mut Context<Self>,
    ) {
        let Some(wid) = self.selected_widget_id.clone() else {
            return;
        };
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        match resize_widget_span(tab, &wid, new_col_span, new_row_span) {
            Ok(()) => {
                self.scene_dirty = true;
                self.bump_scene_edit_gen();
                self.set_banner(
                    BannerTone::Info,
                    format!(
                        "Resized `{wid}` to {new_col_span}×{new_row_span} — Push Scene to save"
                    ),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    fn deck_step_selected_span(&mut self, dcol: i8, drow: i8, cx: &mut Context<Self>) {
        let Some((cols, rows, cur_col_span, cur_row_span)) = self
            .active_tab()
            .zip(self.selected_widget())
            .map(|(t, w)| (t.cols, t.rows, w.col_span, w.row_span))
        else {
            return;
        };
        let next_col_span =
            (i16::from(cur_col_span) + i16::from(dcol)).clamp(1, i16::from(cols.max(1))) as u8;
        let next_row_span =
            (i16::from(cur_row_span) + i16::from(drow)).clamp(1, i16::from(rows.max(1))) as u8;
        self.deck_resize_selected_span(next_col_span, next_row_span, cx);
    }

    fn deck_drop_template_at_cell(
        &mut self,
        template_id: &str,
        col: u8,
        row: u8,
        cx: &mut Context<Self>,
    ) {
        let Some(tpl) = self
            .studio
            .library
            .iter()
            .find(|t| t.id == template_id)
            .cloned()
        else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_meta_widget_at(scene, &tab_id, &tpl, col, row) {
            Ok(wid) => {
                self.selected_widget_id = Some(wid.clone());
                self.scene_dirty = true;
                self.bump_scene_edit_gen();
                self.prefetch_visible_icons(cx);
                self.set_banner(
                    BannerTone::Success,
                    format!(
                        "Dropped `{}` ({wid}) at ({col}, {row}) — Push Scene to deploy",
                        tpl.name
                    ),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn deck_add_template_auto(&mut self, template_id: &str, cx: &mut Context<Self>) {
        let Some(tpl) = self
            .studio
            .library
            .iter()
            .find(|t| t.id == template_id)
            .cloned()
        else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_meta_widget_into_scene(scene, &tab_id, &tpl) {
            Ok(wid) => {
                self.selected_widget_id = Some(wid.clone());
                self.scene_dirty = true;
                self.bump_scene_edit_gen();
                self.prefetch_visible_icons(cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Added `{}` ({wid}) to tab `{tab_id}`", tpl.name),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    // --- State-Based Icons & Styles Editor + Searchable Lucide Icon Picker ---

    fn set_icon_slot(&mut self, slot: IconSlot, cx: &mut Context<Self>) {
        self.icon_picker.slot = slot;
        cx.notify();
    }

    fn toggle_icon_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.icon_picker.open = !self.icon_picker.open;
        if self.icon_picker.open {
            if !self.icon_picker.catalog_loaded && !self.icon_picker.catalog_fetching {
                self.fetch_icon_catalog(cx);
            }
            self.prefetch_visible_icons(cx);
            window.focus(&self.icon_picker.search_focus, cx);
        }
        cx.notify();
    }

    fn set_icon_picker_category(&mut self, cat: &'static str, cx: &mut Context<Self>) {
        cat.clone_into(&mut self.icon_picker.category);
        self.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
        self.prefetch_visible_icons(cx);
        cx.notify();
    }

    fn icon_picker_show_more(&mut self, cx: &mut Context<Self>) {
        self.icon_picker.visible_limit = self
            .icon_picker
            .visible_limit
            .saturating_add(ICON_PICKER_PAGE_STEP);
        self.prefetch_visible_icons(cx);
        cx.notify();
    }

    fn handle_icon_search_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match classify_provision_key(event) {
            ProvisionKeyAction::Insert(text) => {
                cx.stop_propagation();
                push_bounded_utf8(&mut self.icon_picker.query, &text, 48, true);
                self.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
                self.prefetch_visible_icons(cx);
                cx.notify();
            }
            ProvisionKeyAction::Backspace => {
                cx.stop_propagation();
                self.icon_picker.query.pop();
                self.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
                self.prefetch_visible_icons(cx);
                cx.notify();
            }
            ProvisionKeyAction::ClearField => {
                cx.stop_propagation();
                self.icon_picker.query.clear();
                self.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
                self.prefetch_visible_icons(cx);
                cx.notify();
            }
            ProvisionKeyAction::Paste => {
                cx.stop_propagation();
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(text) = item.text()
                {
                    push_bounded_utf8(&mut self.icon_picker.query, &text, 48, true);
                    self.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
                    self.prefetch_visible_icons(cx);
                    cx.notify();
                }
            }
            ProvisionKeyAction::Escape => {
                cx.stop_propagation();
                window.blur(cx);
                cx.notify();
            }
            ProvisionKeyAction::Tab { .. }
            | ProvisionKeyAction::Submit
            | ProvisionKeyAction::Ignore => {}
        }
    }

    fn handle_active_label_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match classify_provision_key(event) {
            ProvisionKeyAction::Insert(text) => {
                cx.stop_propagation();
                self.mutate_target_active_label(cx, |s| {
                    push_bounded_utf8(s, &text, MAX_ACTIVE_LABEL_LEN, false);
                });
            }
            ProvisionKeyAction::Backspace => {
                cx.stop_propagation();
                self.mutate_target_active_label(cx, |s| {
                    s.pop();
                });
            }
            ProvisionKeyAction::ClearField => {
                cx.stop_propagation();
                self.clear_target_active_label(cx);
            }
            ProvisionKeyAction::Paste => {
                cx.stop_propagation();
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(text) = item.text()
                {
                    self.mutate_target_active_label(cx, |s| {
                        push_bounded_utf8(s, &text, MAX_ACTIVE_LABEL_LEN, false);
                    });
                }
            }
            ProvisionKeyAction::Escape | ProvisionKeyAction::Submit => {
                cx.stop_propagation();
                window.blur(cx);
                cx.notify();
            }
            ProvisionKeyAction::Tab { .. } | ProvisionKeyAction::Ignore => {}
        }
    }

    fn mutate_target_active_label(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut String),
    ) {
        match self.active_page {
            ActivePage::DeckConsole => {
                if let Some(w) = self.selected_widget_mut() {
                    let mut buf = w.active_label.clone().unwrap_or_default();
                    edit(&mut buf);
                    w.active_label = if buf.is_empty() { None } else { Some(buf) };
                    self.scene_dirty = true;
                    self.bump_scene_edit_gen();
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                self.studio_ensure_mutable();
                let idx = self.studio.selected_node_idx;
                if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                    let mut buf = n.active_label.clone().unwrap_or_default();
                    edit(&mut buf);
                    n.active_label = if buf.is_empty() { None } else { Some(buf) };
                    self.mark_studio_dirty();
                    cx.notify();
                }
            }
        }
    }

    fn clear_target_active_label(&mut self, cx: &mut Context<Self>) {
        self.mutate_target_active_label(cx, String::clear);
    }

    fn mutate_target_icon_slot(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Option<IconSpec>),
    ) {
        let slot = self.icon_picker.slot;
        let changed = match self.active_page {
            ActivePage::DeckConsole => {
                if let Some(w) = self.selected_widget_mut() {
                    let target = match slot {
                        IconSlot::Default => &mut w.icon,
                        IconSlot::Active => &mut w.active_icon,
                    };
                    edit(target);
                    self.scene_dirty = true;
                    self.bump_scene_edit_gen();
                    true
                } else {
                    false
                }
            }
            ActivePage::MetaWidgetStudio => {
                self.studio_ensure_mutable();
                let idx = self.studio.selected_node_idx;
                if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                    let target = match slot {
                        IconSlot::Default => &mut n.icon,
                        IconSlot::Active => &mut n.active_icon,
                    };
                    edit(target);
                    self.mark_studio_dirty();
                    true
                } else {
                    false
                }
            }
        };
        if changed {
            self.prefetch_visible_icons(cx);
            cx.notify();
        }
    }

    fn apply_picked_icon_name(&mut self, name: &str, cx: &mut Context<Self>) {
        let owned = name.to_owned();
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(existing) = slot.as_mut() {
                existing.name = owned;
            } else {
                *slot = Some(IconSpec::named(&owned));
            }
        });
    }

    fn clear_target_icon(&mut self, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            *slot = None;
        });
    }

    fn set_target_icon_tint(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(spec) = slot.as_mut() {
                spec.color_rgb = color.map(|c| c & MAX_RGB_COLOR);
            }
        });
    }

    fn step_target_icon_size(&mut self, delta: i16, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(spec) = slot.as_mut() {
                let cur = i32::from(spec.size_px.unwrap_or(ICON_DEFAULT_SIZE_PX));
                let next = (cur + i32::from(delta))
                    .clamp(i32::from(ICON_MIN_SIZE_PX), i32::from(ICON_MAX_SIZE_PX))
                    as u16;
                spec.size_px = Some(next);
            }
        });
    }

    fn set_target_icon_stroke(&mut self, sw_x10: u8, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(spec) = slot.as_mut() {
                spec.stroke_width_x10 = Some(sw_x10);
            }
        });
    }

    fn set_target_active_bg(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        let masked = color.map(|c| c & MAX_RGB_COLOR);
        match self.active_page {
            ActivePage::DeckConsole => {
                if let Some(w) = self.selected_widget_mut() {
                    w.active_bg_rgb = masked;
                    self.scene_dirty = true;
                    self.bump_scene_edit_gen();
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                self.studio_ensure_mutable();
                let idx = self.studio.selected_node_idx;
                if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                    n.active_bg_rgb = masked;
                    self.mark_studio_dirty();
                    cx.notify();
                }
            }
        }
    }

    fn set_target_active_fg(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        let masked = color.map(|c| c & MAX_RGB_COLOR);
        match self.active_page {
            ActivePage::DeckConsole => {
                if let Some(w) = self.selected_widget_mut() {
                    w.active_fg_rgb = masked;
                    self.scene_dirty = true;
                    self.bump_scene_edit_gen();
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                self.studio_ensure_mutable();
                let idx = self.studio.selected_node_idx;
                if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                    n.active_fg_rgb = masked;
                    self.mark_studio_dirty();
                    cx.notify();
                }
            }
        }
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
            self.prefetch_visible_icons(cx);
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

    // --- 1-Click USB Wi-Fi & WSS Provisioning Actions ---

    fn focus_provision_field(
        &mut self,
        field: ProvisionField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handle = self.provision.focus_handle(field).clone();
        window.focus(&handle, cx);
        cx.notify();
    }

    fn apply_provision_text_insert(&mut self, field: ProvisionField, text: &str) -> bool {
        match field {
            ProvisionField::Ssid => push_bounded_utf8(
                &mut self.provision.wifi_ssid,
                text,
                MAX_WIFI_SSID_LEN,
                false,
            ),
            ProvisionField::Password => push_bounded_utf8(
                &mut self.provision.wifi_pass,
                text,
                MAX_WIFI_PASS_LEN,
                false,
            ),
            ProvisionField::WssUrl => {
                let changed = push_bounded_utf8(
                    &mut self.provision.hub_wss_url,
                    text,
                    MAX_HUB_WSS_URL_LEN,
                    true,
                );
                if changed {
                    self.provision.wss_url_custom = true;
                }
                changed
            }
        }
    }

    fn apply_provision_backspace(&mut self, field: ProvisionField) -> bool {
        match field {
            ProvisionField::Ssid => self.provision.wifi_ssid.pop().is_some(),
            ProvisionField::Password => self.provision.wifi_pass.pop().is_some(),
            ProvisionField::WssUrl => {
                let changed = self.provision.hub_wss_url.pop().is_some();
                if changed {
                    self.provision.wss_url_custom = true;
                }
                changed
            }
        }
    }

    fn apply_provision_clear(&mut self, field: ProvisionField) -> bool {
        match field {
            ProvisionField::Ssid => {
                if self.provision.wifi_ssid.is_empty() {
                    false
                } else {
                    self.provision.wifi_ssid.clear();
                    true
                }
            }
            ProvisionField::Password => {
                if self.provision.wifi_pass.is_empty() {
                    false
                } else {
                    self.provision.clear_password();
                    true
                }
            }
            ProvisionField::WssUrl => {
                if self.provision.hub_wss_url.is_empty() {
                    false
                } else {
                    self.provision.hub_wss_url.clear();
                    self.provision.wss_url_custom = true;
                    true
                }
            }
        }
    }

    fn handle_provision_key_down(
        &mut self,
        field: ProvisionField,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match classify_provision_key(event) {
            ProvisionKeyAction::Insert(text) => {
                cx.stop_propagation();
                if self.apply_provision_text_insert(field, &text) {
                    cx.notify();
                }
            }
            ProvisionKeyAction::Backspace => {
                cx.stop_propagation();
                if self.apply_provision_backspace(field) {
                    cx.notify();
                }
            }
            ProvisionKeyAction::ClearField => {
                cx.stop_propagation();
                if self.apply_provision_clear(field) {
                    cx.notify();
                }
            }
            ProvisionKeyAction::Paste => {
                cx.stop_propagation();
                if let Some(pasted) = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .map(Zeroizing::new)
                    && self.apply_provision_text_insert(field, pasted.as_str())
                {
                    cx.notify();
                }
            }
            ProvisionKeyAction::Tab { reverse } => {
                cx.stop_propagation();
                let next_field = if reverse { field.prev() } else { field.next() };
                let handle = self.provision.focus_handle(next_field).clone();
                window.focus(&handle, cx);
                cx.notify();
            }
            ProvisionKeyAction::Submit => {
                cx.stop_propagation();
                self.submit_provision_net(cx);
            }
            ProvisionKeyAction::Escape => {
                cx.stop_propagation();
                window.blur(cx);
                cx.notify();
            }
            ProvisionKeyAction::Ignore => {}
        }
    }

    fn reset_provision_wss_url(&mut self, cx: &mut Context<Self>) {
        self.provision.reset_wss_url_to_auto(self.pairing.as_ref());
        cx.notify();
    }

    fn cycle_provision_usb_device(&mut self, cx: &mut Context<Self>) {
        if cycle_usb_device_selection(&mut self.provision.selected_usb_device_id, &self.devices) {
            cx.notify();
        }
    }

    fn resolved_usb_target_id(&self) -> Option<String> {
        let usb_devices: Vec<&DeviceSnapshot> = self
            .devices
            .iter()
            .filter(|d| d.connected && d.transport == Some(ActiveTransport::Usb))
            .collect();
        if let Some(ref selected) = self.provision.selected_usb_device_id
            && usb_devices.iter().any(|d| d.device_id == *selected)
        {
            return Some(selected.clone());
        }
        usb_devices.first().map(|d| d.device_id.clone())
    }

    fn submit_provision_net(&mut self, cx: &mut Context<Self>) {
        let wss_port = self.pairing.as_ref().and_then(|p| p.wss_port);
        if wss_port.is_none() {
            self.set_banner(
                BannerTone::Error,
                "Hub wss:// listener is not active (start cyd-hub with --wss-bind)",
            );
            cx.notify();
            return;
        }

        let Some(device_id) = self.resolved_usb_target_id() else {
            self.set_banner(
                BannerTone::Error,
                "Connect a deck over USB before pushing Wi-Fi & WSS settings",
            );
            cx.notify();
            return;
        };

        if self.in_flight.mutation || self.provision.submitting {
            return;
        }

        let suggested_urls: &[String] = self
            .pairing
            .as_ref()
            .map_or(&[], |p| p.suggested_wss_urls.as_slice());

        // Zeroize & clear password from form state IMMEDIATELY upon clicking Provision.
        let req = match build_provision_request_and_clear_password(
            &self.provision.wifi_ssid,
            &mut self.provision.wifi_pass,
            &self.provision.hub_wss_url,
            suggested_urls,
        ) {
            Ok(req) => req,
            Err(msg) => {
                self.set_banner(BannerTone::Error, msg);
                cx.notify();
                return;
            }
        };

        self.in_flight.mutation = true;
        self.provision.submitting = true;
        self.set_banner(
            BannerTone::Info,
            format!("Pushing Wi-Fi & WSS config to `{device_id}` over USB..."),
        );
        cx.notify();

        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let result = client.provision_net(&device_id, &req);
                    drop(req);
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                view.provision.submitting = false;
                match res {
                    Ok(resp) if resp.ok => {
                        view.bump_poll_epoch();
                        let active_port = view.pairing.as_ref().and_then(|p| p.wss_port);
                        view.set_banner(
                            BannerTone::Success,
                            format_provision_success_banner(active_port, resp.wifi_ip.as_deref()),
                        );
                    }
                    Ok(resp) => {
                        let msg = resp.err.unwrap_or_else(|| {
                            "Device rejected Wi-Fi & WSS provisioning request".to_owned()
                        });
                        view.set_banner(BannerTone::Error, msg);
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- Page Navigation & Meta-Widget Studio Actions ---

    fn bump_studio_edit_gen(&mut self) {
        self.studio_edit_gen = self.studio_edit_gen.wrapping_add(1);
    }

    fn mark_studio_dirty(&mut self) {
        self.studio.dirty = true;
        self.bump_studio_edit_gen();
    }

    fn set_active_page(&mut self, page: ActivePage, cx: &mut Context<Self>) {
        self.pointer_drag = None;
        self.active_page = page;
        cx.notify();
    }

    fn studio_select_template(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.studio.select_library_template(id) {
            self.bump_studio_edit_gen();
            self.prefetch_visible_icons(cx);
            self.set_banner(
                BannerTone::Info,
                format!("Loaded template `{id}` in Meta-Widget Studio"),
            );
            cx.notify();
        }
    }

    fn studio_select_node(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.studio.draft.nodes.len() {
            self.studio.selected_node_idx = idx;
            self.studio.node_tree_scroll.scroll_to_item(idx);
            cx.notify();
        }
    }

    fn studio_ensure_mutable(&mut self) {
        if let Some(new_id) = self.studio.ensure_editable_user_draft() {
            self.bump_studio_edit_gen();
            self.set_banner(
                BannerTone::Info,
                format!("Cloned read-only template into editable user copy `{new_id}`"),
            );
        }
    }

    fn studio_new_custom(&mut self, cx: &mut Context<Self>) {
        self.studio.create_new_custom();
        self.bump_studio_edit_gen();
        self.set_banner(
            BannerTone::Info,
            format!("Created new custom meta-widget `{}`", self.studio.draft.id),
        );
        cx.notify();
    }

    fn studio_clone_selected(&mut self, cx: &mut Context<Self>) {
        let orig_id = self.studio.draft.id.clone();
        let new_id = self.studio.clone_current_as_user();
        self.bump_studio_edit_gen();
        self.set_banner(
            BannerTone::Info,
            format!("Cloned `{orig_id}` -> editable user template `{new_id}`"),
        );
        cx.notify();
    }

    fn studio_add_primitive(&mut self, kind: CompositeNodeKind, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        match insert_node(
            &mut self.studio.draft.nodes,
            self.studio.selected_node_idx,
            kind,
        ) {
            Ok(new_idx) => {
                self.studio.selected_node_idx = new_idx;
                self.mark_studio_dirty();
                self.studio.node_tree_scroll.scroll_to_item(new_idx);
                self.set_banner(
                    BannerTone::Info,
                    format!(
                        "Added {} node (#{new_idx}) — {}/{} nodes",
                        kind.display_name(),
                        self.studio.draft.nodes.len(),
                        MAX_NODES_PER_COMPOSITE
                    ),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn studio_move_node(&mut self, idx: usize, move_down: bool, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        if let Some(new_idx) = move_node_sibling(&mut self.studio.draft.nodes, idx, move_down) {
            self.studio.selected_node_idx = new_idx;
            self.mark_studio_dirty();
            self.studio.node_tree_scroll.scroll_to_item(new_idx);
            cx.notify();
        }
    }

    fn studio_delete_node(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        match delete_node_subtree(
            &mut self.studio.draft.nodes,
            &mut self.studio.draft.default_actions,
            idx,
        ) {
            Ok(next_sel) => {
                self.studio.selected_node_idx = next_sel;
                self.mark_studio_dirty();
                self.set_banner(
                    BannerTone::Info,
                    format!(
                        "Removed subtree #{idx} — {} nodes remaining",
                        self.studio.draft.nodes.len()
                    ),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn studio_set_span(&mut self, col_span: u8, row_span: u8, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        self.studio.draft.default_col_span = col_span;
        self.studio.draft.default_row_span = row_span;
        self.mark_studio_dirty();
        cx.notify();
    }

    fn studio_apply_name_preset(
        &mut self,
        name: &'static str,
        slug: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.studio_ensure_mutable();
        name.clone_into(&mut self.studio.draft.name);
        if self.studio.selected_template_id.is_none() || is_builtin_id(&self.studio.draft.id) {
            let existing: Vec<String> = self.studio.library.iter().map(|t| t.id.clone()).collect();
            self.studio.draft.id =
                allocate_unique_template_id(slug, &existing, &mut self.studio.next_custom_seq);
        }
        self.mark_studio_dirty();
        cx.notify();
    }

    fn studio_apply_node_label_id(
        &mut self,
        text: Option<String>,
        new_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if idx >= self.studio.draft.nodes.len() {
            return;
        }
        if let Some(t) = text {
            self.studio.draft.nodes[idx].text = if t.is_empty() { None } else { Some(t) };
        }
        if let Some(candidate_id) = new_id {
            let old_id = self.studio.draft.nodes[idx].id.clone();
            if candidate_id.is_empty() {
                if let Some(prev) = old_id {
                    self.studio.draft.default_actions.remove(&prev);
                }
                self.studio.draft.nodes[idx].id = None;
            } else {
                // Ensure unique across sibling nodes in the template.
                let collision = self
                    .studio
                    .draft
                    .nodes
                    .iter()
                    .enumerate()
                    .any(|(i, n)| i != idx && n.id.as_deref() == Some(candidate_id.as_str()));
                let final_id = if collision {
                    crate::studio::next_unique_node_id(&self.studio.draft.nodes, &candidate_id)
                } else {
                    candidate_id
                };
                if let Some(prev) = old_id
                    && prev != final_id
                    && let Some(action) = self.studio.draft.default_actions.remove(&prev)
                {
                    self.studio
                        .draft
                        .default_actions
                        .insert(final_id.clone(), action);
                }
                self.studio.draft.nodes[idx].id = Some(final_id);
            }
        }
        self.mark_studio_dirty();
        cx.notify();
    }

    fn studio_set_node_grow(&mut self, grow: Option<u8>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            set_node_grow(node, grow);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_step_node_grow(&mut self, delta: i8, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            let cur = i16::from(node.grow.unwrap_or(0));
            let next = (cur + i16::from(delta)).clamp(0, i16::from(MAX_NODE_GROW)) as u8;
            set_node_grow(node, Some(next));
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_step_span(&mut self, dcol: i8, drow: i8, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let next_col_span = (i16::from(self.studio.draft.default_col_span) + i16::from(dcol))
            .clamp(1, i16::from(MAX_UI_COLS_PER_TAB)) as u8;
        let next_row_span = (i16::from(self.studio.draft.default_row_span) + i16::from(drow))
            .clamp(1, i16::from(MAX_UI_ROWS_PER_TAB)) as u8;
        self.studio.draft.default_col_span = next_col_span;
        self.studio.draft.default_row_span = next_row_span;
        self.mark_studio_dirty();
        cx.notify();
    }

    fn studio_drop_palette_at(
        &mut self,
        target_idx: usize,
        kind: CompositeNodeKind,
        mode: TreeDropMode,
        cx: &mut Context<Self>,
    ) {
        self.studio_ensure_mutable();
        match insert_node_at(&mut self.studio.draft.nodes, target_idx, kind, mode) {
            Ok(new_idx) => {
                self.studio.selected_node_idx = new_idx;
                self.mark_studio_dirty();
                self.studio.node_tree_scroll.scroll_to_item(new_idx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Dropped {} primitive at #{new_idx}", kind.display_name()),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn studio_drop_node_at(
        &mut self,
        src_idx: usize,
        target_idx: usize,
        mode: TreeDropMode,
        cx: &mut Context<Self>,
    ) {
        self.studio_ensure_mutable();
        match reparent_or_reorder_node(&mut self.studio.draft.nodes, src_idx, target_idx, mode) {
            Ok(new_idx) => {
                self.studio.selected_node_idx = new_idx;
                self.mark_studio_dirty();
                self.studio.node_tree_scroll.scroll_to_item(new_idx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Moved node #{src_idx} -> #{new_idx}"),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn studio_step_node_w_px(&mut self, delta: i16, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            step_node_w_px(node, delta);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_step_node_h_px(&mut self, delta: i16, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            step_node_h_px(node, delta);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_step_node_gap_px(&mut self, delta: i16, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            step_node_gap_px(node, delta);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_step_node_pad_px(&mut self, delta: i16, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            step_node_pad_px(node, delta);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_font_size(&mut self, fs: u8, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            node.font_size = Some(fs);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_toggle_node_vertical(&mut self, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            let next = !node.vertical.unwrap_or(false);
            node.vertical = Some(next);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_step_node_value(&mut self, delta_pct: i32, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx)
            && step_node_value(node, delta_pct)
        {
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_gap(&mut self, gap: Option<u16>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            set_node_gap(node, gap);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_pad(&mut self, pad: Option<u16>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            set_node_pad(node, pad);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_w_px(&mut self, w: Option<u16>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            set_node_w_px(node, w);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_h_px(&mut self, h: Option<u16>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            set_node_h_px(node, h);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_bg(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            node.bg_rgb = color.map(|c| c & MAX_RGB_COLOR);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_set_node_fg(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            node.fg_rgb = color.map(|c| c & MAX_RGB_COLOR);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    fn studio_bind_action_preset(&mut self, preset: ActionPreset, cx: &mut Context<Self>) {
        self.studio_ensure_mutable();
        let idx = self.studio.selected_node_idx;
        if idx >= self.studio.draft.nodes.len() {
            return;
        }
        match preset.to_action_json() {
            Some(action_json) => {
                if let Some(node_id) = ensure_node_id(&mut self.studio.draft.nodes, idx) {
                    self.studio
                        .draft
                        .default_actions
                        .insert(node_id.clone(), action_json);
                    self.mark_studio_dirty();
                    self.set_banner(
                        BannerTone::Info,
                        format!("Bound `{}` to node `{node_id}`", preset.label()),
                    );
                }
            }
            None => {
                if let Some(node_id) = self.studio.draft.nodes[idx].id.clone() {
                    self.studio.draft.default_actions.remove(&node_id);
                    self.mark_studio_dirty();
                    self.set_banner(
                        BannerTone::Info,
                        format!("Cleared action binding for `{node_id}`"),
                    );
                }
            }
        }
        cx.notify();
    }

    fn studio_save_meta_widget(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.studio_ensure_mutable();
        let pushed_gen = self.studio_edit_gen;
        let mut tpl = self.studio.draft.clone();
        tpl.source = MetaWidgetSource::User;
        tpl.lua_code = Some(generate_lua_preview(&tpl));
        let save_id = tpl.id.clone();

        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let saved = client.put_meta_widget(&save_id, &tpl)?;
                    let refreshed = client.list_meta_widgets().ok().map(|r| r.templates);
                    Ok::<_, HubClientError>((saved.template, refreshed))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok((saved, maybe_list)) => {
                        view.bump_poll_epoch();
                        if let Some(list) = maybe_list {
                            view.studio.library = list;
                        } else if let Some(slot) =
                            view.studio.library.iter_mut().find(|t| t.id == saved.id)
                        {
                            *slot = saved.clone();
                        } else {
                            view.studio.library.push(saved.clone());
                        }
                        if view.studio_edit_gen == pushed_gen {
                            view.studio.selected_template_id = Some(saved.id.clone());
                            view.studio.draft = saved.clone();
                            view.studio.dirty = false;
                            view.studio.clamp_selected_node();
                            view.set_banner(
                                BannerTone::Success,
                                format!("Saved user meta-widget `{}` to cyd-hub", saved.id),
                            );
                        } else {
                            view.set_banner(
                                BannerTone::Info,
                                format!(
                                    "Saved `{}` to cyd-hub; newer local Studio edits remain unsaved",
                                    saved.id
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

    fn studio_delete_meta_widget(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.mutation || !self.studio.can_delete_selected() {
            return;
        }
        let Some(del_id) = self.studio.selected_template_id.clone() else {
            return;
        };
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let resp = client.delete_meta_widget(&del_id)?;
                    let refreshed = client.list_meta_widgets().ok().map(|r| r.templates);
                    Ok::<_, HubClientError>((resp, refreshed))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok((resp, maybe_list)) => {
                        view.bump_poll_epoch();
                        if let Some(list) = maybe_list {
                            view.studio.library = list;
                        } else {
                            view.studio.library.retain(|t| t.id != resp.id);
                        }
                        if let Some(first) = view.studio.library.first().cloned() {
                            view.studio.selected_template_id = Some(first.id.clone());
                            view.studio.draft = first;
                            view.studio.selected_node_idx = 0;
                            view.studio.dirty = false;
                            view.bump_studio_edit_gen();
                        } else {
                            view.studio.create_new_custom();
                            view.bump_studio_edit_gen();
                        }
                        view.set_banner(
                            BannerTone::Success,
                            format!("Deleted user meta-widget `{}`", resp.id),
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn studio_add_to_active_deck(&mut self, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            self.set_banner(
                BannerTone::Error,
                "No active scene loaded from cyd-hub yet — wait for connection",
            );
            cx.notify();
            return;
        };
        let tpl = self.studio.draft.clone();
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_meta_widget_into_scene(scene, &tab_id, &tpl) {
            Ok(widget_id) => {
                self.scene_dirty = true;
                self.bump_scene_edit_gen();
                self.selected_widget_id = Some(widget_id.clone());
                self.active_page = ActivePage::DeckConsole;
                self.set_banner(
                    BannerTone::Success,
                    format!(
                        "Added `{}` ({widget_id}) to tab `{tab_id}` — click Push Scene to deploy!",
                        tpl.name
                    ),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn edit_selected_composite_in_studio(&mut self, cx: &mut Context<Self>) {
        let Some(widget) = self.selected_widget().cloned() else {
            return;
        };
        if widget.kind != WidgetKind::Composite {
            return;
        }
        if let Some(ref tid) = widget.template_id
            && self.studio.select_library_template(tid)
        {
            self.pointer_drag = None;
            self.bump_studio_edit_gen();
            self.active_page = ActivePage::MetaWidgetStudio;
            self.prefetch_visible_icons(cx);
            self.set_banner(
                BannerTone::Info,
                format!("Opened template `{tid}` in Meta-Widget Studio"),
            );
            cx.notify();
            return;
        }
        let existing: Vec<String> = self.studio.library.iter().map(|t| t.id.clone()).collect();
        let id =
            allocate_unique_template_id(&widget.id, &existing, &mut self.studio.next_custom_seq);
        self.studio.selected_template_id = None;
        self.studio.draft = MetaWidgetTemplate {
            id,
            name: widget.label,
            description: "Imported from active deck scene".to_owned(),
            default_col_span: widget.col_span,
            default_row_span: widget.row_span,
            bg_rgb: widget.bg_rgb,
            fg_rgb: widget.fg_rgb,
            nodes: widget.nodes,
            default_actions: std::collections::BTreeMap::new(),
            source: MetaWidgetSource::User,
            lua_code: None,
        };
        self.studio.selected_node_idx = 0;
        self.pointer_drag = None;
        self.mark_studio_dirty();
        self.active_page = ActivePage::MetaWidgetStudio;
        self.prefetch_visible_icons(cx);
        cx.notify();
    }

    // --- Shared Pro-Desktop UI Chrome, Splitters, State & Lucide Icon Picker ---

    fn render_splitter_bar(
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
                rgba(0x38bd_f830)
            } else {
                rgba(0x0000_0000)
            })
            .hover(|s| s.bg(rgba(0x38bd_f822)))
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
                .child(div().w(px(2.0)).h(px(32.0)).rounded_full().bg(if dragging {
                    rgb(ACCENT)
                } else {
                    rgb(BORDER_STRONG)
                }))
        } else {
            base.h(px(6.0))
                .w_full()
                .child(div().h(px(2.0)).w(px(36.0)).rounded_full().bg(if dragging {
                    rgb(ACCENT)
                } else {
                    rgb(BORDER_STRONG)
                }))
        }
    }

    fn render_preview_active_pill(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let active = self.preview_active;
        div()
            .id(id)
            .px_2()
            .py_0p5()
            .rounded_full()
            .border_1()
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(if active {
                rgba(0xf59e_0b2c)
            } else {
                rgb(BG_CARD)
            })
            .border_color(if active { rgb(WARN) } else { rgb(BORDER) })
            .text_color(if active { rgb(WARN) } else { rgb(TEXT_MUTED) })
            .hover(|s| s.border_color(rgb(WARN)).text_color(rgb(TEXT_PRIMARY)))
            .on_click(cx.listener(|view, _, _, cx| {
                view.toggle_preview_active(cx);
            }))
            .child(div().size(px(6.0)).rounded_full().bg(if active {
                rgb(WARN)
            } else {
                rgb(TEXT_DIM)
            }))
            .child(if active {
                "Preview: Active"
            } else {
                "Preview Active"
            })
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn render_state_and_icon_editor(
        &self,
        id_prefix: &'static str,
        default_icon: Option<&IconSpec>,
        active_icon: Option<&IconSpec>,
        active_label: Option<&str>,
        active_surface_rgb: Option<u32>,
        active_text_rgb: Option<u32>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let slot = self.icon_picker.slot;
        let current_icon = match slot {
            IconSlot::Default => default_icon,
            IconSlot::Active => active_icon,
        };
        let label_focused = self.active_label_focus.is_focused(window);
        let active_label_text = active_label.unwrap_or("");

        let current_size = current_icon
            .and_then(|s| s.size_px)
            .unwrap_or(ICON_DEFAULT_SIZE_PX);
        let current_stroke = current_icon
            .and_then(|s| s.stroke_width_x10)
            .unwrap_or(ICON_DEFAULT_STROKE_X10);
        let current_tint = current_icon.and_then(|s| s.color_rgb);

        let tint_swatches: Vec<_> = ICON_TINT_SWATCHES
            .iter()
            .enumerate()
            .map(|(i, &(_name, color))| {
                let is_sel = current_tint == Some(color);
                div()
                    .id((id_prefix, 100usize + i))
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
                    .on_click(cx.listener(move |view, _, _, cx| {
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
                    .text_size(px(10.0))
                    .bg(if is_sel {
                        rgb(ACCENT_STRONG)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if is_sel { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if is_sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_target_icon_stroke(sw_x10, cx);
                    }))
                    .child(label)
            })
            .collect();

        let active_surface_swatches: Vec<_> = STUDIO_BG_SWATCHES
            .iter()
            .enumerate()
            .map(|(i, &(_, color))| {
                let is_sel = active_surface_rgb == Some(color);
                div()
                    .id((id_prefix, 300usize + i))
                    .size(px(16.0))
                    .rounded_sm()
                    .bg(rgb(color))
                    .border_1()
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_STRONG)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_target_active_bg(Some(color), cx);
                    }))
            })
            .collect();

        let active_text_swatches: Vec<_> = STUDIO_FG_SWATCHES
            .iter()
            .enumerate()
            .map(|(i, &(_, color))| {
                let is_sel = active_text_rgb == Some(color);
                div()
                    .id((id_prefix, 400usize + i))
                    .size(px(16.0))
                    .rounded_sm()
                    .bg(rgb(color))
                    .border_1()
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_STRONG)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.set_target_active_fg(Some(color), cx);
                    }))
            })
            .collect();

        div()
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SUBTLE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_1p5()
            // Top bar: Icon & State Styling + Default/Active Slot Toggle
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Lucide Icon & Active State"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id((id_prefix, 10usize))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if slot == IconSlot::Default {
                                        rgb(ACCENT_STRONG)
                                    } else {
                                        rgb(BG_CARD)
                                    })
                                    .border_color(if slot == IconSlot::Default {
                                        rgb(ACCENT)
                                    } else {
                                        rgb(BORDER)
                                    })
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_icon_slot(IconSlot::Default, cx);
                                    }))
                                    .child(IconSlot::Default.label()),
                            )
                            .child(
                                div()
                                    .id((id_prefix, 11usize))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if slot == IconSlot::Active {
                                        rgba(0xf59e_0b30)
                                    } else {
                                        rgb(BG_CARD)
                                    })
                                    .border_color(if slot == IconSlot::Active {
                                        rgb(WARN)
                                    } else {
                                        rgb(BORDER)
                                    })
                                    .text_color(if slot == IconSlot::Active {
                                        rgb(WARN)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    })
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_icon_slot(IconSlot::Active, cx);
                                    }))
                                    .child(IconSlot::Active.label()),
                            ),
                    ),
            )
            // Current Icon Preview Row + Pick / Clear buttons
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .p_1p5()
                    .rounded_md()
                    .bg(rgb(BG_CARD))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.0))
                            .child(if let Some(spec) = current_icon {
                                let thumb_spec = IconSpec {
                                    name: spec.name.clone(),
                                    color_rgb: spec.color_rgb,
                                    size_px: Some(18),
                                    stroke_width_x10: spec.stroke_width_x10,
                                };
                                div()
                                    .size(px(24.0))
                                    .flex_shrink_0()
                                    .overflow_hidden()
                                    .rounded_sm()
                                    .bg(rgb(BG_SUBTLE))
                                    .border_1()
                                    .border_color(rgb(BORDER))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(render_lucide_icon(
                                        &thumb_spec,
                                        18.0,
                                        1.0,
                                        TEXT_PRIMARY,
                                        &self.asset_source,
                                    ))
                                    .into_any_element()
                            } else {
                                div()
                                    .size(px(24.0))
                                    .rounded_sm()
                                    .bg(rgb(BG_SUBTLE))
                                    .border_1()
                                    .border_color(rgb(BORDER))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(9.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("—")
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if current_icon.is_some() {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_DIM)
                                    })
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(current_icon.map_or_else(
                                        || format!("No {} icon", slot.label().to_lowercase()),
                                        |s| format!("lucide:{}", s.name),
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
                                div()
                                    .id((id_prefix, 12usize))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .cursor_pointer()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if self.icon_picker.open {
                                        rgb(ACCENT_STRONG)
                                    } else {
                                        rgb(BG_SUBTLE)
                                    })
                                    .border_color(rgb(ACCENT))
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.toggle_icon_picker(window, cx);
                                    }))
                                    .child(if self.icon_picker.open {
                                        "Hide Picker"
                                    } else {
                                        "Pick Icon"
                                    }),
                            )
                            .when(current_icon.is_some(), |el| {
                                el.child(
                                    div()
                                        .id((id_prefix, 13usize))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(rgb(DANGER))
                                        .bg(rgba(0xef44_441a))
                                        .cursor_pointer()
                                        .text_size(px(10.0))
                                        .text_color(rgb(DANGER))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.clear_target_icon(cx);
                                        }))
                                        .child("Clear"),
                                )
                            }),
                    ),
            )
            // Icon size, stroke & tint controls when an icon is assigned
            .when(current_icon.is_some(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_DIM))
                                        .child("Size:"),
                                )
                                .child(mini_step_btn((id_prefix, 20usize), "-4").on_click(
                                    cx.listener(|v, _, _, cx| v.step_target_icon_size(-4, cx)),
                                ))
                                .child(mini_step_btn((id_prefix, 21usize), "-2").on_click(
                                    cx.listener(|v, _, _, cx| v.step_target_icon_size(-2, cx)),
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(ACCENT))
                                        .child(format!("{current_size}px")),
                                )
                                .child(mini_step_btn((id_prefix, 22usize), "+2").on_click(
                                    cx.listener(|v, _, _, cx| v.step_target_icon_size(2, cx)),
                                ))
                                .child(mini_step_btn((id_prefix, 23usize), "+4").on_click(
                                    cx.listener(|v, _, _, cx| v.step_target_icon_size(4, cx)),
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_DIM))
                                        .child("Stroke:"),
                                )
                                .children(stroke_pills),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .flex_wrap()
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_DIM))
                                .child("Tint:"),
                        )
                        .children(tint_swatches)
                        .child(
                            div()
                                .id((id_prefix, 24usize))
                                .px_1()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .border_color(rgb(BORDER))
                                .bg(rgb(BG_CARD))
                                .cursor_pointer()
                                .text_size(px(9.5))
                                .text_color(rgb(TEXT_DIM))
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.set_target_icon_tint(None, cx);
                                }))
                                .child("Auto"),
                        ),
                )
            })
            // Searchable Lucide Icon Picker (inline expandable grid)
            .when(self.icon_picker.open, |el| {
                el.child(self.render_icon_picker_panel(id_prefix, window, cx))
            })
            // Active-state overrides (active_label, active_bg_rgb, active_fg_rgb)
            .when(slot == IconSlot::Active, |el| {
                el.child(
                    div()
                        .pt_1()
                        .border_t_1()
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
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_DIM))
                                        .child("Active Label Override:"),
                                )
                                .when(!active_label_text.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .id((id_prefix, 30usize))
                                            .px_1()
                                            .rounded_sm()
                                            .bg(rgb(BG_CARD))
                                            .border_1()
                                            .border_color(rgb(BORDER))
                                            .cursor_pointer()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_DIM))
                                            .on_click(cx.listener(|v, _, _, cx| {
                                                v.clear_target_active_label(cx);
                                            }))
                                            .child("Clear"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id((id_prefix, 31usize))
                                .track_focus(&self.active_label_focus)
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(BG_CARD))
                                .border_1()
                                .border_color(if label_focused {
                                    rgb(ACCENT)
                                } else {
                                    rgb(BORDER)
                                })
                                .cursor_text()
                                .text_xs()
                                .text_color(if active_label_text.is_empty() {
                                    rgb(TEXT_DIM)
                                } else {
                                    rgb(TEXT_PRIMARY)
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|view, _, window, cx| {
                                        window.focus(&view.active_label_focus, cx);
                                        cx.notify();
                                    }),
                                )
                                .on_key_down(cx.listener(|view, ev, window, cx| {
                                    view.handle_active_label_key_down(ev, window, cx);
                                }))
                                .child(if active_label_text.is_empty() {
                                    if label_focused {
                                        "|".to_owned()
                                    } else {
                                        "Click to type active_label (e.g. Muted / Live)".to_owned()
                                    }
                                } else if label_focused {
                                    format!("{active_label_text}|")
                                } else {
                                    active_label_text.to_owned()
                                }),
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
                                        .flex_wrap()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_DIM))
                                                .child("Act BG:"),
                                        )
                                        .children(active_surface_swatches),
                                )
                                .child(
                                    div()
                                        .id((id_prefix, 32usize))
                                        .px_1()
                                        .rounded_sm()
                                        .bg(rgb(BG_CARD))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .cursor_pointer()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_DIM))
                                        .on_click(cx.listener(|v, _, _, cx| {
                                            v.set_target_active_bg(None, cx);
                                        }))
                                        .child("Clr"),
                                ),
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
                                        .flex_wrap()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_DIM))
                                                .child("Act FG:"),
                                        )
                                        .children(active_text_swatches),
                                )
                                .child(
                                    div()
                                        .id((id_prefix, 33usize))
                                        .px_1()
                                        .rounded_sm()
                                        .bg(rgb(BG_CARD))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .cursor_pointer()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_DIM))
                                        .on_click(cx.listener(|v, _, _, cx| {
                                            v.set_target_active_fg(None, cx);
                                        }))
                                        .child("Clr"),
                                ),
                        ),
                )
            })
    }

    #[allow(clippy::too_many_lines)]
    fn render_icon_picker_panel(
        &self,
        id_prefix: &'static str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let search_focused = self.icon_picker.search_focus.is_focused(window);
        let filtered = self.icon_picker.filtered_items();
        let total_matches = filtered.len();
        let shown = total_matches.min(self.icon_picker.visible_limit);

        let category_chips: Vec<_> = ICON_PICKER_CATEGORIES
            .iter()
            .enumerate()
            .map(|(i, &cat)| {
                let active = self.icon_picker.category.eq_ignore_ascii_case(cat);
                div()
                    .id((id_prefix, 500usize + i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(9.5))
                    .bg(if active {
                        rgb(ACCENT_STRONG)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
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
                    .id((id_prefix, 1000usize + i))
                    .w(px(58.0))
                    .h(px(48.0))
                    .p_1()
                    .rounded_md()
                    .bg(rgb(BG_CARD))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_0p5()
                    .hover(|s| s.border_color(rgb(ACCENT)).bg(rgb(0x18_25_3d)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.apply_picked_icon_name(&name, cx);
                    }))
                    .child(render_lucide_icon(
                        &spec,
                        20.0,
                        1.0,
                        TEXT_PRIMARY,
                        &self.asset_source,
                    ))
                    .child(
                        div()
                            .text_size(px(8.5))
                            .text_color(rgb(TEXT_MUTED))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(short_lbl),
                    )
            })
            .collect();

        let query_display = if self.icon_picker.query.is_empty() {
            if search_focused {
                "|".to_owned()
            } else {
                format!(
                    "Search {} Lucide icons by name or tag...",
                    self.icon_picker.catalog.len()
                )
            }
        } else if search_focused {
            format!("{}|", self.icon_picker.query)
        } else {
            self.icon_picker.query.clone()
        };

        div()
            .p_1p5()
            .rounded_md()
            .bg(rgb(BG_APP))
            .border_1()
            .border_color(rgb(BORDER_STRONG))
            .flex()
            .flex_col()
            .gap_1p5()
            // Search input + match counter
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id((id_prefix, 40usize))
                            .track_focus(&self.icon_picker.search_focus)
                            .flex_1()
                            .min_w(px(0.0))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(BG_CARD))
                            .border_1()
                            .border_color(if search_focused {
                                rgb(ACCENT)
                            } else {
                                rgb(BORDER)
                            })
                            .cursor_text()
                            .text_xs()
                            .text_color(if self.icon_picker.query.is_empty() {
                                rgb(TEXT_DIM)
                            } else {
                                rgb(TEXT_PRIMARY)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _, window, cx| {
                                    window.focus(&view.icon_picker.search_focus, cx);
                                    cx.notify();
                                }),
                            )
                            .on_key_down(cx.listener(|view, ev, window, cx| {
                                view.handle_icon_search_key_down(ev, window, cx);
                            }))
                            .child(query_display),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(format!(
                                "{shown}/{total_matches} ({} gpu)",
                                self.asset_source.cached_count()
                            )),
                    ),
            )
            // Category filter chips
            .child(div().flex().flex_wrap().gap_1().children(category_chips))
            // Scrollable GPU SVG tile grid + draggable scrollbar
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
                                        .rounded_md()
                                        .bg(rgb(BG_CARD))
                                        .border_1()
                                        .border_color(rgb(ACCENT))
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

    // --- Slim 38px High-Density Pro Chrome Header ---

    #[allow(clippy::too_many_lines)]
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .child(div().size(px(6.0)).rounded_full().bg(rgb(dot_color)))
                    .child(target.target_id.clone())
            })
            .collect();

        div()
            .h(px(38.0))
            .flex_shrink_0()
            .px_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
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
                    .child(
                        div()
                            .h(px(24.0))
                            .px_2()
                            .rounded_md()
                            .bg(rgb(ACCENT_STRONG))
                            .border_1()
                            .border_color(rgb(ACCENT))
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("CYD")
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(rgba(0xeef2_f7aa))
                                    .child(rev_badge),
                            ),
                    )
                    // Navigation Switcher
                    .child(
                        div()
                            .p_0p5()
                            .rounded_md()
                            .bg(rgb(BG_SUBTLE))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .flex()
                            .items_center()
                            .gap_1()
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
                                        rgb(ACCENT_STRONG)
                                    } else {
                                        rgb(BG_SUBTLE)
                                    })
                                    .text_color(if is_console {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_MUTED)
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
                                        rgb(ACCENT_STRONG)
                                    } else {
                                        rgb(BG_SUBTLE)
                                    })
                                    .text_color(if is_studio {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    })
                                    .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_active_page(ActivePage::MetaWidgetStudio, cx);
                                    }))
                                    .child("Studio")
                                    .child(
                                        div()
                                            .px_1()
                                            .rounded_full()
                                            .bg(rgba(0x070b_1166))
                                            .text_size(px(9.5))
                                            .text_color(if self.studio.dirty {
                                                rgb(WARN)
                                            } else {
                                                rgb(ACCENT)
                                            })
                                            .child(studio_badge),
                                    ),
                            ),
                    )
                    // Inline Active Targets bar on Deck Console
                    .when(is_console, |el| {
                        el.child(div().w(px(1.0)).h(px(18.0)).bg(rgb(BORDER)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_DIM))
                                            .child("TARGET"),
                                    )
                                    .children(if target_chips.is_empty() {
                                        vec![
                                            div()
                                                .id("no-targets-placeholder")
                                                .text_size(px(10.5))
                                                .text_color(rgb(TEXT_DIM))
                                                .child("none")
                                                .into_any_element(),
                                        ]
                                    } else {
                                        target_chips
                                            .into_iter()
                                            .map(IntoElement::into_any_element)
                                            .collect()
                                    }),
                            )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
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
                        action_button("btn-ping-toast", "Ping", true).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.send_ping_toast(cx);
                            },
                        )),
                    )
                    .child(
                        action_button("btn-refresh", "Refresh", false).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.trigger_refresh(cx);
                            },
                        )),
                    ),
            )
    }

    // --- Deck Console Left Sidebar (Tab Grid Controls + Draggable Meta-Widget Library) ---

    #[allow(clippy::too_many_lines)]
    fn render_deck_left_sidebar(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_tab = self.active_tab();
        let (cols, rows) = active_tab.map_or((5, 4), |t| (t.cols, t.rows));

        let grid_presets: Vec<_> = DECK_GRID_PRESETS
            .iter()
            .enumerate()
            .map(|(i, &(gc, gr))| {
                let active = cols == gc && rows == gr;
                div()
                    .id(("deck-grid-preset", i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(if active {
                        rgb(ACCENT_STRONG)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.deck_resize_tab_grid(gc, gr, cx);
                    }))
                    .child(format!("{gc}×{gr}"))
            })
            .collect();

        let library_cards: Vec<_> = self
            .studio
            .library
            .iter()
            .enumerate()
            .map(|(idx, tpl)| {
                let tpl_id = tpl.id.clone();
                let tpl_id_click = tpl.id.clone();
                let tpl_name = tpl.name.clone();
                let cs = tpl.default_col_span;
                let rs = tpl.default_row_span;
                let src_color = match tpl.source {
                    MetaWidgetSource::Builtin => ACCENT,
                    MetaWidgetSource::Lua => PURPLE,
                    MetaWidgetSource::User => SUCCESS,
                };

                div()
                    .id(("deck-sidebar-tpl", idx))
                    .w_full()
                    .p_1p5()
                    .rounded_md()
                    .bg(rgb(BG_CARD))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .cursor_grab()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .hover(|s| s.border_color(rgb(ACCENT)).bg(rgb(0x18_25_3d)))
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
                                accent_rgb: SUCCESS,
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
                                div()
                                    .id(("deck-sidebar-tpl-add", idx))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(BG_SUBTLE))
                                    .border_1()
                                    .border_color(rgb(BORDER))
                                    .cursor_pointer()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(ACCENT))
                                    .hover(|s| s.border_color(rgb(ACCENT)))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        cx.stop_propagation();
                                        view.deck_add_template_auto(&tpl_id_click, cx);
                                    }))
                                    .child("+"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(
                                div()
                                    .text_color(rgb(src_color))
                                    .child(tpl.source.badge_label()),
                            )
                            .child(format!("{cs}×{rs} · {}n", tpl.nodes.len())),
                    )
            })
            .collect();

        div()
            .w(px(layout.deck_left_w))
            .flex_shrink_0()
            .h_full()
            .min_h(px(0.0))
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .overflow_hidden()
            // Tab Grid Dimension Steppers & Presets
            .child(
                div()
                    .flex_shrink_0()
                    .p_1p5()
                    .rounded_md()
                    .bg(rgb(BG_SUBTLE))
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
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Tab Grid"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(ACCENT))
                                    .child(format!("{cols}×{rows}")),
                            ),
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
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_DIM))
                                            .child("Cols"),
                                    )
                                    .child(mini_step_btn("grid-col-dec", "-").on_click(
                                        cx.listener(|v, _, _, cx| v.deck_step_tab_cols(-1, cx)),
                                    ))
                                    .child(
                                        div()
                                            .w(px(18.0))
                                            .flex()
                                            .justify_center()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(cols.to_string()),
                                    )
                                    .child(mini_step_btn("grid-col-inc", "+").on_click(
                                        cx.listener(|v, _, _, cx| v.deck_step_tab_cols(1, cx)),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_DIM))
                                            .child("Rows"),
                                    )
                                    .child(mini_step_btn("grid-row-dec", "-").on_click(
                                        cx.listener(|v, _, _, cx| v.deck_step_tab_rows(-1, cx)),
                                    ))
                                    .child(
                                        div()
                                            .w(px(16.0))
                                            .flex()
                                            .justify_center()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(rows.to_string()),
                                    )
                                    .child(mini_step_btn("grid-row-inc", "+").on_click(
                                        cx.listener(|v, _, _, cx| v.deck_step_tab_rows(1, cx)),
                                    )),
                            ),
                    )
                    .child(div().flex().flex_wrap().gap_1().children(grid_presets)),
            )
            // Draggable Meta-Widget Library Header
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(format!("Meta-Widgets ({})", self.studio.library.len())),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_DIM))
                            .child("drag -> grid"),
                    ),
            )
            // Scrollable Draggable Library List + Interactive Scrollbar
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
                            .gap_1()
                            .pb_2()
                            .children(if library_cards.is_empty() {
                                vec![
                                    div()
                                        .id("deck-lib-empty")
                                        .p_2()
                                        .rounded_md()
                                        .bg(rgb(BG_CARD))
                                        .text_xs()
                                        .text_color(rgb(TEXT_DIM))
                                        .child("No meta-widgets loaded")
                                        .into_any_element(),
                                ]
                            } else {
                                library_cards
                                    .into_iter()
                                    .map(IntoElement::into_any_element)
                                    .collect()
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

    #[allow(clippy::too_many_lines)]
    fn render_deck_preview(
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
                .p_2()
                .rounded_lg()
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(BORDER))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(TEXT_MUTED))
                        .child("Waiting for SceneDocument from cyd-hub..."),
                );
        };

        let active_tab = self.active_tab();
        let active_tab_id = active_tab.map(|t| t.id.as_str());
        let is_dragging = cx.has_active_drag();

        // Compute responsive 1024:600 canvas size filling center pane cleanly without overflowing
        let vp = window.viewport_size();
        let avail_w =
            (f32::from(vp.width) - layout.deck_left_w - layout.deck_right_w - 46.0).max(160.0);
        let avail_h = (f32::from(vp.height) - layout.deck_bottom_h - 138.0).max(120.0);
        let aspect = DECK_CANVAS_W / DECK_CANVAS_H;
        let (canvas_w, canvas_h) = if avail_w / avail_h > aspect {
            let h = avail_h.min(620.0);
            (h * aspect, h)
        } else {
            let w = avail_w.min(1060.0);
            (w, w / aspect)
        };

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
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(11.0))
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
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_MUTED))
                            .child(tab.scope.badge_label()),
                    )
            })
            .collect();

        let grid_w = (canvas_w - (DECK_PADDING * 2.0)).max(64.0);
        let grid_h = (canvas_h - DECK_CHROME_H - (DECK_PADDING * 2.0)).max(64.0);

        let (tab_cols, tab_rows) = active_tab.map_or((5, 4), |t| {
            (
                t.cols.clamp(1, MAX_COLS_PER_TAB),
                t.rows.clamp(1, MAX_ROWS_PER_TAB),
            )
        });
        let cell_w =
            ((grid_w - DECK_GRID_GAP * (f32::from(tab_cols) - 1.0)) / f32::from(tab_cols)).max(8.0);
        let cell_h =
            ((grid_h - DECK_GRID_GAP * (f32::from(tab_rows) - 1.0)) / f32::from(tab_rows)).max(8.0);

        // Background grid cell guide tiles
        let mut guide_cells: Vec<Div> =
            Vec::with_capacity(usize::from(tab_cols) * usize::from(tab_rows));
        for r in 0..tab_rows {
            for c in 0..tab_cols {
                let (gx, gy, gw, gh) = compute_widget_rect(
                    c,
                    r,
                    1,
                    1,
                    tab_cols,
                    tab_rows,
                    grid_w,
                    grid_h,
                    DECK_GRID_GAP,
                );
                guide_cells.push(
                    div()
                        .absolute()
                        .left(px(gx))
                        .top(px(gy))
                        .w(px(gw))
                        .h(px(gh))
                        .rounded_md()
                        .border_1()
                        .border_color(rgba(0x2230_4755))
                        .bg(rgba(0x0e15_2244)),
                );
            }
        }

        // Interactive widget tiles with drag-to-move and corner resize handle on selected card
        let scale = canvas_w / 1024.0;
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
                    let widget_id_click = widget.id.clone();
                    let widget_id_drag = widget.id.clone();
                    let widget_label = widget.label.clone();
                    let w_col = widget.col;
                    let w_row = widget.row;
                    let start_col_span = widget.col_span;
                    let start_row_span = widget.row_span;
                    let max_col_span = tab.cols.saturating_sub(w_col).max(1);
                    let max_row_span = tab.rows.saturating_sub(w_row).max(1);
                    let widget_id_resize = widget.id.clone();

                    render_widget_tile(
                        idx,
                        widget,
                        x,
                        y,
                        w,
                        h,
                        scale,
                        is_selected,
                        self.preview_active,
                        &self.asset_source,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.select_widget(widget_id_click.clone(), cx);
                    }))
                    .on_drag(
                        DeckWidgetDrag {
                            widget_id: widget_id_drag,
                            label: widget_label,
                            col_span: start_col_span,
                            row_span: start_row_span,
                        },
                        |payload, _, _, cx| {
                            cx.new(|_| DragGhost {
                                badge: format!("{}×{}", payload.col_span, payload.row_span),
                                title: payload.label.clone(),
                                accent_rgb: ACCENT,
                            })
                        },
                    )
                    .when(is_selected, |tile| {
                        // Bottom-right corner drag-resize handle
                        tile.child(
                            div()
                                .id(("deck-widget-resize-handle", idx))
                                .absolute()
                                .right(px(0.0))
                                .bottom(px(0.0))
                                .size(px(14.0))
                                .rounded_tl_sm()
                                .bg(rgba(0x38bd_f8cc))
                                .border_t_1()
                                .border_l_1()
                                .border_color(rgb(TEXT_PRIMARY))
                                .cursor(CursorStyle::ResizeUpLeftDownRight)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(8.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(BG_APP))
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
                                                gap: DECK_GRID_GAP,
                                                max_col_span,
                                                max_row_span,
                                            },
                                            cx,
                                        );
                                    }),
                                )
                                .child("◢"),
                        )
                    })
                })
                .collect()
        });

        // Active-drag drop-cell overlay: sits on top ONLY while a drag is active so dragging a
        // multi-span widget 1 cell over onto its own former footprint hits the exact cell cleanly!
        let mut drop_cells: Vec<gpui::Stateful<Div>> = Vec::new();
        if is_dragging {
            for r in 0..tab_rows {
                for c in 0..tab_cols {
                    let cell_idx = usize::from(r) * usize::from(tab_cols) + usize::from(c);
                    let (gx, gy, gw, gh) = compute_widget_rect(
                        c,
                        r,
                        1,
                        1,
                        tab_cols,
                        tab_rows,
                        grid_w,
                        grid_h,
                        DECK_GRID_GAP,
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
                            .border_color(rgba(0x38bd_f830))
                            .drag_over::<DeckWidgetDrag>(|s, _, _, _| {
                                s.border_2().border_color(rgb(ACCENT)).bg(rgba(0x38bd_f832))
                            })
                            .drag_over::<TemplateToDeckDrag>(|s, _, _, _| {
                                s.border_2()
                                    .border_color(rgb(SUCCESS))
                                    .bg(rgba(0x22c5_5e32))
                            })
                            .on_drop(cx.listener(move |view, payload: &DeckWidgetDrag, _, cx| {
                                view.deck_move_widget(&payload.widget_id, c, r, cx);
                            }))
                            .on_drop(cx.listener(
                                move |view, payload: &TemplateToDeckDrag, _, cx| {
                                    view.deck_drop_template_at_cell(&payload.template_id, c, r, cx);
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
            .devices
            .iter()
            .find(|d| d.connected && d.latest_telemetry.is_some())
            .and_then(|d| d.latest_telemetry.as_ref())
            .map(|t| &t.power);
        let power_pill = format_power_pill(active_power);
        let clock_text = local_clock_hh_mm();

        div()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .p_2()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap_1p5()
            .overflow_hidden()
            // Slim Deck Canvas Toolbar
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .flex_wrap()
                    .child(div().flex().items_center().gap_1().children(tab_pills))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Drag card to move · ◢ corner to resize"),
                            )
                            .child(self.render_preview_active_pill("deck-preview-active", cx)),
                    ),
            )
            // Centered Responsive Hardware Bezel Frame (exact 1024:600 proportion)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .w(px(canvas_w))
                            .h(px(canvas_h))
                            .rounded_lg()
                            .bg(rgb(BG_SUBTLE))
                            .border_2()
                            .border_color(if self.preview_active {
                                rgb(WARN)
                            } else {
                                rgb(BORDER_STRONG)
                            })
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                // Top Deck Chrome Bar
                                div()
                                    .h(px(DECK_CHROME_H))
                                    .px_2p5()
                                    .bg(rgb(0x0b_12_20))
                                    .border_b_1()
                                    .border_color(rgb(BORDER))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_size(px(10.5))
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
                                            .child(div().text_color(rgb(TEXT_MUTED)).child(
                                                active_tab.map_or("—".to_owned(), |t| {
                                                    format!("/ {}", t.title)
                                                }),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_color(if self.scene_dirty {
                                                        rgb(WARN)
                                                    } else {
                                                        rgb(TEXT_DIM)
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
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(power_pill.fg_rgb))
                                                    .child(power_pill.label),
                                            )
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(TEXT_PRIMARY))
                                                    .child(clock_text),
                                            ),
                                    ),
                            )
                            .child(
                                // Proportional Absolute-Positioned Widget Grid + Drop Overlay
                                div().flex_1().p(px(DECK_PADDING)).child(
                                    div()
                                        .relative()
                                        .w(px(grid_w))
                                        .h(px(grid_h))
                                        .children(guide_cells)
                                        .children(widget_elements)
                                        .children(drop_cells),
                                ),
                            ),
                    ),
            )
    }

    fn render_inspector_and_pairing(
        &self,
        layout: PaneLayout,
        window: &Window,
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
            .border_color(rgb(BORDER))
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
                    .child(self.render_widget_inspector(window, cx))
                    .child(self.render_pairing_card(window, cx)),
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
    fn render_widget_inspector(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut card = div().flex().flex_col().gap_2().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child("Widget Inspector"),
                )
                .when(self.scene_dirty, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(rgba(0xf59e_0b24))
                            .border_1()
                            .border_color(rgb(WARN))
                            .text_size(px(10.0))
                            .text_color(rgb(WARN))
                            .child("Unsaved"),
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
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(rgb(BG_CARD))
                        .border_1()
                        .border_color(if is_current { rgb(ACCENT) } else { rgb(BORDER) })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.apply_preset_to_selected(color_val, cx);
                        }))
                        .child(div().size(px(10.0)).rounded_sm().bg(rgb(color_val)))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_MUTED))
                                .child(*name),
                        )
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
                        .text_size(px(10.0))
                        .bg(if is_cur {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if is_cur { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if is_cur {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.deck_resize_selected_span(cs, rs, cx);
                        }))
                        .child(format!("{cs}×{rs}"))
                })
                .collect();

            card = card
                .child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(BG_CARD))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .flex()
                        .flex_col()
                        .gap_1()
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
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgba(0x38bd_f820))
                                        .text_size(px(10.0))
                                        .text_color(rgb(ACCENT))
                                        .child(widget.kind.display_name()),
                                ),
                        )
                        .child(kv_row("ID", widget.id.clone()))
                        .child(kv_row(
                            "Position",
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
                                        .gap_1p5()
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
                        .when(widget.kind == WidgetKind::Composite, |el| {
                            let tpl_label = widget
                                .template_id
                                .clone()
                                .unwrap_or_else(|| "custom".to_owned());
                            el.child(kv_row(
                                "Composite",
                                format!("{tpl_label} · {}n", widget.nodes.len()),
                            ))
                        })
                        .child(kv_row("Action", action_summary)),
                )
                // Granular Span Steppers + Expanded Presets (including 2×3)
                .child(
                    div()
                        .p_1p5()
                        .rounded_md()
                        .bg(rgb(BG_SUBTLE))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_DIM))
                                                .child("W:"),
                                        )
                                        .child(mini_step_btn("w-cspan-dec", "-").on_click(
                                            cx.listener(|v, _, _, cx| {
                                                v.deck_step_selected_span(-1, 0, cx);
                                            }),
                                        ))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(widget.col_span.to_string()),
                                        )
                                        .child(mini_step_btn("w-cspan-inc", "+").on_click(
                                            cx.listener(|v, _, _, cx| {
                                                v.deck_step_selected_span(1, 0, cx);
                                            }),
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_DIM))
                                                .child("H:"),
                                        )
                                        .child(mini_step_btn("w-rspan-dec", "-").on_click(
                                            cx.listener(|v, _, _, cx| {
                                                v.deck_step_selected_span(0, -1, cx);
                                            }),
                                        ))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(widget.row_span.to_string()),
                                        )
                                        .child(mini_step_btn("w-rspan-inc", "+").on_click(
                                            cx.listener(|v, _, _, cx| {
                                                v.deck_step_selected_span(0, 1, cx);
                                            }),
                                        )),
                                ),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(span_pills)),
                )
                // State-Based Lucide Icon Picker & Active Overrides
                .child(self.render_state_and_icon_editor(
                    "deck-icon",
                    widget.icon.as_ref(),
                    widget.active_icon.as_ref(),
                    widget.active_label.as_deref(),
                    widget.active_bg_rgb,
                    widget.active_fg_rgb,
                    window,
                    cx,
                ))
                // Default Background / Accent Swatches
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_size(px(10.0)).text_color(rgb(TEXT_DIM)).child(
                            if supports_value {
                                "Accent Color:"
                            } else {
                                "Default BG Color:"
                            },
                        ))
                        .child(div().flex().flex_wrap().gap_1().children(preset_swatches)),
                )
                .when(supports_value, |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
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
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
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
                        .child(action_button("btn-resync-all", "Resync", false).on_click(
                            cx.listener(|view, _, _, cx| {
                                view.resync_all_connected(cx);
                            }),
                        ))
                        .when(widget.kind == WidgetKind::Composite, |el| {
                            el.child(
                                action_button("btn-edit-in-studio", "Edit in Studio", false)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.edit_selected_composite_in_studio(cx);
                                    })),
                            )
                        }),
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

    fn render_pairing_card(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            .p_2()
            .rounded_md()
            .bg(rgb(BG_SUBTLE))
            .border_1()
            .border_color(rgb(BORDER))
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
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Hub wss:// Pairing & USB Wi-Fi"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(if self.pairing_expanded { "▾" } else { "▸" }),
                            ),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0xa855_f722))
                            .text_size(px(9.5))
                            .text_color(rgb(PURPLE))
                            .child("P-256"),
                    ),
            )
            .when(self.pairing_expanded, |el| {
                el.child(kv_row("WSS Port", port_text))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("SHA-256 Leaf Cert Fingerprint:"),
                            )
                            .child(
                                div()
                                    .p_1p5()
                                    .rounded_sm()
                                    .bg(rgb(BG_CARD))
                                    .border_1()
                                    .border_color(rgb(BORDER))
                                    .text_size(px(10.0))
                                    .text_color(rgb(ACCENT))
                                    .child(fingerprint_text),
                            ),
                    )
                    .child(self.render_provision_net_section(window, cx))
            })
    }

    #[allow(clippy::too_many_lines)]
    fn render_provision_net_section(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
                    "USB · {} ({}/{}) ↻",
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
                .rounded_full()
                .bg(rgba(0x38bd_f81c))
                .border_1()
                .border_color(rgb(ACCENT))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(ACCENT))
                .when(can_cycle, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(rgba(0x38bd_f830)))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.cycle_provision_usb_device(cx);
                        }))
                })
                .child(label)
        } else {
            div()
                .id("provision-usb-target-pill")
                .px_2()
                .py_0p5()
                .rounded_full()
                .bg(rgba(0xf59e_0b1c))
                .border_1()
                .border_color(rgb(WARN))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(WARN))
                .child("No USB deck")
        };

        let can_submit = wss_active
            && selected_usb.is_some()
            && !self.provision.submitting
            && !self.in_flight.mutation;

        let ssid_focused = self.provision.ssid_focus.is_focused(window);
        let pass_focused = self.provision.pass_focus.is_focused(window);
        let url_focused = self.provision.wss_url_focus.is_focused(window);

        let masked_pass = mask_password_dots(self.provision.wifi_pass.as_str());
        let pass_meta = if self.provision.wifi_pass.is_empty() {
            format!("Optional · 0/{MAX_WIFI_PASS_LEN} B")
        } else {
            format!(
                "Masked · {}/{MAX_WIFI_PASS_LEN} B",
                self.provision.wifi_pass.len()
            )
        };

        let disabled_hint: Option<(u32, &'static str)> = if !wss_active {
            Some((
                WARN,
                "Start cyd-hub with --wss-bind to enable Wi-Fi & WSS provisioning.",
            ))
        } else if selected_usb.is_none() {
            Some((
                TEXT_MUTED,
                "Connect a deck over USB to push Wi-Fi & WSS settings.",
            ))
        } else {
            None
        };

        let submit_label = if self.provision.submitting {
            "Pushing Wi-Fi & WSS..."
        } else {
            "Push Wi-Fi & WSS (USB)"
        };

        div()
            .mt_1()
            .pt_2p5()
            .border_t_1()
            .border_color(rgb(BORDER))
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
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Wi-Fi & WSS Setup (USB)"),
                    )
                    .child(usb_pill),
            )
            // Wi-Fi SSID (1..32 bytes, plain text)
            .child(self.render_provision_text_input(
                "provision-ssid-input",
                ProvisionField::Ssid,
                "Wi-Fi SSID",
                format!("{}/{MAX_WIFI_SSID_LEN} B", self.provision.wifi_ssid.len()),
                &self.provision.wifi_ssid,
                "Enter 2.4 GHz Wi-Fi network name",
                ssid_focused,
                None,
                cx,
            ))
            // Wi-Fi Password (0..64 bytes, strictly masked bullet dots)
            .child(self.render_provision_text_input(
                "provision-pass-input",
                ProvisionField::Password,
                "Wi-Fi Password",
                pass_meta,
                &masked_pass,
                "Enter Wi-Fi password (masked, zeroized on push)",
                pass_focused,
                None,
                cx,
            ))
            // Hub wss:// URL (auto-pre-filled from suggested_wss_urls[0], editable + Reset Auto)
            .child(self.render_provision_text_input(
                "provision-wss-url-input",
                ProvisionField::WssUrl,
                "Hub wss:// URL",
                if !self.provision.wss_url_custom && has_suggested_url {
                    "Auto".to_owned()
                } else {
                    format!(
                        "{}/{MAX_HUB_WSS_URL_LEN} B",
                        self.provision.hub_wss_url.len()
                    )
                },
                &self.provision.hub_wss_url,
                "wss://<hub-lan-ip>:4171/ws/deck",
                url_focused,
                (self.provision.wss_url_custom && has_suggested_url).then_some("Reset Auto"),
                cx,
            ))
            .when_some(disabled_hint, |el, (color, text)| {
                el.child(div().text_xs().text_color(rgb(color)).child(text))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_0p5()
                    .child(
                        div()
                            .id("btn-push-provision-net")
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .bg(if can_submit {
                                rgb(ACCENT_STRONG)
                            } else {
                                rgb(BG_CARD)
                            })
                            .border_color(if can_submit { rgb(ACCENT) } else { rgb(BORDER) })
                            .text_color(if can_submit {
                                rgb(TEXT_PRIMARY)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .when(can_submit, |el| {
                                el.cursor_pointer()
                                    .hover(|s| s.border_color(rgb(ACCENT)).bg(rgb(0x1d_4e_d8)))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.submit_provision_net(cx);
                                    }))
                            })
                            .child(submit_label),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("Tab: next field · Ctrl+V: paste · Enter: push · Esc: blur"),
            )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn render_provision_text_input(
        &self,
        id: &'static str,
        field: ProvisionField,
        label: &'static str,
        meta_text: String,
        display_value: &str,
        placeholder: &'static str,
        focused: bool,
        reset_action_label: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> Div {
        let focus_handle = self.provision.focus_handle(field);
        let is_empty = display_value.is_empty();
        let align_end = focused && display_value.chars().count() > 34;

        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if focused {
                                rgb(ACCENT)
                            } else {
                                rgb(TEXT_MUTED)
                            })
                            .child(label),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when_some(reset_action_label, |el, reset_label| {
                                el.child(
                                    div()
                                        .id("provision-reset-wss-auto")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgba(0x38bd_f81c))
                                        .border_1()
                                        .border_color(rgb(ACCENT))
                                        .cursor_pointer()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(ACCENT))
                                        .hover(|s| s.bg(rgba(0x38bd_f830)))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.reset_provision_wss_url(cx);
                                        }))
                                        .child(reset_label),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(meta_text),
                            ),
                    ),
            )
            .child(
                div()
                    .id(id)
                    .track_focus(focus_handle)
                    .w_full()
                    .min_w(px(0.0))
                    .min_h(px(30.0))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(if focused {
                        rgb(0x0c_15_24)
                    } else {
                        rgb(BG_SUBTLE)
                    })
                    .border_1()
                    .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                    .cursor_text()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .when(align_end, gpui::Styled::justify_end)
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, _, window, cx| {
                            cx.stop_propagation();
                            view.focus_provision_field(field, window, cx);
                        }),
                    )
                    .on_key_down(cx.listener(move |view, event, window, cx| {
                        view.handle_provision_key_down(field, event, window, cx);
                    }))
                    .child(if is_empty {
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .whitespace_nowrap()
                            .when(focused, |el| {
                                el.child(div().w(px(1.5)).h(px(13.0)).bg(rgb(ACCENT)))
                            })
                            .child(div().text_xs().text_color(rgb(TEXT_DIM)).child(placeholder))
                    } else {
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(display_value.to_owned()),
                            )
                            .when(focused, |el| {
                                el.child(div().w(px(1.5)).h(px(13.0)).bg(rgb(ACCENT)))
                            })
                    }),
            )
    }

    fn render_devices_strip(&self, layout: PaneLayout, cx: &mut Context<Self>) -> impl IntoElement {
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
            .border_color(rgb(BORDER))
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
                            .child(format!("Paired Devices ({})", self.devices.len())),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_DIM))
                            .child("Polled every 2s over loopback API"),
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
                            .child(if cards.is_empty() {
                                div()
                                    .p_2()
                                    .rounded_md()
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
                                    .gap_2()
                                    .children(cards)
                                    .into_any_element()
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
                .flex_shrink_0()
                .px_2p5()
                .py_1()
                .rounded_md()
                .bg(rgba(bg_rgba))
                .border_1()
                .border_color(rgb(border_c))
                .text_size(px(11.0))
                .text_color(rgb(text_c))
                .child(msg.clone()),
        )
    }

    // --- Dedicated Meta-Widget Studio Page (Resizable Split Panes + Full Drag-and-Drop) ---

    fn render_studio_page(
        &self,
        layout: PaneLayout,
        window: &Window,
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
            .child(self.render_studio_left_column(layout, cx))
            .child(self.render_splitter_bar(
                "split-studio-left",
                PaneSplitAxis::StudioLeft,
                true,
                cx,
            ))
            .child(self.render_studio_center_column(layout, cx))
            .child(self.render_splitter_bar(
                "split-studio-right",
                PaneSplitAxis::StudioRight,
                true,
                cx,
            ))
            .child(self.render_studio_right_column(layout, window, cx))
    }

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
                || "-> #0 Root".to_owned(),
                |n| {
                    if n.kind.is_container() {
                        format!(
                            "-> #{} {}",
                            self.studio.selected_node_idx,
                            n.kind.display_name()
                        )
                    } else if let Some(p) = n.parent_idx
                        && p >= 0
                    {
                        format!("-> #{p} parent")
                    } else {
                        "-> #0 Root".to_owned()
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
                    row = row.child(
                        div()
                            .id(("studio-palette-btn", row_idx * 2 + col_idx))
                            .flex_1()
                            .min_w(px(0.0))
                            .px_1p5()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(BG_CARD))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .cursor_grab()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .hover(|s| s.border_color(rgb(ACCENT)).bg(rgb(0x18_25_3d)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.studio_add_primitive(kind, cx);
                            }))
                            .on_drag(PaletteKindDrag { kind }, move |payload, _, _, cx| {
                                cx.new(|_| DragGhost {
                                    badge: payload.kind.short_tag().to_owned(),
                                    title: format!("+ {}", payload.kind.display_name()),
                                    accent_rgb: accent_c,
                                })
                            })
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(format!("+ {}", kind.display_name())),
                            )
                            .child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgb(BG_SUBTLE))
                                    .text_size(px(9.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(accent_c))
                                    .child(kind.short_tag()),
                            ),
                    );
                }
                row
            })
            .collect();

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
                let src_color = match tpl.source {
                    MetaWidgetSource::Builtin => ACCENT,
                    MetaWidgetSource::Lua => PURPLE,
                    MetaWidgetSource::User => SUCCESS,
                };

                div()
                    .id(("studio-lib-item", idx))
                    .w_full()
                    .p_1p5()
                    .rounded_md()
                    .bg(if is_selected {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_1()
                    .border_color(if is_selected {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER)
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.studio_select_template(&tpl_id, cx);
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
                                    .bg(rgb(BG_SUBTLE))
                                    .border_1()
                                    .border_color(rgb(src_color))
                                    .text_size(px(9.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(src_color))
                                    .child(tpl.source.badge_label()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(tpl.id.clone())
                            .child(format!(
                                "{}×{} · {}n",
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
            // Primitive Palette Card (draggable primitives + draggable scrollbar)
            .child(
                div()
                    .h(px(layout.studio_palette_h))
                    .flex_shrink_0()
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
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
                                    .child("Palette (click/drag)"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(ACCENT))
                                    .child(target_hint),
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
            // Meta-Widget Library Card (draggable scrollbar)
            .child(
                div()
                    .flex_1()
                    .min_h(px(120.0))
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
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
                                    .child(format!("Library ({})", self.studio.library.len())),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .child(action_button("studio-btn-new", "+ New", true).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.studio_new_custom(cx);
                                }),
                            ))
                            .child(action_button("studio-btn-clone", "Clone", false).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.studio_clone_selected(cx);
                                }),
                            ))
                            .when(can_delete, |el| {
                                el.child(
                                    div()
                                        .id("studio-btn-delete-tpl")
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(rgb(DANGER))
                                        .bg(rgba(0xef44_4424))
                                        .cursor_pointer()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(DANGER))
                                        .hover(|s| s.bg(rgba(0xef44_4440)))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.studio_delete_meta_widget(cx);
                                        }))
                                        .child("Del"),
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
                                                .bg(rgb(BG_CARD))
                                                .text_xs()
                                                .text_color(rgb(TEXT_MUTED))
                                                .child("Waiting for GET /api/v1/meta-widgets...")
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

    #[allow(clippy::too_many_lines)]
    fn render_studio_center_column(
        &self,
        layout: PaneLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let draft = &self.studio.draft;
        let node_count = draft.nodes.len();
        let near_limit = node_count >= 20;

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
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(if active {
                        rgb(ACCENT_STRONG)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.studio_set_span(cs, rs, cx);
                    }))
                    .child(format!("{cs}×{rs}"))
            })
            .collect();

        let name_pills: Vec<_> = TEMPLATE_NAME_PRESETS
            .iter()
            .enumerate()
            .map(|(idx, &(label, slug))| {
                let active = draft.name == label;
                div()
                    .id(("studio-name-preset", idx))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(10.0))
                    .bg(if active {
                        rgba(0x38bd_f824)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_color(if active {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.studio_apply_name_preset(label, slug, cx);
                    }))
                    .child(label)
            })
            .collect();

        // Compute scaled Live Flexbox Preview box dynamically inside `studio_canvas_h`
        let logical_w = f32::from(draft.default_col_span.max(1)) * 194.0;
        let logical_h = f32::from(draft.default_row_span.max(1)) * 132.0;
        let max_preview_w = 520.0f32;
        let max_preview_h = (layout.studio_canvas_h - 42.0).max(60.0);
        let preview_scale = (max_preview_w / logical_w)
            .min(max_preview_h / logical_h)
            .clamp(0.28, 1.1);
        let preview_w = (logical_w * preview_scale).max(80.0);
        let preview_h = (logical_h * preview_scale).max(60.0);
        let surface_background = draft.bg_rgb.unwrap_or(0x000F_172A) & MAX_RGB_COLOR;
        let default_foreground = draft.fg_rgb.unwrap_or(0x00F8_FAFC) & MAX_RGB_COLOR;

        let preview_tree = render_composite_tree_interactive(
            &draft.nodes,
            preview_scale,
            default_foreground,
            self.studio.selected_node_idx,
            self.preview_active,
            &self.asset_source,
            StudioCanvasCallbacks {
                select: |idx, view: &mut Self, cx| view.studio_select_node(idx, cx),
                drop_palette: |target_idx, kind, view: &mut Self, cx| {
                    view.studio_drop_palette_at(target_idx, kind, TreeDropMode::Into, cx);
                },
                drop_node: |src_idx, target_idx, view: &mut Self, cx| {
                    view.studio_drop_node_at(src_idx, target_idx, TreeDropMode::Into, cx);
                },
            },
            cx,
        );

        // Build indented scrollable Node Tree rows with full drag-reorder & drag-reparent + palette drop
        let depths = compute_node_depths(&draft.nodes);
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
                let has_icon = node.icon.is_some() || node.active_icon.is_some();
                let summary = format_node_tree_summary(node);
                let drag_label = summary.clone();
                let drag_kind = node.kind;

                let mut row = div()
                    .id(("studio-tree-row", idx))
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if is_selected {
                        rgba(0x38bd_f822)
                    } else {
                        rgb(BG_CARD)
                    })
                    .border_1()
                    .border_color(if is_selected {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER)
                    })
                    .cursor(if idx == 0 {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::OpenHand
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.studio_select_node(idx, cx);
                    }))
                    .drag_over::<PaletteKindDrag>(|s, _, _, _| {
                        s.border_2()
                            .border_color(rgb(SUCCESS))
                            .bg(rgba(0x22c5_5e24))
                    })
                    .drag_over::<StudioNodeDrag>(move |s, payload, _, _| {
                        if payload.node_idx == idx {
                            s
                        } else {
                            s.border_2().border_color(rgb(ACCENT)).bg(rgba(0x38bd_f82c))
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
                    row = row.on_drag(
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

                row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .pl(px(depth as f32 * 12.0))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(9.5))
                                .text_color(rgb(TEXT_DIM))
                                .child(format!("#{idx}")),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded_sm()
                                .bg(rgb(BG_SUBTLE))
                                .border_1()
                                .border_color(rgb(kind_color))
                                .text_size(px(9.0))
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
                                    rgb(TEXT_MUTED)
                                })
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(summary),
                        )
                        .when(has_icon, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgba(0x38bd_f822))
                                    .text_size(px(8.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(ACCENT))
                                    .child("SVG"),
                            )
                        })
                        .when(has_action, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgba(0x22c5_5e24))
                                    .text_size(px(8.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(SUCCESS))
                                    .child("ACT"),
                            )
                        }),
                )
                .child(if idx == 0 {
                    div()
                        .flex_shrink_0()
                        .text_size(px(9.5))
                        .text_color(rgb(TEXT_DIM))
                        .child("ROOT")
                        .into_any_element()
                } else {
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id(("studio-node-up", idx))
                                .px_1()
                                .rounded_sm()
                                .bg(rgb(BG_SUBTLE))
                                .border_1()
                                .border_color(rgb(BORDER))
                                .cursor_pointer()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_MUTED))
                                .hover(|s| {
                                    s.border_color(rgb(ACCENT)).text_color(rgb(TEXT_PRIMARY))
                                })
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    cx.stop_propagation();
                                    view.studio_move_node(idx, false, cx);
                                }))
                                .child("↑"),
                        )
                        .child(
                            div()
                                .id(("studio-node-down", idx))
                                .px_1()
                                .rounded_sm()
                                .bg(rgb(BG_SUBTLE))
                                .border_1()
                                .border_color(rgb(BORDER))
                                .cursor_pointer()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_MUTED))
                                .hover(|s| {
                                    s.border_color(rgb(ACCENT)).text_color(rgb(TEXT_PRIMARY))
                                })
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    cx.stop_propagation();
                                    view.studio_move_node(idx, true, cx);
                                }))
                                .child("↓"),
                        )
                        .child(
                            div()
                                .id(("studio-node-del", idx))
                                .px_1()
                                .rounded_sm()
                                .bg(rgba(0xef44_441c))
                                .border_1()
                                .border_color(rgb(DANGER))
                                .cursor_pointer()
                                .text_size(px(10.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(DANGER))
                                .hover(|s| s.bg(rgba(0xef44_443a)))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    cx.stop_propagation();
                                    view.studio_delete_node(idx, cx);
                                }))
                                .child("×"),
                        )
                        .into_any_element()
                })
            })
            .collect();

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap_0p5()
            .overflow_hidden()
            // Slim Studio Toolbar Card
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w(px(0.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(draft.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(rgb(BG_SUBTLE))
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_MUTED))
                                            .child(draft.id.clone()),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .rounded_full()
                                            .bg(if near_limit {
                                                rgba(0xf59e_0b24)
                                            } else {
                                                rgba(0x38bd_f820)
                                            })
                                            .border_1()
                                            .border_color(if near_limit {
                                                rgb(WARN)
                                            } else {
                                                rgb(ACCENT)
                                            })
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if near_limit {
                                                rgb(WARN)
                                            } else {
                                                rgb(ACCENT)
                                            })
                                            .child(format!(
                                                "{node_count}/{MAX_NODES_PER_COMPOSITE}"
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
                                        self.render_preview_active_pill(
                                            "studio-preview-active",
                                            cx,
                                        ),
                                    )
                                    .child(action_button("studio-btn-save", "Save", true).on_click(
                                        cx.listener(|view, _, _, cx| {
                                            view.studio_save_meta_widget(cx);
                                        }),
                                    ))
                                    .child(
                                        action_button("studio-btn-add-deck", "+ Deck", false)
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.studio_add_to_active_deck(cx);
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
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_DIM))
                                            .child("Span:"),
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
                                    .flex_wrap()
                                    .children(name_pills),
                            ),
                    ),
            )
            // Resizable Live Scaled Flexbox Preview Card
            .child(
                div()
                    .h(px(layout.studio_canvas_h))
                    .flex_shrink_0()
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .flex_col()
                    .gap_1p5()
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
                                    .child("Live Scaled Canvas"),
                            )
                            .child(div().text_size(px(10.0)).text_color(rgb(TEXT_DIM)).child(
                                format!(
                                    "{}×{} · click select · drag nodes or drop primitives",
                                    draft.default_col_span, draft.default_row_span
                                ),
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .w_full()
                            .rounded_md()
                            .bg(rgb(BG_SUBTLE))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .w(px(preview_w))
                                    .h(px(preview_h))
                                    .rounded_md()
                                    .bg(rgb(surface_background))
                                    .border_2()
                                    .border_color(if self.preview_active {
                                        rgb(WARN)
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
            // Scrollable Draggable Node Tree Card
            .child(
                div()
                    .flex_1()
                    .min_h(px(120.0))
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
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
                                    .child(format!(
                                        "Node Tree ({node_count}/{MAX_NODES_PER_COMPOSITE})"
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Drag to reorder/reparent · ↑/↓ · × delete"),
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
                                    .gap_1()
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
    }

    #[allow(clippy::too_many_lines)]
    fn render_studio_right_column(
        &self,
        layout: PaneLayout,
        window: &Window,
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
            let label_presets = label_id_presets_for_kind(node.kind);
            let is_container = node.kind.is_container();
            let supports_font = matches!(
                node.kind,
                CompositeNodeKind::Button | CompositeNodeKind::Label
            );
            let supports_value = matches!(
                node.kind,
                CompositeNodeKind::Slider | CompositeNodeKind::Bar
            );
            let is_slider = node.kind == CompositeNodeKind::Slider;

            // Grow pills (`Auto` + `0..=4`)
            let grow_pills: Vec<_> = GROW_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &g)| {
                    let active = node.grow == Some(g);
                    div()
                        .id(("studio-grow", i))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .cursor_pointer()
                        .text_xs()
                        .bg(if active {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_grow(Some(g), cx);
                        }))
                        .child(g.to_string())
                })
                .collect();

            // Font size pills (`14`, `16`, `20`, `24`, `32`)
            let font_pills: Vec<_> = FONT_SIZE_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &fs)| {
                    let active = node.font_size == Some(fs);
                    div()
                        .id(("studio-fs", i))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .cursor_pointer()
                        .text_xs()
                        .bg(if active {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_font_size(fs, cx);
                        }))
                        .child(format!("{fs}px"))
                })
                .collect();

            // Container spacing pills (gap_px & pad_px)
            let gap_pills: Vec<_> = SPACING_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let active = node.gap_px == Some(v);
                    div()
                        .id(("studio-gap", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .bg(if active {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_gap(Some(v), cx);
                        }))
                        .child(v.to_string())
                })
                .collect();

            let pad_pills: Vec<_> = SPACING_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let active = node.pad_px == Some(v);
                    div()
                        .id(("studio-pad", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .bg(if active {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_pad(Some(v), cx);
                        }))
                        .child(v.to_string())
                })
                .collect();

            // Fixed w_px / h_px quick pills
            let w_pills: Vec<_> = SIZE_PX_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &opt)| {
                    let active = node.w_px == opt;
                    let lbl = opt.map_or_else(|| "Auto".to_owned(), |v| format!("{v}"));
                    div()
                        .id(("studio-wpx", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .bg(if active {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_w_px(opt, cx);
                        }))
                        .child(lbl)
                })
                .collect();

            let h_pills: Vec<_> = SIZE_PX_PRESETS
                .iter()
                .enumerate()
                .map(|(i, &opt)| {
                    let active = node.h_px == opt;
                    let lbl = opt.map_or_else(|| "Auto".to_owned(), |v| format!("{v}"));
                    div()
                        .id(("studio-hpx", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .bg(if active {
                            rgb(ACCENT_STRONG)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_h_px(opt, cx);
                        }))
                        .child(lbl)
                })
                .collect();

            // Dark-studio BG swatches
            let bg_swatches: Vec<_> = STUDIO_BG_SWATCHES
                .iter()
                .enumerate()
                .map(|(i, &(name, color))| {
                    let active = node.bg_rgb == Some(color);
                    div()
                        .id(("studio-bg-sw", i))
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .bg(rgb(BG_CARD))
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_bg(Some(color), cx);
                        }))
                        .child(div().size(px(10.0)).rounded_sm().bg(rgb(color)))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_MUTED))
                                .child(name),
                        )
                })
                .collect();

            // Dark-studio FG swatches
            let fg_swatches: Vec<_> = STUDIO_FG_SWATCHES
                .iter()
                .enumerate()
                .map(|(i, &(name, color))| {
                    let active = node.fg_rgb == Some(color);
                    div()
                        .id(("studio-fg-sw", i))
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .bg(rgb(BG_CARD))
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_set_node_fg(Some(color), cx);
                        }))
                        .child(div().size(px(10.0)).rounded_sm().bg(rgb(color)))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_MUTED))
                                .child(name),
                        )
                })
                .collect();

            // Label / ID preset chips
            let label_id_chips: Vec<_> = label_presets
                .iter()
                .enumerate()
                .map(|(i, &(text_lbl, id_slug))| {
                    let active = node.id.as_deref() == Some(id_slug)
                        || node.text.as_deref() == Some(text_lbl);
                    let set_text = matches!(
                        node.kind,
                        CompositeNodeKind::Button | CompositeNodeKind::Label
                    );
                    div()
                        .id(("studio-lbl-preset", i))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .bg(if active {
                            rgba(0x38bd_f824)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                        .text_color(if active {
                            rgb(TEXT_PRIMARY)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_apply_node_label_id(
                                if set_text {
                                    Some(text_lbl.to_owned())
                                } else {
                                    None
                                },
                                Some(id_slug.to_owned()),
                                cx,
                            );
                        }))
                        .child(text_lbl)
                })
                .collect();

            // Quick Action Binding Presets
            let action_pills: Vec<_> = ActionPreset::ALL
                .iter()
                .enumerate()
                .map(|(i, &preset)| {
                    let is_clear = preset == ActionPreset::Clear;
                    let is_active = preset
                        .to_action_json()
                        .is_some_and(|expected| bound_action == Some(&expected));
                    div()
                        .id(("studio-act-preset", i))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .bg(if is_active {
                            rgba(0x22c5_5e28)
                        } else if is_clear {
                            rgba(0xef44_4418)
                        } else {
                            rgb(BG_CARD)
                        })
                        .border_color(if is_active {
                            rgb(SUCCESS)
                        } else if is_clear {
                            rgb(DANGER)
                        } else {
                            rgb(BORDER)
                        })
                        .text_color(if is_active {
                            rgb(SUCCESS)
                        } else if is_clear {
                            rgb(DANGER)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .hover(|s| s.border_color(rgb(ACCENT)).text_color(rgb(TEXT_PRIMARY)))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.studio_bind_action_preset(preset, cx);
                        }))
                        .child(preset.label())
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap_2p5()
                // Node Metadata Box
                .child(
                    div()
                        .p_2()
                        .rounded_lg()
                        .bg(rgb(BG_CARD))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(kv_row(
                            "Node",
                            format!(
                                "#{sel_idx} {} (depth {sel_depth})",
                                node.kind.display_name()
                            ),
                        ))
                        .child(kv_row(
                            "Sub-ID",
                            node.id.clone().unwrap_or_else(|| "—".to_owned()),
                        ))
                        .when(supports_font, |el| {
                            el.child(kv_row(
                                "Text",
                                node.text.clone().unwrap_or_else(|| "—".to_owned()),
                            ))
                        })
                        .when_some(node.value, |el, val| {
                            el.child(kv_row(
                                "Value",
                                format!(
                                    "{val} ({}..{})",
                                    node.min_value.unwrap_or(0),
                                    node.max_value.unwrap_or(1000)
                                ),
                            ))
                        }),
                )
                // Label / ID Preset Templates
                .when(!label_id_chips.is_empty(), |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(TEXT_DIM))
                                            .child("Preset Label / ID:"),
                                    )
                                    .child(
                                        div()
                                            .id("studio-clear-id")
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(rgb(BG_SUBTLE))
                                            .border_1()
                                            .border_color(rgb(BORDER))
                                            .cursor_pointer()
                                            .text_size(px(9.5))
                                            .text_color(rgb(TEXT_DIM))
                                            .hover(|s| s.border_color(rgb(ACCENT)))
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.studio_apply_node_label_id(
                                                    None,
                                                    Some(String::new()),
                                                    cx,
                                                );
                                            }))
                                            .child("Clear ID"),
                                    ),
                            )
                            .child(div().flex().flex_wrap().gap_1().children(label_id_chips)),
                    )
                })
                // Flex Grow Control (`0..=16` + step buttons)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(TEXT_DIM))
                                .child(format!(
                                    "Flex Grow (0..16): {}",
                                    node.grow
                                        .map_or_else(|| "None".to_owned(), |g| g.to_string())
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap_1()
                                .child(action_button("studio-grow-dec", "-", false).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.studio_step_node_grow(-1, cx);
                                    }),
                                ))
                                .children(grow_pills)
                                .child(action_button("studio-grow-inc", "+", false).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.studio_step_node_grow(1, cx);
                                    }),
                                ))
                                .child(
                                    div()
                                        .id("studio-grow-none")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_md()
                                        .border_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .bg(if node.grow.is_none() {
                                            rgba(0x38bd_f824)
                                        } else {
                                            rgb(BG_CARD)
                                        })
                                        .border_color(if node.grow.is_none() {
                                            rgb(ACCENT)
                                        } else {
                                            rgb(BORDER)
                                        })
                                        .text_color(rgb(TEXT_MUTED))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.studio_set_node_grow(None, cx);
                                        }))
                                        .child("None"),
                                ),
                        ),
                )
                // Font Size (`14/16/20/24/32`)
                .when(supports_font, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Font Size:"),
                            )
                            .child(div().flex().flex_wrap().gap_1().children(font_pills)),
                    )
                })
                // Vertical Toggle + Value Stepper for Sliders / Bars
                .when(is_slider || supports_value, |el| {
                    let is_vert = node.vertical.unwrap_or(false);
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1p5()
                            .when(is_slider, |row| {
                                row.child(
                                    div()
                                        .id("studio-toggle-vertical")
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .border_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .bg(if is_vert {
                                            rgb(ACCENT_STRONG)
                                        } else {
                                            rgb(BG_CARD)
                                        })
                                        .border_color(if is_vert {
                                            rgb(ACCENT)
                                        } else {
                                            rgb(BORDER)
                                        })
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.studio_toggle_node_vertical(cx);
                                        }))
                                        .child(if is_vert {
                                            "Vertical: ON"
                                        } else {
                                            "Vertical: OFF"
                                        }),
                                )
                            })
                            .when(supports_value, |row| {
                                row.child(action_button("studio-val-dec", "-10%", false).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.studio_step_node_value(-10, cx);
                                    }),
                                ))
                                .child(
                                    action_button("studio-val-inc", "+10%", false).on_click(
                                        cx.listener(|view, _, _, cx| {
                                            view.studio_step_node_value(10, cx);
                                        }),
                                    ),
                                )
                            }),
                    )
                })
                // Container gap_px / pad_px granular steppers + presets (`0..=64`)
                .when(is_container, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w(px(34.0))
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_DIM))
                                            .child("Gap:"),
                                    )
                                    .child(mini_step_btn("st-gap-m4", "-4").on_click(cx.listener(
                                        |v, _, _, cx| {
                                            v.studio_step_node_gap_px(-4, cx);
                                        },
                                    )))
                                    .child(mini_step_btn("st-gap-m1", "-1").on_click(cx.listener(
                                        |v, _, _, cx| {
                                            v.studio_step_node_gap_px(-1, cx);
                                        },
                                    )))
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(ACCENT))
                                            .child(format!("{}px", node.gap_px.unwrap_or(0))),
                                    )
                                    .child(mini_step_btn("st-gap-p1", "+1").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_node_gap_px(1, cx)),
                                    ))
                                    .child(mini_step_btn("st-gap-p4", "+4").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_node_gap_px(4, cx)),
                                    ))
                                    .children(gap_pills),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w(px(34.0))
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_DIM))
                                            .child("Pad:"),
                                    )
                                    .child(mini_step_btn("st-pad-m4", "-4").on_click(cx.listener(
                                        |v, _, _, cx| {
                                            v.studio_step_node_pad_px(-4, cx);
                                        },
                                    )))
                                    .child(mini_step_btn("st-pad-m1", "-1").on_click(cx.listener(
                                        |v, _, _, cx| {
                                            v.studio_step_node_pad_px(-1, cx);
                                        },
                                    )))
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(ACCENT))
                                            .child(format!("{}px", node.pad_px.unwrap_or(0))),
                                    )
                                    .child(mini_step_btn("st-pad-p1", "+1").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_node_pad_px(1, cx)),
                                    ))
                                    .child(mini_step_btn("st-pad-p4", "+4").on_click(
                                        cx.listener(|v, _, _, cx| v.studio_step_node_pad_px(4, cx)),
                                    ))
                                    .children(pad_pills),
                            ),
                    )
                })
                // Granular Explicit Width (`0..=1024`) / Height (`0..=600`) steppers + presets
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    div()
                                        .w(px(34.0))
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_DIM))
                                        .child("w_px:"),
                                )
                                .child(mini_step_btn("st-w-m10", "-10").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_w_px(-10, cx)),
                                ))
                                .child(mini_step_btn("st-w-m4", "-4").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_w_px(-4, cx)),
                                ))
                                .child(mini_step_btn("st-w-m1", "-1").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_w_px(-1, cx)),
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(ACCENT))
                                        .child(
                                            node.w_px.map_or_else(
                                                || "Auto".to_owned(),
                                                |v| format!("{v}"),
                                            ),
                                        ),
                                )
                                .child(mini_step_btn("st-w-p1", "+1").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_w_px(1, cx)),
                                ))
                                .child(mini_step_btn("st-w-p4", "+4").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_w_px(4, cx)),
                                ))
                                .child(mini_step_btn("st-w-p10", "+10").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_w_px(10, cx)),
                                ))
                                .children(w_pills),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    div()
                                        .w(px(34.0))
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_DIM))
                                        .child("h_px:"),
                                )
                                .child(mini_step_btn("st-h-m10", "-10").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_h_px(-10, cx)),
                                ))
                                .child(mini_step_btn("st-h-m4", "-4").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_h_px(-4, cx)),
                                ))
                                .child(mini_step_btn("st-h-m1", "-1").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_h_px(-1, cx)),
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(ACCENT))
                                        .child(
                                            node.h_px.map_or_else(
                                                || "Auto".to_owned(),
                                                |v| format!("{v}"),
                                            ),
                                        ),
                                )
                                .child(mini_step_btn("st-h-p1", "+1").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_h_px(1, cx)),
                                ))
                                .child(mini_step_btn("st-h-p4", "+4").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_h_px(4, cx)),
                                ))
                                .child(mini_step_btn("st-h-p10", "+10").on_click(
                                    cx.listener(|v, _, _, cx| v.studio_step_node_h_px(10, cx)),
                                ))
                                .children(h_pills),
                        ),
                )
                // State-Based Lucide Icon Picker & Active Overrides for Studio Node
                .child(self.render_state_and_icon_editor(
                    "studio-icon",
                    node.icon.as_ref(),
                    node.active_icon.as_ref(),
                    node.active_label.as_deref(),
                    node.active_bg_rgb,
                    node.active_fg_rgb,
                    window,
                    cx,
                ))
                // Dark-Studio bg_rgb Swatches
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(10.5)).text_color(rgb(TEXT_DIM)).child(
                                    format!(
                                            "bg_rgb: {}",
                                            node.bg_rgb.map_or_else(
                                                || "None".to_owned(),
                                                format_rgb_hex
                                            )
                                        ),
                                ))
                                .child(
                                    div()
                                        .id("studio-bg-clear")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(BG_SUBTLE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .cursor_pointer()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_DIM))
                                        .hover(|s| s.border_color(rgb(ACCENT)))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.studio_set_node_bg(None, cx);
                                        }))
                                        .child("Clear"),
                                ),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(bg_swatches)),
                )
                // Dark-Studio fg_rgb Swatches
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(10.5)).text_color(rgb(TEXT_DIM)).child(
                                    format!(
                                            "fg_rgb: {}",
                                            node.fg_rgb.map_or_else(
                                                || "None".to_owned(),
                                                format_rgb_hex
                                            )
                                        ),
                                ))
                                .child(
                                    div()
                                        .id("studio-fg-clear")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(BG_SUBTLE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .cursor_pointer()
                                        .text_size(px(9.5))
                                        .text_color(rgb(TEXT_DIM))
                                        .hover(|s| s.border_color(rgb(ACCENT)))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.studio_set_node_fg(None, cx);
                                        }))
                                        .child("Clear"),
                                ),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(fg_swatches)),
                )
                // Quick Action Binding Presets
                .child(
                    div()
                        .p_2()
                        .rounded_lg()
                        .bg(rgb(BG_SUBTLE))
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
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child("Action Binding"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(if bound_action.is_some() {
                                            rgb(SUCCESS)
                                        } else {
                                            rgb(TEXT_DIM)
                                        })
                                        .child(action_summary),
                                ),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(action_pills)),
                )
        } else {
            div().text_xs().text_color(rgb(TEXT_MUTED)).child(
                "Select any primitive in the Live Preview or Node Tree to inspect and edit it.",
            )
        };

        // Live Generated Lua 5.4 Preview (updates on every single click!)
        let lua_source = generate_lua_preview(draft);
        let lua_lines: Vec<_> = lua_source
            .lines()
            .enumerate()
            .map(|(line_idx, line)| {
                let is_comment = line.trim_start().starts_with("--");
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .text_size(px(10.5))
                    .font_family("Consolas")
                    .child(
                        div()
                            .w(px(20.0))
                            .flex_shrink_0()
                            .text_color(rgb(TEXT_DIM))
                            .child(format!("{:>2}", line_idx + 1)),
                    )
                    .child(
                        div()
                            .text_color(if is_comment {
                                rgb(TEXT_DIM)
                            } else {
                                rgb(ACCENT)
                            })
                            .whitespace_nowrap()
                            .child(line.to_owned()),
                    )
            })
            .collect();
        let lua_line_count = lua_lines.len();

        div()
            .w(px(layout.studio_right_w))
            .min_w(px(0.0))
            .flex_shrink_0()
            .h_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap_0p5()
            .overflow_hidden()
            // Scrollable Primitive Inspector Card
            .child(
                div()
                    .flex_1()
                    .min_h(px(160.0))
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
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
                                    .child("Primitive Inspector"),
                            )
                            .when_some(sel_node, |el, n| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgba(0x38bd_f820))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(ACCENT))
                                        .child(format!("#{sel_idx} {}", n.kind.short_tag())),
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
                    ),
            )
            .child(self.render_splitter_bar(
                "split-studio-lua",
                PaneSplitAxis::StudioLua,
                false,
                cx,
            ))
            // Resizable Scrollable Generated Lua 5.4 Code Card
            .child(
                div()
                    .h(px(layout.studio_lua_h))
                    .flex_shrink_0()
                    .p_2()
                    .rounded_lg()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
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
                                    .child("Generated Lua 5.4"),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgba(0xa855_f722))
                                    .text_size(px(10.0))
                                    .text_color(rgb(PURPLE))
                                    .child(format!("{lua_line_count} lines · live")),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .w_full()
                            .rounded_md()
                            .bg(rgb(BG_SUBTLE))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .p_1p5()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .overflow_hidden()
                            .child(
                                div()
                                    .id("studio-lua-scroll")
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .overflow_scroll()
                                    .track_scroll(&self.studio.lua_scroll)
                                    .pr_0p5()
                                    .pb_2()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .children(lua_lines),
                            )
                            .child(render_draggable_scrollbar_rail(
                                "rail-lua",
                                self.studio.lua_scroll.clone(),
                                self.is_scrollbar_dragging("rail-lua"),
                                |drag, view: &mut Self, cx| view.start_scrollbar_drag(drag, cx),
                                cx,
                            )),
                    ),
            )
    }
}

impl Render for ControlConsole {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let vp = window.viewport_size();
        let layout = self
            .pane_layout
            .clamped_for_viewport(f32::from(vp.width), f32::from(vp.height));

        let body = match self.active_page {
            ActivePage::DeckConsole => div()
                .flex_1()
                .min_h(px(0.0))
                .min_w(px(0.0))
                .w_full()
                .flex()
                .flex_row()
                .gap_0p5()
                .overflow_hidden()
                .child(self.render_deck_left_sidebar(layout, cx))
                .child(self.render_splitter_bar(
                    "split-deck-left",
                    PaneSplitAxis::DeckLeft,
                    true,
                    cx,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .h_full()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .overflow_hidden()
                        .child(self.render_deck_preview(layout, window, cx))
                        .child(self.render_splitter_bar(
                            "split-deck-bottom",
                            PaneSplitAxis::DeckBottom,
                            false,
                            cx,
                        ))
                        .child(self.render_devices_strip(layout, cx)),
                )
                .child(self.render_splitter_bar(
                    "split-deck-right",
                    PaneSplitAxis::DeckRight,
                    true,
                    cx,
                ))
                .child(self.render_inspector_and_pairing(layout, window, cx))
                .into_any_element(),
            ActivePage::MetaWidgetStudio => self
                .render_studio_page(layout, window, cx)
                .into_any_element(),
        };

        div()
            .id("cyd-gpui-root")
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .p_1p5()
            .flex()
            .flex_col()
            .gap_1p5()
            .on_mouse_move(cx.listener(|view, ev: &MouseMoveEvent, window, cx| {
                view.handle_root_mouse_move(ev, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                    view.handle_root_mouse_up(ev, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                    view.handle_root_mouse_up(ev, cx);
                }),
            )
            .child(self.render_header(cx))
            .children(self.render_banner())
            .child(body)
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
            meta_widgets: None,
        };
    }

    let devices = client.devices().ok().map(|r| r.devices);
    let targets = client.targets().ok().map(|r| (r.active_target, r.targets));
    let scene = client.get_scene().ok();
    let pairing = client.hub_pairing().ok();
    let meta_widgets = client.list_meta_widgets().ok().map(|r| r.templates);

    PollSnapshot {
        health,
        devices,
        targets,
        scene,
        pairing,
        meta_widgets,
    }
}

const fn studio_node_kind_color(kind: CompositeNodeKind) -> u32 {
    match kind {
        CompositeNodeKind::Row | CompositeNodeKind::Col => PURPLE,
        CompositeNodeKind::Button => ACCENT,
        CompositeNodeKind::Slider | CompositeNodeKind::Bar => SUCCESS,
        CompositeNodeKind::Label => TEXT_PRIMARY,
        CompositeNodeKind::Image => WARN,
        CompositeNodeKind::Spacer => TEXT_DIM,
    }
}

fn format_node_tree_summary(node: &crate::hub_client::CompositeNode) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ref id) = node.id {
        parts.push(id.clone());
    }
    if let Some(ref text) = node.text {
        parts.push(format!("\"{text}\""));
    }
    if let Some(grow) = node.grow
        && grow > 0
    {
        parts.push(format!("grow:{grow}"));
    }
    if node.vertical == Some(true) {
        parts.push("vert".to_owned());
    }
    if parts.is_empty() {
        node.kind.display_name().to_owned()
    } else {
        parts.join(" · ")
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
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .cursor_pointer()
        .text_size(px(11.0))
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

fn mini_step_btn(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(BG_CARD))
        .cursor_pointer()
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT_MUTED))
        .hover(|s| s.border_color(rgb(ACCENT)).text_color(rgb(TEXT_PRIMARY)))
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

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_widget_tile(
    idx: usize,
    widget: &WidgetDef,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale: f32,
    selected: bool,
    preview_active: bool,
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
    let fill_ratio = compute_value_ratio(widget);

    let is_composite = widget.kind == WidgetKind::Composite;
    let mut tile = div()
        .id(("deck-widget", idx))
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .when(!is_composite, gpui::Styled::p_1p5)
        .rounded_lg()
        .bg(rgb(bg_color))
        .border_2()
        .border_color(if selected {
            rgb(ACCENT)
        } else {
            rgb(0x2a_3a_54)
        })
        .cursor_grab()
        .overflow_hidden()
        .flex()
        .flex_col()
        .justify_between();

    match widget.kind {
        WidgetKind::Button => {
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
                        .child(eff_label),
                )
                .when_some(widget.sublabel.as_ref(), |el, sub| {
                    el.child(
                        div()
                            .text_size(px(10.0))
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
                    let track_w = (w - 16.0).max(20.0);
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
            let track_w = (w - 16.0).max(20.0);
            let fill_w = (track_w * fill_ratio).clamp(2.0, track_w);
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
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(fg_color))
                        .child(widget.sublabel.clone().unwrap_or_else(|| "RTC".to_owned())),
                )
                .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(eff_label));
        }
        WidgetKind::MediaCard => {
            tile = tile
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .when_some(eff_icon, |el, spec| {
                            el.child(render_lucide_icon(spec, 20.0, scale, ACCENT, asset_source))
                        })
                        .child(
                            div()
                                .text_xs()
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
                        .child(eff_label),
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
        WidgetKind::Composite => {
            tile = tile.child(render_composite_tree_readonly(
                &widget.nodes,
                scale,
                fg_color,
                preview_active,
                asset_source,
            ));
        }
    }

    tile
}

/// Move `widget_id` to `(dest_col, dest_row)` inside `tab`, clamping the anchor inside grid bounds
/// when dragging near the right/bottom edge and rejecting overlapping drops cleanly.
/// Returns the final resolved `(col, row)` coordinates.
pub fn move_widget_to_cell(
    tab: &mut TabDef,
    widget_id: &str,
    dest_col: u8,
    dest_row: u8,
) -> Result<(u8, u8), &'static str> {
    let idx = tab
        .widgets
        .iter()
        .position(|w| w.id == widget_id)
        .ok_or("widget not found on active tab")?;
    let cols = tab.cols.clamp(1, MAX_COLS_PER_TAB);
    let rows = tab.rows.clamp(1, MAX_ROWS_PER_TAB);
    let cs = tab.widgets[idx].col_span.clamp(1, cols);
    let rs = tab.widgets[idx].row_span.clamp(1, rows);

    let clamped_col = dest_col.min(cols.saturating_sub(cs));
    let clamped_row = dest_row.min(rows.saturating_sub(rs));

    let (final_col, final_row) =
        if is_grid_rect_open(tab, Some(widget_id), dest_col, dest_row, cs, rs) {
            (dest_col, dest_row)
        } else if is_grid_rect_open(tab, Some(widget_id), clamped_col, clamped_row, cs, rs) {
            (clamped_col, clamped_row)
        } else {
            return Err("cannot move widget: target cells overlap another widget");
        };

    tab.widgets[idx].col = final_col;
    tab.widgets[idx].row = final_row;
    Ok((final_col, final_row))
}

/// Resize `widget_id` to `(new_col_span, new_row_span)` within `tab`, checking bounds & overlap.
pub fn resize_widget_span(
    tab: &mut TabDef,
    widget_id: &str,
    new_col_span: u8,
    new_row_span: u8,
) -> Result<(), &'static str> {
    let idx = tab
        .widgets
        .iter()
        .position(|w| w.id == widget_id)
        .ok_or("widget not found on active tab")?;
    let cols = tab.cols.clamp(1, MAX_COLS_PER_TAB);
    let rows = tab.rows.clamp(1, MAX_ROWS_PER_TAB);
    let col = tab.widgets[idx].col;
    let row = tab.widgets[idx].row;

    if new_col_span == 0 || new_row_span == 0 {
        return Err("widget span must be at least 1×1");
    }
    if usize::from(col) + usize::from(new_col_span) > usize::from(cols)
        || usize::from(row) + usize::from(new_row_span) > usize::from(rows)
    {
        return Err("widget span exceeds tab grid bounds");
    }
    if !is_grid_rect_open(tab, Some(widget_id), col, row, new_col_span, new_row_span) {
        return Err("cannot resize widget: span overlaps another widget");
    }

    tab.widgets[idx].col_span = new_col_span;
    tab.widgets[idx].row_span = new_row_span;
    Ok(())
}

/// Resize a tab's grid dimensions (`2..=12` cols, `2..=8` rows), refusing to clip existing widgets.
pub fn resize_tab_grid(tab: &mut TabDef, new_cols: u8, new_rows: u8) -> Result<(), &'static str> {
    if !(MIN_UI_COLS_PER_TAB..=MAX_UI_COLS_PER_TAB).contains(&new_cols)
        || !(MIN_UI_ROWS_PER_TAB..=MAX_UI_ROWS_PER_TAB).contains(&new_rows)
    {
        return Err("tab grid dimensions must be 2..=12 cols by 2..=8 rows");
    }
    for w in &tab.widgets {
        let right = usize::from(w.col) + usize::from(w.col_span.max(1));
        let bottom = usize::from(w.row) + usize::from(w.row_span.max(1));
        if right > usize::from(new_cols) || bottom > usize::from(new_rows) {
            return Err("move or shrink widgets before reducing tab grid size");
        }
    }
    tab.cols = new_cols;
    tab.rows = new_rows;
    Ok(())
}

/// Convert a bottom-right corner handle drag delta `(dx, dy)` into clamped `(col_span, row_span)`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn pointer_delta_to_span(
    start_col_span: u8,
    start_row_span: u8,
    dx: f32,
    dy: f32,
    cell_w: f32,
    cell_h: f32,
    gap: f32,
    max_col_span: u8,
    max_row_span: u8,
) -> (u8, u8) {
    let step_x = (cell_w + gap).max(1.0);
    let step_y = (cell_h + gap).max(1.0);
    let dcols = (dx / step_x).round() as i32;
    let drows = (dy / step_y).round() as i32;
    let max_c = i32::from(max_col_span.max(1));
    let max_r = i32::from(max_row_span.max(1));
    let cs = (i32::from(start_col_span) + dcols).clamp(1, max_c) as u8;
    let rs = (i32::from(start_row_span) + drows).clamp(1, max_r) as u8;
    (cs, rs)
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
        WidgetKind::Button | WidgetKind::Clock | WidgetKind::MediaCard | WidgetKind::Composite => {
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

// --- Pure Helpers for 1-Click USB Wi-Fi & WSS Provisioning ---

fn classify_provision_key(event: &KeyDownEvent) -> ProvisionKeyAction {
    let ks = &event.keystroke;
    let mods = ks.modifiers;
    let cmd_or_ctrl = (mods.control && !mods.alt) || mods.platform;

    if !event.prefer_character_input {
        if ks.key == "escape" {
            return ProvisionKeyAction::Escape;
        }
        if ks.key == "enter" {
            return ProvisionKeyAction::Submit;
        }
        if ks.key == "tab" {
            return ProvisionKeyAction::Tab {
                reverse: mods.shift,
            };
        }
        if ks.key == "backspace" {
            return if cmd_or_ctrl {
                ProvisionKeyAction::ClearField
            } else {
                ProvisionKeyAction::Backspace
            };
        }
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("v") {
            return ProvisionKeyAction::Paste;
        }
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("u") {
            return ProvisionKeyAction::ClearField;
        }
    }

    if event.prefer_character_input || (!mods.control && !mods.alt && !mods.platform) {
        if let Some(ref text) = ks.key_char {
            let filtered: String = text.chars().filter(|c| !c.is_control()).collect();
            if !filtered.is_empty() {
                return ProvisionKeyAction::Insert(filtered);
            }
        }
        if ks.key == "space" {
            return ProvisionKeyAction::Insert(" ".to_owned());
        }
        let mut chars = ks.key.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && !ch.is_control()
        {
            let out = if mods.shift {
                ks.key.to_uppercase()
            } else {
                ks.key.clone()
            };
            return ProvisionKeyAction::Insert(out);
        }
    }

    ProvisionKeyAction::Ignore
}

fn push_bounded_utf8(
    buf: &mut String,
    text: &str,
    max_bytes: usize,
    disallow_whitespace: bool,
) -> bool {
    let mut changed = false;
    for ch in text.chars() {
        if ch.is_control() || (disallow_whitespace && ch.is_whitespace()) {
            continue;
        }
        if buf.len() + ch.len_utf8() > max_bytes {
            break;
        }
        buf.push(ch);
        changed = true;
    }
    changed
}

fn mask_password_dots(pass: &str) -> String {
    "•".repeat(pass.chars().count())
}

fn reconcile_usb_device_selection(selected: &mut Option<String>, devices: &[DeviceSnapshot]) {
    let still_usb = selected.as_deref().is_some_and(|id| {
        devices
            .iter()
            .any(|d| d.device_id == id && d.connected && d.transport == Some(ActiveTransport::Usb))
    });
    if !still_usb {
        *selected = devices
            .iter()
            .find(|d| d.connected && d.transport == Some(ActiveTransport::Usb))
            .map(|d| d.device_id.clone());
    }
}

fn cycle_usb_device_selection(selected: &mut Option<String>, devices: &[DeviceSnapshot]) -> bool {
    let usb_ids: Vec<&str> = devices
        .iter()
        .filter(|d| d.connected && d.transport == Some(ActiveTransport::Usb))
        .map(|d| d.device_id.as_str())
        .collect();
    if usb_ids.len() <= 1 {
        return false;
    }
    let next_idx = selected
        .as_deref()
        .and_then(|cur| usb_ids.iter().position(|&id| id == cur))
        .map_or(0, |idx| (idx + 1) % usb_ids.len());
    *selected = Some(usb_ids[next_idx].to_owned());
    true
}

fn build_provision_request_and_clear_password(
    ssid: &str,
    pass: &mut Zeroizing<String>,
    wss_url_input: &str,
    suggested_urls: &[String],
) -> Result<ProvisionNetRequest, String> {
    // Immediately take and zeroize the form password buffer on submission attempt.
    let mut taken_pass = std::mem::take(pass);
    pass.zeroize();

    if ssid.is_empty() || ssid.len() > MAX_WIFI_SSID_LEN {
        return Err(format!("Wi-Fi SSID must be 1..={MAX_WIFI_SSID_LEN} bytes"));
    }
    if ssid.as_bytes().contains(&0) {
        return Err("Wi-Fi SSID cannot contain NUL bytes".to_owned());
    }
    if taken_pass.len() > MAX_WIFI_PASS_LEN {
        return Err(format!(
            "Wi-Fi password must be 0..={MAX_WIFI_PASS_LEN} bytes"
        ));
    }
    if taken_pass.as_bytes().contains(&0) {
        return Err("Wi-Fi password cannot contain NUL bytes".to_owned());
    }

    let trimmed_url = wss_url_input.trim();
    let resolved_url = if trimmed_url.is_empty() {
        let Some(auto_url) = suggested_urls.first() else {
            return Err(
                "Enter a Hub wss:// URL (no LAN URL was auto-detected by cyd-hub)".to_owned(),
            );
        };
        validate_hub_wss_url(auto_url).map_err(str::to_owned)?;
        Some(auto_url.clone())
    } else {
        validate_hub_wss_url(trimmed_url).map_err(str::to_owned)?;
        Some(trimmed_url.to_owned())
    };

    let req = ProvisionNetRequest {
        wifi_ssid: Some(ssid.to_owned()),
        wifi_pass: Some(std::mem::take(&mut *taken_pass)),
        hub_wss_url: resolved_url,
    };
    taken_pass.zeroize();
    drop(taken_pass);

    validate_provision_net_request(&req).map_err(|err| err.to_string())?;
    Ok(req)
}

fn format_provision_success_banner(wss_port: Option<u16>, wifi_ip: Option<&str>) -> String {
    let port = wss_port.unwrap_or(4171);
    let mut msg = format!(
        "Wi-Fi & WSS saved to NVS! Unplug USB anytime to run untethered (allow inbound TCP {port} in Windows Firewall)."
    );
    if let Some(ip) = wifi_ip.filter(|s| !s.trim().is_empty()) {
        let _ = write!(msg, " Deck IP: {}", ip.trim());
    }
    msg
}

// --- Deck Preview Top Chrome Helpers (Local Clock & Battery/Power Pill) ---

#[derive(Debug, Clone, PartialEq, Eq)]
struct PowerPill {
    label: String,
    fg_rgb: u32,
    bg_rgba: u32,
    border_rgb: u32,
}

fn format_power_pill(power: Option<&PowerTelemetry>) -> PowerPill {
    let Some(p) = power else {
        return PowerPill {
            label: "PWR --".to_owned(),
            fg_rgb: TEXT_MUTED,
            bg_rgba: 0x6474_8b20,
            border_rgb: BORDER,
        };
    };

    if let Some(soc) = p.state_of_charge {
        let pct = soc.min(100);
        if p.charging == Some(true) {
            return PowerPill {
                label: format!("CHG {pct}%"),
                fg_rgb: SUCCESS,
                bg_rgba: 0x22c5_5e24,
                border_rgb: SUCCESS,
            };
        }
        let (fg_rgb, bg_rgba, border_rgb) = if pct >= 50 {
            (SUCCESS, 0x22c5_5e24, SUCCESS)
        } else if pct >= 20 {
            (WARN, 0xf59e_0b24, WARN)
        } else {
            (DANGER, 0xef44_4428, DANGER)
        };
        return PowerPill {
            label: format!("BAT {pct}%"),
            fg_rgb,
            bg_rgba,
            border_rgb,
        };
    }

    if p.usb_bus_active {
        PowerPill {
            label: "PWR USB".to_owned(),
            fg_rgb: ACCENT,
            bg_rgba: 0x38bd_f820,
            border_rgb: ACCENT,
        }
    } else {
        PowerPill {
            label: "BAT".to_owned(),
            fg_rgb: WARN,
            bg_rgba: 0xf59e_0b24,
            border_rgb: WARN,
        }
    }
}

fn format_hh_mm(hour: u16, minute: u16) -> String {
    format!("{:02}:{:02}", hour.min(23), minute.min(59))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn local_clock_hh_mm() -> String {
    #[repr(C)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }

    let mut st = SystemTimeWin {
        year: 0,
        month: 1,
        day_of_week: 0,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    // SAFETY: `st` is a valid, aligned `SYSTEMTIME` struct passed to `GetLocalTime`.
    unsafe { GetLocalTime(&raw mut st) };
    format_hh_mm(st.hour, st.minute)
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn local_clock_hh_mm() -> String {
    #[repr(C)]
    struct PosixTm {
        tm_sec: i32,
        tm_min: i32,
        tm_hour: i32,
        tm_mday: i32,
        tm_mon: i32,
        tm_year: i32,
        tm_wday: i32,
        tm_yday: i32,
        tm_isdst: i32,
        tm_gmtoff: std::ffi::c_long,
        tm_zone: *const std::ffi::c_char,
    }

    unsafe extern "C" {
        fn time(tloc: *mut i64) -> i64;
        fn localtime_r(timep: *const i64, result: *mut PosixTm) -> *mut PosixTm;
    }

    let mut now: i64 = 0;
    let mut tm = PosixTm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 1,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    // SAFETY: `now` and `tm` are valid stack-allocated pointers passed to POSIX `time`/`localtime_r`.
    unsafe {
        time(&raw mut now);
        if localtime_r(&raw const now, &raw mut tm).is_null() {
            return "--:--".to_owned();
        }
    }
    format_hh_mm(
        u16::try_from(tm.tm_hour).unwrap_or(0),
        u16::try_from(tm.tm_min).unwrap_or(0),
    )
}

#[cfg(not(any(windows, unix)))]
fn local_clock_hh_mm() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let hour = ((secs / 3600) % 24) as u16;
    let minute = ((secs / 60) % 60) as u16;
    format_hh_mm(hour, minute)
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
            icon: None,
            active_icon: None,
            active_label: None,
            active_bg_rgb: None,
            active_fg_rgb: None,
            nodes: Vec::new(),
            template_id: None,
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
            icon: None,
            active_icon: None,
            active_label: None,
            active_bg_rgb: None,
            active_fg_rgb: None,
            nodes: Vec::new(),
            template_id: None,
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
            icon: None,
            active_icon: None,
            active_label: None,
            active_bg_rgb: None,
            active_fg_rgb: None,
            nodes: Vec::new(),
            template_id: None,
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

    fn key_event(
        key: &str,
        key_char: Option<&str>,
        modifiers: gpui::Modifiers,
        prefer_character_input: bool,
    ) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers,
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input,
        }
    }

    fn sample_device(
        id: &str,
        connected: bool,
        transport: Option<ActiveTransport>,
    ) -> DeviceSnapshot {
        DeviceSnapshot {
            device_id: id.to_owned(),
            name: id.to_owned(),
            connected,
            session_id: connected.then_some(1),
            transport,
            port_name: None,
            fw_version: None,
            screen_w: Some(1024),
            screen_h: Some(600),
            applied_scene_rev: Some(1),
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
    fn classify_provision_key_handles_typing_navigation_paste_submit_and_altgr() {
        let none = gpui::Modifiers::default();
        let ctrl = gpui::Modifiers {
            control: true,
            ..none
        };
        let shift = gpui::Modifiers {
            shift: true,
            ..none
        };
        let altgr = gpui::Modifiers {
            control: true,
            alt: true,
            ..none
        };

        assert_eq!(
            classify_provision_key(&key_event("a", Some("a"), none, false)),
            ProvisionKeyAction::Insert("a".to_owned())
        );
        assert_eq!(
            classify_provision_key(&key_event("1", Some("!"), shift, false)),
            ProvisionKeyAction::Insert("!".to_owned())
        );
        assert_eq!(
            classify_provision_key(&key_event("space", None, none, false)),
            ProvisionKeyAction::Insert(" ".to_owned())
        );
        // Windows AltGr (ctrl+alt with prefer_character_input=true) inserts symbol instead of being ignored
        assert_eq!(
            classify_provision_key(&key_event("q", Some("@"), altgr, true)),
            ProvisionKeyAction::Insert("@".to_owned())
        );
        assert_eq!(
            classify_provision_key(&key_event("backspace", None, none, false)),
            ProvisionKeyAction::Backspace
        );
        assert_eq!(
            classify_provision_key(&key_event("backspace", None, ctrl, false)),
            ProvisionKeyAction::ClearField
        );
        assert_eq!(
            classify_provision_key(&key_event("v", None, ctrl, false)),
            ProvisionKeyAction::Paste
        );
        assert_eq!(
            classify_provision_key(&key_event("tab", None, none, false)),
            ProvisionKeyAction::Tab { reverse: false }
        );
        assert_eq!(
            classify_provision_key(&key_event("tab", None, shift, false)),
            ProvisionKeyAction::Tab { reverse: true }
        );
        assert_eq!(
            classify_provision_key(&key_event("enter", None, none, false)),
            ProvisionKeyAction::Submit
        );
        assert_eq!(
            classify_provision_key(&key_event("escape", None, none, false)),
            ProvisionKeyAction::Escape
        );
        assert_eq!(
            classify_provision_key(&key_event("f5", None, none, false)),
            ProvisionKeyAction::Ignore
        );
    }

    #[test]
    fn push_bounded_utf8_enforces_byte_limits_and_sanitizes_control_and_whitespace() {
        let mut ssid = String::new();
        assert!(push_bounded_utf8(
            &mut ssid,
            "My\r\nWiFi\t\0Net",
            MAX_WIFI_SSID_LEN,
            false
        ));
        assert_eq!(ssid, "MyWiFiNet");

        // Multi-byte UTF-8 stops cleanly without exceeding 32 bytes
        let mut mb = String::new();
        assert!(push_bounded_utf8(
            &mut mb,
            &"é".repeat(20),
            MAX_WIFI_SSID_LEN,
            false
        ));
        assert_eq!(mb.len(), 32);
        assert_eq!(mb.chars().count(), 16);

        // WSS URL strips whitespace & newlines on paste
        let mut url = String::new();
        assert!(push_bounded_utf8(
            &mut url,
            "  wss://192.168.0.121:4171/ws/deck \r\n",
            MAX_HUB_WSS_URL_LEN,
            true
        ));
        assert_eq!(url, "wss://192.168.0.121:4171/ws/deck");
    }

    #[test]
    fn password_masking_and_immediate_zeroize_on_provision_submit() {
        assert_eq!(mask_password_dots(""), "");
        assert_eq!(mask_password_dots("hunter2"), "•••••••");
        assert!(!mask_password_dots("hunter2").contains('h'));

        let mut pass = Zeroizing::new("secret-pass-42".to_owned());
        let suggested = vec!["wss://192.168.0.121:4171/ws/deck".to_owned()];

        let req = build_provision_request_and_clear_password(
            "Studio24G",
            &mut pass,
            "wss://192.168.0.121:4171/ws/deck",
            &suggested,
        )
        .expect("valid provision request");

        // Password buffer was immediately cleared & zeroized
        assert!(pass.is_empty());
        assert_eq!(req.wifi_ssid.as_deref(), Some("Studio24G"));
        assert_eq!(req.wifi_pass.as_deref(), Some("secret-pass-42"));
        assert_eq!(
            req.hub_wss_url.as_deref(),
            Some("wss://192.168.0.121:4171/ws/deck")
        );

        // Even when validation fails (empty SSID), password is still immediately cleared
        let mut pass2 = Zeroizing::new("do-not-linger".to_owned());
        assert!(
            build_provision_request_and_clear_password("", &mut pass2, "", &suggested).is_err()
        );
        assert!(pass2.is_empty());
    }

    #[test]
    fn usb_device_selection_reconciles_and_cycles_only_connected_usb_devices() {
        let devices = vec![
            sample_device("wifi-1", true, Some(ActiveTransport::Wifi)),
            sample_device("usb-1", true, Some(ActiveTransport::Usb)),
            sample_device("usb-offline", false, Some(ActiveTransport::Usb)),
            sample_device("usb-2", true, Some(ActiveTransport::Usb)),
        ];

        let mut selected = None;
        reconcile_usb_device_selection(&mut selected, &devices);
        assert_eq!(selected.as_deref(), Some("usb-1"));

        assert!(cycle_usb_device_selection(&mut selected, &devices));
        assert_eq!(selected.as_deref(), Some("usb-2"));

        assert!(cycle_usb_device_selection(&mut selected, &devices));
        assert_eq!(selected.as_deref(), Some("usb-1"));

        // Reconcile clears selection if no USB decks remain connected
        let wifi_only = vec![sample_device("wifi-1", true, Some(ActiveTransport::Wifi))];
        reconcile_usb_device_selection(&mut selected, &wifi_only);
        assert_eq!(selected, None);
        assert!(!cycle_usb_device_selection(&mut selected, &wifi_only));
    }

    #[test]
    fn provision_success_banner_mentions_nvs_unplug_and_firewall_port() {
        assert_eq!(
            format_provision_success_banner(Some(4171), None),
            "Wi-Fi & WSS saved to NVS! Unplug USB anytime to run untethered (allow inbound TCP 4171 in Windows Firewall)."
        );
        assert_eq!(
            format_provision_success_banner(Some(4171), Some("192.168.0.188")),
            "Wi-Fi & WSS saved to NVS! Unplug USB anytime to run untethered (allow inbound TCP 4171 in Windows Firewall). Deck IP: 192.168.0.188"
        );
    }

    fn sample_power(
        soc: Option<u8>,
        charging: Option<bool>,
        usb_bus_active: bool,
    ) -> PowerTelemetry {
        PowerTelemetry {
            battery_present: soc.map(|_| true),
            external_power: Some(usb_bus_active),
            charging,
            usb_bus_active,
            voltage_mv: None,
            current_ma: None,
            state_of_charge: soc,
            measurement_source: crate::hub_client::MeasurementSource::None,
            sample_age_ms: 100,
        }
    }

    #[test]
    fn power_pill_maps_all_charging_battery_usb_and_offline_states() {
        let offline = format_power_pill(None);
        assert_eq!(offline.label, "PWR --");
        assert_eq!(offline.fg_rgb, TEXT_MUTED);

        let chg = format_power_pill(Some(&sample_power(Some(84), Some(true), true)));
        assert_eq!(chg.label, "CHG 84%");
        assert_eq!(chg.fg_rgb, SUCCESS);

        let chg_clamped = format_power_pill(Some(&sample_power(Some(140), Some(true), true)));
        assert_eq!(chg_clamped.label, "CHG 100%");

        let bat_high = format_power_pill(Some(&sample_power(Some(50), Some(false), false)));
        assert_eq!(bat_high.label, "BAT 50%");
        assert_eq!(bat_high.fg_rgb, SUCCESS);

        let bat_mid = format_power_pill(Some(&sample_power(Some(49), None, false)));
        assert_eq!(bat_mid.label, "BAT 49%");
        assert_eq!(bat_mid.fg_rgb, WARN);

        let bat_mid_low = format_power_pill(Some(&sample_power(Some(20), Some(false), false)));
        assert_eq!(bat_mid_low.label, "BAT 20%");
        assert_eq!(bat_mid_low.fg_rgb, WARN);

        let bat_low = format_power_pill(Some(&sample_power(Some(19), Some(false), false)));
        assert_eq!(bat_low.label, "BAT 19%");
        assert_eq!(bat_low.fg_rgb, DANGER);

        let usb = format_power_pill(Some(&sample_power(None, None, true)));
        assert_eq!(usb.label, "PWR USB");
        assert_eq!(usb.fg_rgb, ACCENT);

        let bat_unknown = format_power_pill(Some(&sample_power(None, None, false)));
        assert_eq!(bat_unknown.label, "BAT");
        assert_eq!(bat_unknown.fg_rgb, WARN);
    }

    #[test]
    fn local_clock_hh_mm_formats_and_clamps_cleanly() {
        assert_eq!(format_hh_mm(0, 0), "00:00");
        assert_eq!(format_hh_mm(9, 5), "09:05");
        assert_eq!(format_hh_mm(23, 59), "23:59");
        assert_eq!(format_hh_mm(99, 99), "23:59");

        let now = local_clock_hh_mm();
        let bytes = now.as_bytes();
        assert_eq!(bytes.len(), 5, "expected HH:MM, got `{now}`");
        assert_eq!(bytes[2], b':');
        assert!(bytes[0].is_ascii_digit() && bytes[1].is_ascii_digit());
        assert!(bytes[3].is_ascii_digit() && bytes[4].is_ascii_digit());
    }

    fn sample_widget(id: &str, col: u8, row: u8, col_span: u8, row_span: u8) -> WidgetDef {
        WidgetDef {
            id: id.to_owned(),
            kind: WidgetKind::Button,
            label: id.to_owned(),
            sublabel: None,
            row,
            col,
            row_span,
            col_span,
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
            nodes: Vec::new(),
            template_id: None,
        }
    }

    #[test]
    fn deck_grid_move_and_resize_enforce_bounds_and_collision() {
        let mut tab = TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: crate::hub_client::TabScope::Global,
            cols: 6,
            rows: 4,
            widgets: vec![
                sample_widget("w_media", 0, 0, 2, 2),
                sample_widget("w_btn", 2, 0, 1, 1),
            ],
        };

        // Resize media card to 2×3 (vertical expansion into empty row 2) succeeds
        resize_widget_span(&mut tab, "w_media", 2, 3).expect("resize 2x3");
        assert_eq!(tab.widgets[0].col_span, 2);
        assert_eq!(tab.widgets[0].row_span, 3);

        // Expanding horizontally into (2,0) occupied by w_btn is rejected
        assert!(resize_widget_span(&mut tab, "w_media", 3, 3).is_err());

        // Expanding past bottom edge (rows=4) is rejected
        assert!(resize_widget_span(&mut tab, "w_media", 2, 5).is_err());

        // Moving w_media to (3, 1) succeeds (fits 3..5, 1..4)
        move_widget_to_cell(&mut tab, "w_media", 3, 1).expect("move to 3,1");
        assert_eq!((tab.widgets[0].col, tab.widgets[0].row), (3, 1));

        // Moving w_btn onto (3, 1) occupied by w_media fails
        assert!(move_widget_to_cell(&mut tab, "w_btn", 3, 1).is_err());

        // Moving w_media 1 cell right onto (4, 1) (overlapping its own old footprint!) succeeds
        move_widget_to_cell(&mut tab, "w_media", 4, 1).expect("self-overlap move");
        assert_eq!((tab.widgets[0].col, tab.widgets[0].row), (4, 1));
    }

    #[test]
    fn tab_grid_resize_supports_up_to_12x8_and_protects_widgets_from_clipping() {
        let mut tab = TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: crate::hub_client::TabScope::Global,
            cols: 6,
            rows: 4,
            widgets: vec![sample_widget("w_edge", 4, 2, 2, 2)],
        };

        // Expanding to 12×8 succeeds
        resize_tab_grid(&mut tab, 12, 8).expect("expand to 12x8");
        assert_eq!((tab.cols, tab.rows), (12, 8));

        // Out-of-range grid dimensions rejected
        assert!(resize_tab_grid(&mut tab, 1, 4).is_err());
        assert!(resize_tab_grid(&mut tab, 13, 4).is_err());
        assert!(resize_tab_grid(&mut tab, 6, 9).is_err());

        // Shrinking below widget bounding box (col 4+2=6, row 2+2=4) rejected
        assert!(resize_tab_grid(&mut tab, 5, 4).is_err());
        assert!(resize_tab_grid(&mut tab, 6, 3).is_err());

        // Exact fit 6×4 allowed
        resize_tab_grid(&mut tab, 6, 4).expect("shrink to exact fit");
        assert_eq!((tab.cols, tab.rows), (6, 4));
    }

    #[test]
    fn pointer_delta_to_span_quantizes_and_clamps() {
        // Cell 100x80 + gap 5 -> step 105x85
        assert_eq!(
            pointer_delta_to_span(1, 1, 110.0, 170.0, 100.0, 80.0, 5.0, 4, 4),
            (2, 3)
        );
        // Clamps to minimum 1×1 and maximum bounds
        assert_eq!(
            pointer_delta_to_span(2, 2, -500.0, -500.0, 100.0, 80.0, 5.0, 4, 4),
            (1, 1)
        );
        assert_eq!(
            pointer_delta_to_span(2, 2, 900.0, 900.0, 100.0, 80.0, 5.0, 3, 2),
            (3, 2)
        );
    }

    #[test]
    fn pane_layout_clamps_all_split_axes_within_safe_bounds() {
        let mut layout = PaneLayout::default();
        let all_axes = [
            PaneSplitAxis::DeckLeft,
            PaneSplitAxis::DeckRight,
            PaneSplitAxis::DeckBottom,
            PaneSplitAxis::StudioLeft,
            PaneSplitAxis::StudioRight,
            PaneSplitAxis::StudioCanvas,
            PaneSplitAxis::StudioLua,
            PaneSplitAxis::StudioPalette,
        ];

        for axis in all_axes {
            let (min_v, max_v) = PaneLayout::bounds(axis);
            let start = layout.value(axis);
            layout.apply_delta(axis, start, -10_000.0);
            assert!(
                (layout.value(axis) - min_v).abs() < 1e-4,
                "axis {axis:?} did not clamp to min {min_v}"
            );
            layout.apply_delta(axis, start, 10_000.0);
            assert!(
                (layout.value(axis) - max_v).abs() < 1e-4,
                "axis {axis:?} did not clamp to max {max_v}"
            );
        }

        // Viewport-aware clamping always preserves >= 300px center width & sibling minimums
        let huge = PaneLayout {
            deck_left_w: 340.0,
            deck_right_w: 520.0,
            deck_bottom_h: 280.0,
            studio_left_w: 360.0,
            studio_right_w: 520.0,
            studio_canvas_h: 440.0,
            studio_lua_h: 380.0,
            studio_palette_h: 320.0,
        };
        let narrow = huge.clamped_for_viewport(800.0, 560.0);
        assert!(narrow.deck_left_w + narrow.deck_right_w <= 800.0 - 300.0 - 28.0 + 1e-3);
        assert!(narrow.studio_left_w + narrow.studio_right_w <= 800.0 - 300.0 - 28.0 + 1e-3);
        assert!(narrow.deck_bottom_h <= 560.0 - 88.0 - 180.0 + 1e-3);
        assert!(narrow.studio_canvas_h <= 560.0 - 88.0 - 196.0 + 1e-3);
        assert!(narrow.studio_lua_h <= 560.0 - 88.0 - 160.0 + 1e-3);
        assert!(narrow.studio_palette_h <= 560.0 - 88.0 - 120.0 + 1e-3);

        // Multi-word active_label preserves spaces while stripping control chars
        let mut label = String::new();
        push_bounded_utf8(&mut label, "Mic Off\r\n", MAX_ACTIVE_LABEL_LEN, false);
        assert_eq!(label, "Mic Off");
    }
}
