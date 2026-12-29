//! Native GPU-accelerated GPUI Control Console (`docs/ARCHITECTURE.md` §8.3).
//!
//! Core `ControlConsole` entity state, `gpui-component` `InputState` subscriptions, non-blocking
//! background polling (including `GET /api/v1/live-state`), 50-step Undo/Redo, global keyboard
//! shortcuts, Deck & Studio mutations, and pure geometry/formatting helpers.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    App, ClipboardItem, Context, FocusHandle, Focusable as _, KeyDownEvent, MouseButton,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, Subscription, Task, Window, div, px,
    rgb,
};
use gpui_component::input::InputEvent;
use zeroize::{Zeroize as _, Zeroizing};

use crate::action_builder::{
    ActionDraft, ActionKindChoice, gpui_key_to_physical, volume_set_pct_to_wire,
    volume_step_pct_to_wire,
};
use crate::deck_ops::{
    MAX_GRID_COLS, MAX_GRID_ROWS, MIN_GRID_COLS, MIN_GRID_ROWS, TileStylePreset,
    WidgetStyleClipboard, add_basic_widget_at_cell, add_basic_widget_to_tab, add_tab,
    apply_tile_style_preset, collect_all_scene_ids, copy_node_style, copy_widget_style, delete_tab,
    delete_widget_from_tab, duplicate_tab, duplicate_widget_in_tab, find_grid_shrink_blockers,
    is_valid_identifier, move_or_swap_widget_to_cell, move_widget_to_tab, paste_node_style,
    paste_widget_into_tab, paste_widget_style, rename_tab, reset_widget_colors, set_default_tab,
    set_tab_target_id, toggle_tab_scope,
};
use crate::flasher::{
    DEFAULT_FLASH_BAUD, DetectedSerialPort, FirmwareImagePlan, FlashProgressEvent, FlashSegment,
    NVS_PARTITION_OFFSET, auto_detect_firmware_paths, build_nvs_auth_partition, decode_psk_hex,
    flash_firmware_blocking_with_hook, list_serial_ports, load_firmware_plan,
    load_firmware_plan_with_offset, mac_to_device_id,
};
use crate::history::UndoHistory;
use crate::hub_client::{
    ActiveTransport, CompositeNode, CompositeNodeKind, DEFAULT_PROFILE_ID,
    DeviceDisplayPowerConfig, DeviceSnapshot, HealthResponse, HubClient, HubClientError,
    HubPairingInfo, IconSpec, LatencyStats, LiveStateSnapshot, MAX_NODE_GAP_PX, MAX_NODE_GROW,
    MAX_NODE_H_PX, MAX_NODE_PAD_PX, MAX_NODE_W_PX, MAX_NODES_PER_COMPOSITE, MAX_PROFILE_NAME_LEN,
    MAX_RGB_COLOR, MAX_WIFI_PASS_LEN, MAX_WIFI_SSID_LEN, MetaWidgetSource, MetaWidgetTemplate,
    PowerTelemetry, ProfileSummary, ProvisionNetRequest, SceneDocument, SyncInstancesRequest,
    TabDef, TargetInfo, WidgetDef, WidgetKind, generate_lua_preview, sanitize_profile_slug,
    unique_profile_slug, validate_hub_wss_url, validate_profile_id, validate_provision_net_request,
};
use crate::icons::{
    HubIconAssetSource, ICON_DEFAULT_SIZE_PX, ICON_FETCH_BATCH_SIZE, ICON_MAX_SIZE_PX,
    ICON_MIN_SIZE_PX, ICON_PICKER_PAGE_STEP, IconPickerState, IconSlot,
    collect_referenced_icon_names,
};
use crate::inputs::ConsoleInputs;
use crate::presets::{
    collect_preset_icon_names, find_preset, instantiate_preset_at_cell, instantiate_preset_auto,
};
use crate::studio::{
    LivePreviewContext, ScrollbarDragState, StudioState, TreeDropMode, allocate_unique_template_id,
    compute_scroll_offset_from_drag, delete_node_subtree, duplicate_node_subtree, ensure_node_id,
    flip_container_direction, insert_node, insert_node_at, instantiate_meta_widget_at,
    instantiate_meta_widget_into_scene, is_builtin_id, is_grid_rect_open, move_node_sibling,
    reparent_or_reorder_node, reset_node_styling, set_node_gap, set_node_grow, set_node_h_px,
    set_node_pad, set_node_w_px, step_node_value, unwrap_container_node,
    widget_to_meta_widget_template, wrap_node_in_container,
};
use crate::theme::{
    ACCENT, BG_VOID, BORDER_SUBTLE, SEMANTIC_DANGER, SEMANTIC_LUA, SEMANTIC_SUCCESS, SEMANTIC_WARN,
    TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, apply_scene_theme_preset, parse_hex_rgb,
};
use crate::ui_displays::{DeviceSaveFeedback, profile_assignment_summary, profile_display_label};
use crate::ui_docs::DocsModalState;
use crate::ui_scripts::ScriptsModalState;
use crate::ui_updates::UpdatesModalState;
use crate::updater::{PERIODIC_CHECK_INTERVAL, STARTUP_CHECK_DELAY, update_disabled};

/// Background polling cadence (2 seconds, non-blocking via GPUI background executor).
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Default lease TTL in seconds for `Release COM` (5 minutes, matching `openplaten-hub`).
const RELEASE_SERIAL_TTL_SECS: u64 = 300;

/// Exact `1024:600` aspect-ratio deck canvas baseline dimensions (`640 / 375 == 1024 / 600`).
#[cfg(test)]
pub(crate) const DECK_CANVAS_W: f32 = 640.0;
#[cfg(test)]
pub(crate) const DECK_CANVAS_H: f32 = 375.0;

/// Grid dimension protocol upper bounds matching `crates/openplaten-hub/src/scene.rs` (`protocol/schema.cddl`).
pub(crate) const MAX_COLS_PER_TAB: u8 = MAX_GRID_COLS;
pub(crate) const MAX_ROWS_PER_TAB: u8 = MAX_GRID_ROWS;

/// Interactive UI grid dimension bounds (full protocol maximum: up to `16×12`).
pub const MIN_UI_COLS_PER_TAB: u8 = MIN_GRID_COLS;
pub const MAX_UI_COLS_PER_TAB: u8 = MAX_GRID_COLS;
pub const MIN_UI_ROWS_PER_TAB: u8 = MIN_GRID_ROWS;
pub const MAX_UI_ROWS_PER_TAB: u8 = MAX_GRID_ROWS;

/// Quick tab grid dimension presets (`(cols, rows)`).
pub const DECK_GRID_PRESETS: [(u8, u8); 6] = [(4, 3), (5, 4), (6, 4), (8, 4), (9, 5), (12, 8)];

/// Maximum byte length for a widget or node `active_label` text override.
const MAX_ACTIVE_LABEL_LEN: usize = 64;

/// Curated RGB color presets for quick widget styling in the inspector.
pub(crate) const COLOR_PRESETS: [(&str, u32); 7] = [
    ("Slate", 0x001E_293B),
    ("Cobalt", 0x0025_63EB),
    ("Cyan", 0x0008_91B2),
    ("Emerald", 0x0005_9669),
    ("Amber", 0x00B4_5309),
    ("Crimson", 0x0099_1B1B),
    ("Violet", 0x007C_3AED),
];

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
            deck_left_w: 214.0,
            deck_right_w: 364.0,
            deck_bottom_h: 128.0,
            studio_left_w: 224.0,
            studio_right_w: 356.0,
            studio_canvas_h: 232.0,
            studio_lua_h: 168.0,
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
    ///
    /// Upper bounds are intentionally unbounded (`4096px`) so panes can expand freely across
    /// ultrawide and high-res monitors; viewport clamping preserves only a small workable center.
    #[must_use]
    pub const fn bounds(axis: PaneSplitAxis) -> (f32, f32) {
        const UNBOUNDED_MAX: f32 = 4096.0;
        match axis {
            PaneSplitAxis::DeckLeft => (160.0, UNBOUNDED_MAX),
            PaneSplitAxis::DeckRight | PaneSplitAxis::StudioRight => (240.0, UNBOUNDED_MAX),
            PaneSplitAxis::DeckBottom => (96.0, UNBOUNDED_MAX),
            PaneSplitAxis::StudioLeft => (170.0, UNBOUNDED_MAX),
            PaneSplitAxis::StudioCanvas => (120.0, UNBOUNDED_MAX),
            PaneSplitAxis::StudioLua => (100.0, UNBOUNDED_MAX),
            PaneSplitAxis::StudioPalette => (110.0, UNBOUNDED_MAX),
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

    /// Return a viewport-clamped copy of `self` accounting for which side panes are open
    /// (`deck_sides = (left_open, right_open)`, `studio_sides = (left_open, right_open)`),
    /// leaving at least `200px` for the center column and `120px` for sibling vertical panes.
    #[must_use]
    pub fn clamped_for_viewport(
        self,
        vp_w: f32,
        vp_h: f32,
        deck_sides: (bool, bool),
        studio_sides: (bool, bool),
    ) -> Self {
        const MIN_CENTER_W: f32 = 200.0;
        const HORIZ_CHROME_PX: f32 = 28.0;
        const VERT_CHROME_PX: f32 = 88.0;

        let avail_side_w = (vp_w - HORIZ_CHROME_PX - MIN_CENTER_W).max(0.0);
        let (deck_left_w, deck_right_w) = Self::clamp_horiz_pair(
            self.deck_left_w,
            self.deck_right_w,
            PaneSplitAxis::DeckLeft,
            PaneSplitAxis::DeckRight,
            deck_sides,
            avail_side_w,
        );
        let (studio_left_w, studio_right_w) = Self::clamp_horiz_pair(
            self.studio_left_w,
            self.studio_right_w,
            PaneSplitAxis::StudioLeft,
            PaneSplitAxis::StudioRight,
            studio_sides,
            avail_side_w,
        );

        let body_h = (vp_h - VERT_CHROME_PX).max(160.0);
        Self {
            deck_left_w,
            deck_right_w,
            deck_bottom_h: Self::clamp_vertical(
                self.deck_bottom_h,
                PaneSplitAxis::DeckBottom,
                body_h,
                120.0,
                60.0,
            ),
            studio_left_w,
            studio_right_w,
            studio_canvas_h: Self::clamp_vertical(
                self.studio_canvas_h,
                PaneSplitAxis::StudioCanvas,
                body_h,
                120.0,
                80.0,
            ),
            studio_lua_h: Self::clamp_vertical(
                self.studio_lua_h,
                PaneSplitAxis::StudioLua,
                body_h,
                120.0,
                80.0,
            ),
            studio_palette_h: Self::clamp_vertical(
                self.studio_palette_h,
                PaneSplitAxis::StudioPalette,
                body_h,
                100.0,
                80.0,
            ),
        }
    }

    fn clamp_horiz_pair(
        left: f32,
        right: f32,
        left_axis: PaneSplitAxis,
        right_axis: PaneSplitAxis,
        sides_open: (bool, bool),
        base_avail_w: f32,
    ) -> (f32, f32) {
        const COLLAPSED_RAIL_W: f32 = 30.0;
        let (l_min, l_max) = Self::bounds(left_axis);
        let (r_min, r_max) = Self::bounds(right_axis);
        let mut l = left.clamp(l_min, l_max);
        let mut r = right.clamp(r_min, r_max);
        match sides_open {
            (true, true) => {
                let budget = base_avail_w.max(0.0);
                if l + r > budget {
                    let scale = budget / (l + r).max(1.0);
                    l = (l * scale).floor().max(0.0);
                    r = (budget - l).max(0.0);
                }
            }
            (true, false) => {
                let budget = (base_avail_w - COLLAPSED_RAIL_W).max(l_min.min(base_avail_w));
                l = l.min(budget.max(0.0));
            }
            (false, true) => {
                let budget = (base_avail_w - COLLAPSED_RAIL_W).max(r_min.min(base_avail_w));
                r = r.min(budget.max(0.0));
            }
            (false, false) => {}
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
        let (min_h, max_h) = Self::bounds(axis);
        let cap = (body_h - sibling_reserve).max(floor_cap).min(max_h);
        value.clamp(min_h.min(cap), cap)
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
pub(crate) struct DeckWidgetResizeState {
    pub widget_id: String,
    pub start_col_span: u8,
    pub start_row_span: u8,
    pub start_x: f32,
    pub start_y: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub gap: f32,
    pub max_col_span: u8,
    pub max_row_span: u8,
    pub pre_resize_snapshot: Option<SceneDocument>,
}

/// Progressive-disclosure panel & accordion visibility defaults.
///
/// Follows Operate-mode discipline: 80–90% essentials stay visible by default, while advanced
/// controls, bottom telemetry/USB provisioning drawer, grid-size popover, and Lua code drawer
/// start cleanly collapsed so the canvas has maximum breathing room.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceUiState {
    // Workspace sidebars & drawers
    pub(crate) deck_sidebar_open: bool,
    pub(crate) deck_inspector_open: bool,
    pub(crate) devices_drawer_open: bool,
    pub(crate) grid_popover_open: bool,
    pub(crate) studio_sidebar_open: bool,
    pub(crate) studio_inspector_open: bool,
    pub(crate) studio_lua_open: bool,

    // Deck Inspector collapsible accordions (advanced sections collapsed by default)
    pub(crate) deck_live_state_open: bool,
    pub(crate) deck_advanced_open: bool,

    // Studio Inspector collapsible accordions (advanced sections collapsed by default)
    pub(crate) studio_appearance_open: bool,
    pub(crate) studio_active_state_open: bool,
    pub(crate) studio_technical_open: bool,
}

impl Default for WorkspaceUiState {
    fn default() -> Self {
        Self {
            deck_sidebar_open: true,
            deck_inspector_open: true,
            devices_drawer_open: false,
            grid_popover_open: false,
            studio_sidebar_open: true,
            studio_inspector_open: true,
            studio_lua_open: false,
            deck_live_state_open: false,
            deck_advanced_open: false,
            studio_appearance_open: false,
            studio_active_state_open: false,
            studio_technical_open: false,
        }
    }
}

/// Target surface that triggered a floating right-click context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContextMenuTarget {
    DeckWidget { widget_id: String },
    DeckEmptyCell { col: u8, row: u8 },
    DeckTab { tab_id: String },
    StudioNode { node_idx: usize },
}

/// Active viewport-clamped floating context menu rendered at the root layer of [`ControlConsole`].
#[derive(Debug, Clone)]
pub(crate) struct ContextMenuState {
    pub(crate) pos: Point<Pixels>,
    pub(crate) target: ContextMenuTarget,
}

/// Unified window-wide pointer capture state (splitters, scrollbars, and Deck widget resize handle).
enum PointerDrag {
    Splitter(SplitterDragState),
    Scrollbar(ScrollbarDragState),
    DeckWidgetResize(DeckWidgetResizeState),
}

/// Connection health state displayed in the header pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionStatus {
    Connecting,
    Connected,
    AuthError,
    Offline,
}

impl ConnectionStatus {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::AuthError => "Auth Error",
            Self::Offline => "Offline",
        }
    }

    pub(crate) const fn dot_color(self) -> u32 {
        match self {
            Self::Connecting => ACCENT,
            Self::Connected => SEMANTIC_SUCCESS,
            Self::AuthError => SEMANTIC_DANGER,
            Self::Offline => SEMANTIC_WARN,
        }
    }

    pub(crate) const fn pill_bg_rgba(self) -> u32 {
        match self {
            Self::Connecting => 0x38bd_f81c,
            Self::Connected => 0x22c5_5e1c,
            Self::AuthError => 0xef44_4422,
            Self::Offline => 0xf59e_0b1c,
        }
    }
}

/// Top-level page selected in the navigation bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivePage {
    DeckConsole,
    Displays,
    MetaWidgetStudio,
}

/// Visual severity for the status banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BannerTone {
    Info,
    Success,
    Error,
}

/// Snapshot produced on a background executor thread during each poll cycle.
#[derive(Debug)]
struct PollSnapshot {
    editing_profile_id: String,
    health: Result<HealthResponse, HubClientError>,
    devices: Option<Vec<DeviceSnapshot>>,
    profiles: Option<Vec<ProfileSummary>>,
    targets: Option<(Option<String>, Vec<TargetInfo>)>,
    scene: Option<SceneDocument>,
    pairing: Option<HubPairingInfo>,
    meta_widgets: Option<Vec<MetaWidgetTemplate>>,
    live_state: Option<LiveStateSnapshot>,
}

/// Tracks concurrent background request flags cleanly without overlapping duplicate calls.
#[derive(Debug, Default)]
pub(crate) struct RequestState {
    periodic_poll: bool,
    manual_refresh: bool,
    pub(crate) mutation: bool,
}

/// Normalized keyboard action extracted from a GPUI [`KeyDownEvent`].
#[allow(dead_code)]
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
/// `wifi_pass` is held strictly inside [`Zeroizing<String>`], redacted in `Debug`, and zeroized
/// & cleared immediately upon clicking Provision.
pub(crate) struct ProvisionFormState {
    pub(crate) wifi_ssid: String,
    pub(crate) wifi_pass: Zeroizing<String>,
    pub(crate) hub_wss_url: String,
    pub(crate) wss_url_custom: bool,
    pub(crate) selected_usb_device_id: Option<String>,
    pub(crate) submitting: bool,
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
    fn new() -> Self {
        Self {
            wifi_ssid: String::new(),
            wifi_pass: Zeroizing::new(String::new()),
            hub_wss_url: String::new(),
            wss_url_custom: false,
            selected_usb_device_id: None,
            submitting: false,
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

/// Active lifecycle phase for the native ESP32-S3 firmware flasher modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlashPhase {
    Idle,
    ReleasingSerial,
    Connecting,
    Pairing,
    Flashing,
    Resetting,
    ReclaimingSerial,
    Succeeded,
    Failed,
}

/// Interactive state for the native pure-Rust ESP32-S3 firmware flasher modal.
pub(crate) struct FlashModalState {
    pub(crate) open: bool,
    pub(crate) ports: Vec<DetectedSerialPort>,
    pub(crate) selected_port: Option<String>,
    pub(crate) detected_builds: Vec<PathBuf>,
    pub(crate) firmware_path: String,
    pub(crate) single_bin_offset_override: Option<(PathBuf, u32)>,
    pub(crate) parsed_plan: Option<Result<FirmwareImagePlan, String>>,
    pub(crate) baud: u32,
    pub auto_pair_new_device: bool,
    pub(crate) phase: FlashPhase,
    pub(crate) chip_badge: Option<String>,
    pub(crate) current_segment_label: Option<String>,
    pub(crate) current_segment_idx: usize,
    pub(crate) total_segments: usize,
    pub(crate) bytes_written_before_segment: usize,
    pub(crate) current_segment_written: usize,
    pub(crate) total_bytes: usize,
    pub(crate) last_progress_fraction: f32,
    pub(crate) logs: Vec<String>,
    pub(crate) error_message: Option<String>,
    pub(crate) last_elapsed_ms: Option<u64>,
    pub(crate) poll_task: Option<Task<()>>,
}

impl FlashModalState {
    fn new() -> Self {
        Self {
            open: false,
            ports: Vec::new(),
            selected_port: None,
            detected_builds: Vec::new(),
            firmware_path: String::new(),
            single_bin_offset_override: None,
            parsed_plan: None,
            baud: DEFAULT_FLASH_BAUD,
            auto_pair_new_device: true,
            phase: FlashPhase::Idle,
            chip_badge: None,
            current_segment_label: None,
            current_segment_idx: 0,
            total_segments: 0,
            bytes_written_before_segment: 0,
            current_segment_written: 0,
            total_bytes: 0,
            last_progress_fraction: 0.0,
            logs: Vec::new(),
            error_message: None,
            last_elapsed_ms: None,
            poll_task: None,
        }
    }

    pub(crate) const fn is_active(&self) -> bool {
        matches!(
            self.phase,
            FlashPhase::ReleasingSerial
                | FlashPhase::Connecting
                | FlashPhase::Pairing
                | FlashPhase::Flashing
                | FlashPhase::Resetting
                | FlashPhase::ReclaimingSerial
        )
    }

    pub(crate) fn progress_fraction(&self) -> f32 {
        match self.phase {
            FlashPhase::Idle => 0.0,
            FlashPhase::ReleasingSerial => 0.04,
            FlashPhase::Connecting => 0.09,
            FlashPhase::Pairing => 0.11,
            FlashPhase::Flashing => {
                let total = self.total_bytes.max(1);
                let done =
                    (self.bytes_written_before_segment + self.current_segment_written).min(total);
                let ratio = (done as f32) / (total as f32);
                (0.12 + ratio * 0.82).clamp(0.12, 0.94)
            }
            FlashPhase::Resetting => 0.96,
            FlashPhase::ReclaimingSerial => 0.98,
            FlashPhase::Succeeded => 1.0,
            FlashPhase::Failed => self.last_progress_fraction.clamp(0.0, 1.0),
        }
    }

    pub(crate) fn phase_label(&self) -> String {
        match self.phase {
            FlashPhase::Idle => "Ready to flash".to_owned(),
            FlashPhase::ReleasingSerial => "Releasing COM port from openplaten-hub...".to_owned(),
            FlashPhase::Connecting => "Connecting to ESP32-S3 bootloader...".to_owned(),
            FlashPhase::Pairing => "Auto-pairing new device with openplaten-hub...".to_owned(),
            FlashPhase::Flashing => {
                if let Some(ref seg) = self.current_segment_label {
                    format!(
                        "Flashing segment {}/{}: {seg}",
                        self.current_segment_idx + 1,
                        self.total_segments.max(1)
                    )
                } else {
                    "Flashing firmware segments...".to_owned()
                }
            }
            FlashPhase::Resetting => "Hard-resetting ESP32-S3...".to_owned(),
            FlashPhase::ReclaimingSerial => "Reclaiming COM port in openplaten-hub...".to_owned(),
            FlashPhase::Succeeded => {
                if let Some(ms) = self.last_elapsed_ms {
                    format!("Flash complete in {:.1}s", (ms as f64) / 1000.0)
                } else {
                    "Flash complete".to_owned()
                }
            }
            FlashPhase::Failed => "Flash failed".to_owned(),
        }
    }

    fn push_log(&mut self, line: impl Into<String>) {
        self.logs.push(line.into());
        if self.logs.len() > 5 {
            let excess = self.logs.len() - 5;
            self.logs.drain(0..excess);
        }
    }
}

/// Root GPUI view entity for the `OpenPlaten` native Control Console.
#[allow(clippy::struct_excessive_bools)]
pub struct ControlConsole {
    pub(crate) client: HubClient,
    pub(crate) asset_source: HubIconAssetSource,
    pub(crate) root_focus: FocusHandle,
    pub(crate) inputs: ConsoleInputs,
    _input_subs: Vec<Subscription>,
    syncing_inputs: bool,
    pub(crate) inputs_sync_needed: bool,
    inputs_force_sync_needed: bool,
    prov_wss_url_sync_needed: bool,
    pub(crate) focus_root_needed: bool,
    pub(crate) active_page: ActivePage,
    pub(crate) status: ConnectionStatus,
    pub(crate) health: Option<HealthResponse>,
    pub(crate) devices: Vec<DeviceSnapshot>,
    pub(crate) targets: Vec<TargetInfo>,
    pub(crate) active_target: Option<String>,
    pub(crate) scene: Option<SceneDocument>,
    server_scene: Option<SceneDocument>,
    pub(crate) scene_dirty: bool,
    scene_edit_gen: u64,
    poll_epoch: u64,
    pub(crate) pairing: Option<HubPairingInfo>,
    pub(crate) pairing_expanded: bool,
    pub(crate) provision: ProvisionFormState,
    pub(crate) flash_modal: FlashModalState,
    pub(crate) scripts_modal: ScriptsModalState,
    pub(crate) docs_modal: DocsModalState,
    pub(crate) updates_modal: UpdatesModalState,
    pub(crate) active_tab_id: Option<String>,
    pub(crate) selected_widget_id: Option<String>,
    pub(crate) preview_active: bool,
    pub(crate) live_state: Option<LiveStateSnapshot>,
    pub(crate) live_preview_enabled: bool,
    pub(crate) action_draft: ActionDraft,
    pub(crate) action_builder_open: bool,
    pub(crate) action_search_query: String,
    pub(crate) action_advanced_open: bool,
    pub(crate) hotkey_capture_active: bool,
    pub(crate) hotkey_manual_open: bool,
    pub(crate) binding_picker_open: bool,
    pub(crate) tab_editor_open: bool,
    pub(crate) deck_library_query: String,
    pub(crate) deck_presets_open: bool,
    pub(crate) deck_composites_open: bool,
    pub(crate) deck_saved_tiles_open: bool,
    pub(crate) deck_basic_shapes_open: bool,
    pub(crate) auto_sync_enabled: bool,
    pub(crate) auto_sync_pending: bool,
    auto_sync_task: Option<Task<()>>,
    pub(crate) theme_popover_open: bool,
    pub(crate) deck_hover_cell: Option<(u8, u8)>,
    /// Active drag footprint metadata `(Option<widget_id>, col_span, row_span)` for full-footprint ghost.
    pub(crate) deck_active_drag: Option<(Option<String>, u8, u8)>,
    pub(crate) deck_drag_grab_offset: (u8, u8),
    pub(crate) shrink_blockers: Vec<String>,
    pub(crate) deck_history: UndoHistory<SceneDocument>,
    pub(crate) studio_history: UndoHistory<MetaWidgetTemplate>,
    pub(crate) icon_picker: IconPickerState,
    pub(crate) pane_layout: PaneLayout,
    pointer_drag: Option<PointerDrag>,
    pub(crate) deck_sidebar_scroll: ScrollHandle,
    pub(crate) deck_inspector_scroll: ScrollHandle,
    pub(crate) deck_devices_scroll: ScrollHandle,
    pub(crate) displays_scroll: ScrollHandle,
    pub(crate) profiles: Vec<ProfileSummary>,
    pub(crate) editing_profile_id: String,
    pub(crate) profile_popover_open: bool,
    pub(crate) pending_profile_switch: Option<String>,
    pub(crate) new_profile_form_open: bool,
    pub(crate) new_profile_name: String,
    pub(crate) new_profile_clone_from: String,
    pub(crate) new_profile_error: Option<String>,
    pub(crate) confirm_delete_profile_id: Option<String>,
    pub(crate) device_save_feedback: BTreeMap<String, DeviceSaveFeedback>,
    pub(crate) studio: StudioState,
    studio_edit_gen: u64,
    pub(crate) workspace_ui: WorkspaceUiState,
    pub(crate) context_menu: Option<ContextMenuState>,
    pub(crate) style_clipboard: Option<WidgetStyleClipboard>,
    pub(crate) widget_clipboard: Option<(WidgetDef, BTreeMap<String, serde_json::Value>)>,
    lua_sync_needed: bool,
    lua_force_sync_needed: bool,
    lua_eval_task: Option<Task<()>>,
    pub(crate) banner: Option<(BannerTone, String)>,
    pub(crate) in_flight: RequestState,
    _poll_task: Task<()>,
    _update_task: Option<Task<()>>,
}

impl ControlConsole {
    /// Construct a new [`ControlConsole`] entity, wire all `gpui-component` [`InputState`]
    /// subscriptions, and start its non-blocking 2s background poller.
    #[allow(clippy::too_many_lines)]
    pub fn new(
        client: HubClient,
        asset_source: HubIconAssetSource,
        window: &mut Window,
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
                    Some((view.poll_epoch, view.editing_profile_id.clone()))
                });

                let Ok(maybe_start) = start_info else {
                    break;
                };

                if let Some((started_epoch, profile_id)) = maybe_start {
                    let c = poll_client.clone();
                    let snapshot = cx
                        .background_executor()
                        .spawn(async move { fetch_poll_snapshot(&c, &profile_id) })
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

        let update_task = (!update_disabled()).then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(STARTUP_CHECK_DELAY).await;
                loop {
                    let ok = this
                        .update(cx, |view, cx| {
                            view.trigger_update_check(false, cx);
                        })
                        .is_ok();
                    if !ok {
                        break;
                    }
                    cx.background_executor()
                        .timer(PERIODIC_CHECK_INTERVAL)
                        .await;
                }
            })
        });

        let root_focus = cx.focus_handle();
        window.focus(&root_focus, cx);
        let inputs = ConsoleInputs::new(window, cx);
        let subs = Self::subscribe_all_inputs(&inputs, window, cx);
        let icon_picker = IconPickerState::new(cx);

        Self {
            client,
            asset_source,
            root_focus,
            inputs,
            _input_subs: subs,
            syncing_inputs: false,
            inputs_sync_needed: true,
            inputs_force_sync_needed: false,
            prov_wss_url_sync_needed: false,
            focus_root_needed: false,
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
            provision: ProvisionFormState::new(),
            flash_modal: FlashModalState::new(),
            scripts_modal: ScriptsModalState::new(),
            docs_modal: DocsModalState::new(),
            updates_modal: UpdatesModalState::new(),
            active_tab_id: None,
            selected_widget_id: None,
            preview_active: false,
            live_state: None,
            live_preview_enabled: true,
            action_draft: ActionDraft::default(),
            action_builder_open: false,
            action_search_query: String::new(),
            action_advanced_open: false,
            hotkey_capture_active: false,
            hotkey_manual_open: false,
            binding_picker_open: false,
            tab_editor_open: false,
            deck_library_query: String::new(),
            deck_presets_open: true,
            deck_composites_open: true,
            deck_saved_tiles_open: true,
            deck_basic_shapes_open: false,
            auto_sync_enabled: true,
            auto_sync_pending: false,
            auto_sync_task: None,
            theme_popover_open: false,
            deck_hover_cell: None,
            deck_active_drag: None,
            deck_drag_grab_offset: (0, 0),
            shrink_blockers: Vec::new(),
            deck_history: UndoHistory::default(),
            studio_history: UndoHistory::default(),
            icon_picker,
            pane_layout: PaneLayout::default(),
            pointer_drag: None,
            deck_sidebar_scroll: ScrollHandle::new(),
            deck_inspector_scroll: ScrollHandle::new(),
            deck_devices_scroll: ScrollHandle::new(),
            displays_scroll: ScrollHandle::new(),
            profiles: Vec::new(),
            editing_profile_id: DEFAULT_PROFILE_ID.to_owned(),
            profile_popover_open: false,
            pending_profile_switch: None,
            new_profile_form_open: false,
            new_profile_name: String::new(),
            new_profile_clone_from: DEFAULT_PROFILE_ID.to_owned(),
            new_profile_error: None,
            confirm_delete_profile_id: None,
            device_save_feedback: BTreeMap::new(),
            studio: StudioState::new(),
            studio_edit_gen: 0,
            workspace_ui: WorkspaceUiState::default(),
            context_menu: None,
            style_clipboard: None,
            widget_clipboard: None,
            lua_sync_needed: true,
            lua_force_sync_needed: false,
            lua_eval_task: None,
            banner: Some((BannerTone::Info, initial_banner)),
            in_flight: RequestState::default(),
            _poll_task: poll_task,
            _update_task: update_task,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn subscribe_all_inputs(
        inputs: &ConsoleInputs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let mut subs = Vec::new();

        // --- Deck Widget Inputs ---
        subs.push(cx.subscribe_in(
            &inputs.widget_label,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let val = state.read(cx).value().to_string();
                    if view.selected_widget().is_some_and(|w| w.label != val) {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.label = val;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_sublabel,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let val = state.read(cx).value().to_string();
                    let next = if val.is_empty() {
                        None
                    } else {
                        Some(val.clone())
                    };
                    if view
                        .selected_widget()
                        .is_some_and(|w| w.sublabel.as_deref().unwrap_or("") != val.as_str())
                    {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.sublabel = next;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_id,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let candidate = state.read(cx).value().trim().to_owned();
                    view.deck_commit_widget_id(&candidate, window, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_active_label,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let raw = state.read(cx).value().to_string();
                    let mut clamped = String::new();
                    push_bounded_utf8(&mut clamped, &raw, MAX_ACTIVE_LABEL_LEN, false);
                    let next = if clamped.is_empty() {
                        None
                    } else {
                        Some(clamped.clone())
                    };
                    if view.selected_widget().is_some_and(|w| {
                        w.active_label.as_deref().unwrap_or("") != clamped.as_str()
                    }) {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.active_label = next;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_bg_hex,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().to_string();
                    let parsed = if raw.trim().is_empty() {
                        Some(None)
                    } else {
                        parse_hex_rgb(&raw).map(Some)
                    };
                    if let Some(next) = parsed
                        && view.selected_widget().is_some_and(|w| w.bg_rgb != next)
                    {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.bg_rgb = next;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_fg_hex,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().to_string();
                    let parsed = if raw.trim().is_empty() {
                        Some(None)
                    } else {
                        parse_hex_rgb(&raw).map(Some)
                    };
                    if let Some(next) = parsed
                        && view.selected_widget().is_some_and(|w| w.fg_rgb != next)
                    {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.fg_rgb = next;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_border_hex,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().to_string();
                    let parsed = if raw.trim().is_empty() {
                        Some(None)
                    } else {
                        parse_hex_rgb(&raw).map(Some)
                    };
                    if let Some(next) = parsed
                        && view.selected_widget().is_some_and(|w| w.border_rgb != next)
                    {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.border_rgb = next;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.widget_bind,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        None
                    } else {
                        Some(raw.clone())
                    };
                    if view
                        .selected_widget()
                        .is_some_and(|w| w.bind.as_deref().unwrap_or("") != raw.as_str())
                    {
                        view.record_deck_undo();
                        if let Some(w) = view.selected_widget_mut() {
                            w.bind = next;
                            view.mark_scene_dirty(cx);
                        }
                        cx.notify();
                    }
                }
            },
        ));

        // --- Studio Template Metadata Inputs ---
        subs.push(cx.subscribe_in(
            &inputs.tpl_name,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let val = state.read(cx).value().to_string();
                    if view.studio.draft.name != val {
                        view.record_studio_undo();
                        view.studio.draft.name = val;
                        view.mark_studio_dirty();
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.tpl_id,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = state.read(cx).value().trim().to_owned();
                    if raw != view.studio.draft.id {
                        if is_valid_identifier(&raw) {
                            view.record_studio_undo();
                            view.studio.draft.id = raw;
                            view.mark_studio_dirty();
                        } else {
                            view.set_banner(
                                BannerTone::Error,
                                "Template ID must be 1..=64 ASCII letters, digits, `_`, or `-`",
                            );
                            view.syncing_inputs = true;
                            view.inputs
                                .sync_template(&view.studio.draft, true, window, cx);
                            view.syncing_inputs = false;
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.tpl_desc,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let val = state.read(cx).value().to_string();
                    if view.studio.draft.description != val {
                        view.record_studio_undo();
                        view.studio.draft.description = val;
                        view.mark_studio_dirty();
                        cx.notify();
                    }
                }
            },
        ));

        // --- Studio Node Inputs ---
        subs.push(cx.subscribe_in(
            &inputs.node_text,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let raw = state.read(cx).value().to_string();
                    let next = if raw.is_empty() {
                        None
                    } else {
                        Some(raw.clone())
                    };
                    let idx = view.studio.selected_node_idx;
                    if view
                        .studio
                        .draft
                        .nodes
                        .get(idx)
                        .is_some_and(|n| n.text.as_deref().unwrap_or("") != raw.as_str())
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.text = next;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_id,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let candidate = state.read(cx).value().trim().to_owned();
                    view.studio_commit_node_id(&candidate, window, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_active_label,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let raw = state.read(cx).value().to_string();
                    let mut clamped = String::new();
                    push_bounded_utf8(&mut clamped, &raw, MAX_ACTIVE_LABEL_LEN, false);
                    let next = if clamped.is_empty() {
                        None
                    } else {
                        Some(clamped.clone())
                    };
                    let idx = view.studio.selected_node_idx;
                    if view.studio.draft.nodes.get(idx).is_some_and(|n| {
                        n.active_label.as_deref().unwrap_or("") != clamped.as_str()
                    }) {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.active_label = next;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        // Numeric Studio node inputs
        subs.push(cx.subscribe_in(
            &inputs.node_w_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u16>().ok().map(|v| {
                            if v == 0 {
                                None
                            } else {
                                Some(v.min(MAX_NODE_W_PX))
                            }
                        })
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.w_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            set_node_w_px(n, val);
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_h_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u16>().ok().map(|v| {
                            if v == 0 {
                                None
                            } else {
                                Some(v.min(MAX_NODE_H_PX))
                            }
                        })
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.h_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            set_node_h_px(n, val);
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_grow,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u8>().ok().map(|v| Some(v.min(MAX_NODE_GROW)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.grow != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            set_node_grow(n, val);
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_gap_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u16>()
                            .ok()
                            .map(|v| Some(v.min(MAX_NODE_GAP_PX)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.gap_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            set_node_gap(n, val);
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_pad_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u16>()
                            .ok()
                            .map(|v| Some(v.min(MAX_NODE_PAD_PX)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.pad_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            set_node_pad(n, val);
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_pad_x_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u8>().ok().map(|v| Some(v.min(64)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.pad_x_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.pad_x_px = val;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_pad_y_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u8>().ok().map(|v| Some(v.min(64)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.pad_y_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.pad_y_px = val;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_radius_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u8>().ok().map(|v| Some(v.min(64)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.radius_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.radius_px = val;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_border_px,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<u8>().ok().map(|v| Some(v.min(8)))
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.border_px != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.border_px = val;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_min_val,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<i32>().ok().map(Some)
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.min_value != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.min_value = val;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_max_val,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        Some(None)
                    } else {
                        raw.parse::<i32>().ok().map(Some)
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(val) = next
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.max_value != val)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.max_value = val;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_bg_hex,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().to_string();
                    let parsed = if raw.trim().is_empty() {
                        Some(None)
                    } else {
                        parse_hex_rgb(&raw).map(Some)
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(next) = parsed
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.bg_rgb != next)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.bg_rgb = next;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_fg_hex,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().to_string();
                    let parsed = if raw.trim().is_empty() {
                        Some(None)
                    } else {
                        parse_hex_rgb(&raw).map(Some)
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(next) = parsed
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.fg_rgb != next)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.fg_rgb = next;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_border_hex,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs
                    || (matches!(ev, InputEvent::Change)
                        && !state.read(cx).focus_handle(cx).is_focused(window))
                {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let raw = state.read(cx).value().to_string();
                    let parsed = if raw.trim().is_empty() {
                        Some(None)
                    } else {
                        parse_hex_rgb(&raw).map(Some)
                    };
                    let idx = view.studio.selected_node_idx;
                    if let Some(next) = parsed
                        && view
                            .studio
                            .draft
                            .nodes
                            .get(idx)
                            .is_some_and(|n| n.border_rgb != next)
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.border_rgb = next;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.node_bind,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let raw = state.read(cx).value().trim().to_owned();
                    let next = if raw.is_empty() {
                        None
                    } else {
                        Some(raw.clone())
                    };
                    let idx = view.studio.selected_node_idx;
                    if view
                        .studio
                        .draft
                        .nodes
                        .get(idx)
                        .is_some_and(|n| n.bind.as_deref().unwrap_or("") != raw.as_str())
                    {
                        view.record_studio_undo();
                        if let Some(n) = view.studio.draft.nodes.get_mut(idx) {
                            n.bind = next;
                            view.mark_studio_dirty();
                        }
                        cx.notify();
                    }
                }
            },
        ));

        // --- Action Builder Inputs ---
        subs.push(cx.subscribe_in(
            &inputs.action_search,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.action_search_query = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.action_primary,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.action_draft.primary = state.read(cx).value().to_string();
                } else if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    view.action_draft.primary = state.read(cx).value().to_string();
                    view.apply_current_action_draft(cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.action_secondary,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.action_draft.secondary = state.read(cx).value().to_string();
                } else if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    view.action_draft.secondary = state.read(cx).value().to_string();
                    view.apply_current_action_draft(cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.action_number,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::PressEnter { .. } | InputEvent::Blur
                ) && let Ok(n) = state.read(cx).value().trim().parse::<i32>()
                {
                    view.action_draft.number = match view.action_draft.kind {
                        ActionKindChoice::VolumeStep => volume_step_pct_to_wire(n),
                        ActionKindChoice::VolumeSet => volume_set_pct_to_wire(n),
                        _ => n,
                    };
                    if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        view.apply_current_action_draft(cx);
                    }
                }
            },
        ));

        // --- Deck Left Library Search Input ---
        subs.push(cx.subscribe_in(
            &inputs.library_search,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.deck_library_query = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));

        // --- Icon Picker Search Input ---
        subs.push(cx.subscribe_in(
            &inputs.icon_search,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.icon_picker.query = state.read(cx).value().to_string();
                    view.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
                    view.prefetch_visible_icons(cx);
                    cx.notify();
                }
            },
        ));

        // --- ProvisionNet Inputs ---
        subs.push(cx.subscribe_in(
            &inputs.prov_ssid,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.provision.wifi_ssid = state.read(cx).value().to_string();
                    cx.notify();
                } else if matches!(ev, InputEvent::PressEnter { .. }) {
                    view.submit_provision_net(window, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.prov_pass,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.provision.wifi_pass = Zeroizing::new(state.read(cx).value().to_string());
                    cx.notify();
                } else if matches!(ev, InputEvent::PressEnter { .. }) {
                    view.submit_provision_net(window, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.prov_wss_url,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    if !state.read(cx).focus_handle(cx).is_focused(window) {
                        return;
                    }
                    view.provision.hub_wss_url = state.read(cx).value().to_string();
                    view.provision.wss_url_custom = true;
                    cx.notify();
                } else if matches!(ev, InputEvent::PressEnter { .. }) {
                    view.submit_provision_net(window, cx);
                }
            },
        ));

        // --- Native ESP32-S3 Firmware Flasher Path Input ---
        subs.push(cx.subscribe_in(
            &inputs.flash_path,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs || view.flash_modal.is_active() {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let val = state.read(cx).value().to_string();
                    view.flash_set_firmware_path_text(val, cx);
                }
            },
        ));

        // --- Studio Lua 5.4 Interactive Code Editor ---
        subs.push(cx.subscribe_in(
            &inputs.lua_editor,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let code = state.read(cx).value().to_string();
                    view.on_lua_editor_changed(code, cx);
                }
            },
        ));

        // --- Modular Lua Script Editor Modal (T1-8a) ---
        subs.push(cx.subscribe_in(
            &inputs.script_editor,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change)
                    && state.read(cx).focus_handle(cx).is_focused(window)
                {
                    let code = state.read(cx).value().to_string();
                    view.on_script_editor_changed(&code, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.script_new_name,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                match ev {
                    InputEvent::Change => {
                        view.scripts_modal.new_component_name = state.read(cx).value().to_string();
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        view.scripts_create_component(cx);
                    }
                    _ => {}
                }
            },
        ));

        // --- Docs Reference Modal Search (T1-8b) ---
        subs.push(cx.subscribe_in(
            &inputs.docs_search,
            window,
            |view, state, ev: &InputEvent, _, cx| {
                if view.syncing_inputs {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    view.docs_modal.search_query = state.read(cx).value().to_string();
                    view.docs_modal
                        .scroll
                        .set_offset(gpui::point(px(0.0), px(0.0)));
                    cx.notify();
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &inputs.profile_name,
            window,
            |view, state, ev: &InputEvent, window, cx| {
                if view.syncing_inputs {
                    return;
                }
                match ev {
                    InputEvent::Change => {
                        view.new_profile_name = state.read(cx).value().to_string();
                        view.new_profile_error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        view.submit_new_profile_form(window, cx);
                    }
                    _ => {}
                }
            },
        ));

        subs
    }

    // --- Input Synchronization ---

    pub(crate) fn sync_action_inputs_now(
        &mut self,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.syncing_inputs = true;
        self.inputs
            .sync_action(&self.action_draft, force, window, cx);
        self.syncing_inputs = false;
    }

    fn sync_prov_wss_url_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prov_wss_url_sync_needed = false;
        if !self.provision.wss_url_custom {
            let url = self.provision.hub_wss_url.clone();
            if self.inputs.prov_wss_url.read(cx).value().as_ref() != url.as_str() {
                self.syncing_inputs = true;
                self.inputs.prov_wss_url.update(cx, |s, cx| {
                    s.set_value(url, window, cx);
                });
                self.syncing_inputs = false;
            }
        }
    }

    fn sync_all_inputs_now(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.inputs_sync_needed = false;
        self.inputs_force_sync_needed = false;
        self.prov_wss_url_sync_needed = false;
        self.syncing_inputs = true;
        let sel_widget = self.selected_widget().cloned();
        let act_tab = self.active_tab().cloned();
        self.inputs
            .sync_widget(sel_widget.as_ref(), force, window, cx);
        self.inputs.sync_tab(act_tab.as_ref(), force, window, cx);
        self.inputs
            .sync_template(&self.studio.draft, force, window, cx);
        let sel_node = self
            .studio
            .draft
            .nodes
            .get(self.studio.selected_node_idx)
            .cloned();
        self.inputs.sync_node(sel_node.as_ref(), force, window, cx);
        self.reload_action_draft_from_selection();
        self.inputs
            .sync_action(&self.action_draft, force, window, cx);

        if !self.provision.wss_url_custom {
            let url = self.provision.hub_wss_url.clone();
            if self.inputs.prov_wss_url.read(cx).value().as_ref() != url.as_str() {
                self.inputs.prov_wss_url.update(cx, |s, cx| {
                    s.set_value(url, window, cx);
                });
            }
        }
        if !self.studio.lua_user_edited || self.lua_force_sync_needed {
            self.lua_sync_needed = false;
            self.lua_force_sync_needed = false;
            let lua_src = generate_lua_preview(&self.studio.draft);
            self.inputs.sync_lua_editor(lua_src, force, window, cx);
        }
        self.syncing_inputs = false;
    }

    fn sync_lua_editor_now(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.lua_sync_needed = false;
        self.lua_force_sync_needed = false;
        if self.studio.lua_user_edited && !force {
            return;
        }
        self.syncing_inputs = true;
        let lua_src = generate_lua_preview(&self.studio.draft);
        self.inputs.sync_lua_editor(lua_src, force, window, cx);
        self.syncing_inputs = false;
    }

    fn reload_action_draft_from_selection(&mut self) {
        let act = match self.active_page {
            ActivePage::DeckConsole => self
                .scene
                .as_ref()
                .zip(self.selected_widget_id.as_deref())
                .and_then(|(s, wid)| s.actions.get(wid)),
            ActivePage::MetaWidgetStudio => self
                .studio
                .draft
                .nodes
                .get(self.studio.selected_node_idx)
                .and_then(|n| n.id.as_deref())
                .and_then(|id| self.studio.draft.default_actions.get(id)),
            ActivePage::Displays => None,
        };
        self.action_draft = ActionDraft::from_json(act);
    }

    // --- Background Polling Snapshot Application ---

    #[allow(clippy::too_many_lines)]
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

                if let Some(live) = snapshot.live_state {
                    self.live_state = Some(live);
                }

                if is_current_epoch {
                    if let Some(devices) = snapshot.devices {
                        self.devices = devices;
                        reconcile_usb_device_selection(
                            &mut self.provision.selected_usb_device_id,
                            &self.devices,
                        );
                        self.refresh_update_evaluation();
                    }
                    if let Some(profiles) = snapshot.profiles {
                        let editing_still_exists =
                            profiles.iter().any(|p| p.id == self.editing_profile_id);
                        self.profiles = profiles;
                        if !editing_still_exists && self.editing_profile_id != DEFAULT_PROFILE_ID {
                            DEFAULT_PROFILE_ID.clone_into(&mut self.editing_profile_id);
                            self.scene_dirty = false;
                            self.auto_sync_task = None;
                            self.auto_sync_pending = false;
                            self.set_banner(
                                BannerTone::Info,
                                "Active layout profile was removed — switched back to Default",
                            );
                            self.trigger_refresh(cx);
                        }
                    }
                    if let Some((active_target, targets)) = snapshot.targets {
                        self.active_target = active_target;
                        self.targets = targets;
                    }
                    if snapshot.editing_profile_id == self.editing_profile_id
                        && let Some(scene) = snapshot.scene
                    {
                        self.server_scene = Some(scene.clone());
                        if (!self.scene_dirty || self.scene.is_none())
                            && self.scene.as_ref() != Some(&scene)
                        {
                            self.scene = Some(scene);
                            self.reconcile_selection();
                            self.inputs_sync_needed = true;
                        }
                    }
                    if let Some(templates) = snapshot.meta_widgets {
                        let prev_draft = self.studio.draft.clone();
                        self.studio.sync_library(templates);
                        if !self.studio.dirty && self.studio.draft != prev_draft {
                            self.inputs_sync_needed = true;
                            if !self.studio.lua_user_edited {
                                self.lua_sync_needed = true;
                            }
                        }
                    }
                }
                if let Some(pairing) = snapshot.pairing {
                    let prev_suggested = self
                        .pairing
                        .as_ref()
                        .and_then(|p| p.suggested_wss_urls.first())
                        .cloned();
                    let next_suggested = pairing.suggested_wss_urls.first().cloned();
                    self.pairing = Some(pairing);
                    if !self.provision.wss_url_custom && prev_suggested != next_suggested {
                        self.provision.sync_from_pairing(self.pairing.as_ref());
                        self.prov_wss_url_sync_needed = true;
                    }
                }

                if !self.icon_picker.catalog_loaded && !self.icon_picker.catalog_fetching {
                    self.fetch_icon_catalog(cx);
                }
                self.prefetch_visible_icons(cx);

                if is_manual {
                    self.set_banner(BannerTone::Success, "Refreshed state from openplaten-hub");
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

    fn prefetch_visible_icons(&mut self, cx: &mut Context<Self>) {
        if self.status != ConnectionStatus::Connected {
            return;
        }
        let mut wanted = collect_referenced_icon_names(self.scene.as_ref(), &self.studio.draft);
        wanted.extend(collect_preset_icon_names());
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
                    view.prefetch_visible_icons(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // --- Undo / Redo & Global Keyboard Shortcuts ---

    fn record_deck_undo(&mut self) {
        if let Some(ref scene) = self.scene {
            self.deck_history.push_snapshot(scene.clone());
        }
    }

    fn record_studio_undo(&mut self) {
        self.studio_history.push_snapshot(self.studio.draft.clone());
    }

    pub(crate) fn trigger_undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_page {
            ActivePage::DeckConsole => {
                if let Some(cur) = self.scene.clone()
                    && let Some(prev) = self.deck_history.undo(cur)
                {
                    self.scene = Some(prev);
                    self.mark_scene_dirty(cx);
                    self.reconcile_selection();
                    self.sync_all_inputs_now(true, window, cx);
                    self.set_banner(BannerTone::Info, "Undid last Deck Console edit");
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                let cur = self.studio.draft.clone();
                if let Some(prev) = self.studio_history.undo(cur) {
                    self.studio.draft = prev;
                    self.studio.clamp_selected_node();
                    self.mark_studio_dirty();
                    self.sync_all_inputs_now(true, window, cx);
                    self.set_banner(BannerTone::Info, "Undid last Studio edit");
                    cx.notify();
                }
            }
            ActivePage::Displays => {}
        }
    }

    pub(crate) fn trigger_redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_page {
            ActivePage::DeckConsole => {
                if let Some(cur) = self.scene.clone()
                    && let Some(next) = self.deck_history.redo(cur)
                {
                    self.scene = Some(next);
                    self.mark_scene_dirty(cx);
                    self.reconcile_selection();
                    self.sync_all_inputs_now(true, window, cx);
                    self.set_banner(BannerTone::Info, "Redid Deck Console edit");
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                let cur = self.studio.draft.clone();
                if let Some(next) = self.studio_history.redo(cur) {
                    self.studio.draft = next;
                    self.studio.clamp_selected_node();
                    self.mark_studio_dirty();
                    self.sync_all_inputs_now(true, window, cx);
                    self.set_banner(BannerTone::Info, "Redid Studio edit");
                    cx.notify();
                }
            }
            ActivePage::Displays => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_global_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.flash_modal.open {
            if ev.keystroke.key == "escape" && !self.flash_modal.is_active() {
                cx.stop_propagation();
                self.close_flash_modal(window, cx);
            }
            return;
        }
        if self.scripts_modal.open {
            let ks = &ev.keystroke;
            let cmd_or_ctrl = (ks.modifiers.control && !ks.modifiers.alt) || ks.modifiers.platform;
            if ks.key.eq_ignore_ascii_case("escape") {
                cx.stop_propagation();
                self.close_scripts_modal(cx);
                return;
            }
            if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("s") {
                cx.stop_propagation();
                self.scripts_save_active(cx);
                return;
            }
            if self.inputs.any_focused(window, cx) {
                return;
            }
            return;
        }
        if self.docs_modal.open {
            if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                cx.stop_propagation();
                self.close_docs_modal(cx);
            }
            return;
        }
        if self.updates_modal.open {
            if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                cx.stop_propagation();
                self.close_updates_modal(cx);
            }
            return;
        }
        // T1-4: Inline click-to-record hotkey capture intercepts keystrokes before global shortcuts.
        if self.hotkey_capture_active {
            cx.stop_propagation();
            let ks = &ev.keystroke;
            if ks.key.eq_ignore_ascii_case("escape") {
                self.hotkey_capture_active = false;
                self.set_banner(BannerTone::Info, "Shortcut recording cancelled");
                cx.notify();
                return;
            }
            if let Some(phys) = gpui_key_to_physical(&ks.key) {
                let mut mods = Vec::new();
                if ks.modifiers.control {
                    mods.push("ctrl".to_owned());
                }
                if ks.modifiers.shift {
                    mods.push("shift".to_owned());
                }
                if ks.modifiers.alt {
                    mods.push("alt".to_owned());
                }
                if ks.modifiers.platform {
                    mods.push("meta".to_owned());
                }
                self.action_draft.modifiers = mods;
                self.action_draft.primary = phys;
                self.hotkey_capture_active = false;
                self.sync_action_inputs_now(true, window, cx);
                self.apply_current_action_draft(cx);
                cx.notify();
            }
            return;
        }
        let ks = &ev.keystroke;
        let mods = ks.modifiers;
        let cmd_or_ctrl = (mods.control && !mods.alt) || mods.platform;

        // T1-1: Ctrl+F focuses Left Library search in Deck Console even from most controls.
        if cmd_or_ctrl
            && !mods.shift
            && ks.key.eq_ignore_ascii_case("f")
            && self.active_page == ActivePage::DeckConsole
            && !self
                .inputs
                .lua_editor
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            cx.stop_propagation();
            self.workspace_ui.deck_sidebar_open = true;
            let fh = self.inputs.library_search.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
            cx.notify();
            return;
        }

        // NEVER hijack keystrokes while any gpui-component Input holds focus!
        if self.inputs.any_focused(window, cx) {
            return;
        }

        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("z") {
            cx.stop_propagation();
            if mods.shift {
                self.trigger_redo(window, cx);
            } else {
                self.trigger_undo(window, cx);
            }
            return;
        }
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("y") {
            cx.stop_propagation();
            self.trigger_redo(window, cx);
            return;
        }
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("s") {
            cx.stop_propagation();
            match self.active_page {
                ActivePage::DeckConsole => self.push_scene(cx),
                ActivePage::MetaWidgetStudio => self.studio_save_meta_widget(cx),
                ActivePage::Displays => {}
            }
            return;
        }
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("d") {
            cx.stop_propagation();
            match self.active_page {
                ActivePage::DeckConsole => self.deck_duplicate_selected_widget(window, cx),
                ActivePage::MetaWidgetStudio => self.studio_duplicate_selected(window, cx),
                ActivePage::Displays => {}
            }
            return;
        }
        // T1-5: Ctrl+Shift+C / Ctrl+Shift+V (Copy/Paste Style) and Ctrl+C / Ctrl+V (Copy/Paste Widget).
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("c") {
            cx.stop_propagation();
            if mods.shift {
                match self.active_page {
                    ActivePage::DeckConsole => {
                        if let Some(wid) = self.selected_widget_id.clone() {
                            self.deck_copy_widget_style(&wid, cx);
                        }
                    }
                    ActivePage::MetaWidgetStudio => {
                        self.studio_copy_node_style(self.studio.selected_node_idx, cx);
                    }
                    ActivePage::Displays => {}
                }
            } else if self.active_page == ActivePage::DeckConsole {
                self.deck_copy_selected_widget(cx);
            }
            return;
        }
        if cmd_or_ctrl && ks.key.eq_ignore_ascii_case("v") {
            cx.stop_propagation();
            if mods.shift {
                match self.active_page {
                    ActivePage::DeckConsole => {
                        if let Some(wid) = self.selected_widget_id.clone() {
                            self.deck_paste_widget_style(&wid, window, cx);
                        }
                    }
                    ActivePage::MetaWidgetStudio => {
                        self.studio_paste_node_style(self.studio.selected_node_idx, window, cx);
                    }
                    ActivePage::Displays => {}
                }
            } else if self.active_page == ActivePage::DeckConsole {
                self.deck_paste_widget(window, cx);
            }
            return;
        }

        if !mods.control && !mods.alt && !mods.platform {
            match ks.key.as_str() {
                "delete" | "backspace" => {
                    cx.stop_propagation();
                    match self.active_page {
                        ActivePage::DeckConsole => self.deck_delete_selected_widget(window, cx),
                        ActivePage::MetaWidgetStudio => {
                            let idx = self.studio.selected_node_idx;
                            if idx > 0 {
                                self.studio_delete_node(idx, window, cx);
                            }
                        }
                        ActivePage::Displays => {}
                    }
                }
                "escape" => {
                    cx.stop_propagation();
                    if self.context_menu.is_some() {
                        self.context_menu = None;
                        cx.notify();
                    } else if self.profile_popover_open {
                        self.profile_popover_open = false;
                        self.pending_profile_switch = None;
                        cx.notify();
                    } else if self.theme_popover_open {
                        self.theme_popover_open = false;
                        cx.notify();
                    } else if self.confirm_delete_profile_id.is_some() {
                        self.confirm_delete_profile_id = None;
                        cx.notify();
                    } else if self.new_profile_form_open {
                        self.close_new_profile_form(window, cx);
                    } else if self.workspace_ui.grid_popover_open {
                        self.workspace_ui.grid_popover_open = false;
                        cx.notify();
                    } else if self.icon_picker.open {
                        self.icon_picker.open = false;
                        cx.notify();
                    } else if self.studio.pending_template_switch.is_some() {
                        self.studio.pending_template_switch = None;
                        cx.notify();
                    } else if self.active_page == ActivePage::MetaWidgetStudio {
                        if let Some(p) = self
                            .studio
                            .draft
                            .nodes
                            .get(self.studio.selected_node_idx)
                            .and_then(|n| n.parent_idx)
                            .and_then(|p| usize::try_from(p).ok())
                        {
                            self.studio_select_node(p, window, cx);
                        }
                    } else {
                        self.selected_widget_id = None;
                        self.sync_all_inputs_now(true, window, cx);
                        cx.notify();
                    }
                }
                "left" | "right" | "up" | "down" if self.active_page == ActivePage::DeckConsole => {
                    let (dx, dy) = match ks.key.as_str() {
                        "left" => (-1i8, 0i8),
                        "right" => (1, 0),
                        "up" => (0, -1),
                        "down" => (0, 1),
                        _ => (0, 0),
                    };
                    cx.stop_propagation();
                    if mods.shift {
                        self.deck_step_selected_span(dx, dy, cx);
                    } else {
                        self.deck_nudge_selected_widget(dx, dy, cx);
                    }
                }
                _ => {}
            }
        }
    }

    // --- Window-Wide Pointer Capture (Splitters, Scrollbars, Deck Widget Resize) ---

    fn clamped_pane_layout(&self, window: &Window) -> PaneLayout {
        let vp = window.viewport_size();
        self.pane_layout.clamped_for_viewport(
            f32::from(vp.width),
            f32::from(vp.height),
            (
                self.workspace_ui.deck_sidebar_open,
                self.workspace_ui.deck_inspector_open,
            ),
            (
                self.workspace_ui.studio_sidebar_open,
                self.workspace_ui.studio_inspector_open,
            ),
        )
    }

    pub(crate) fn start_splitter_drag(
        &mut self,
        axis: PaneSplitAxis,
        ev: &gpui::MouseDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let clamped = self.clamped_pane_layout(window);
        self.pointer_drag = Some(PointerDrag::Splitter(SplitterDragState {
            axis,
            start_x: f32::from(ev.position.x),
            start_y: f32::from(ev.position.y),
            start_val: clamped.value(axis),
        }));
        cx.notify();
    }

    pub(crate) fn start_scrollbar_drag(
        &mut self,
        drag: ScrollbarDragState,
        cx: &mut Context<Self>,
    ) {
        self.pointer_drag = Some(PointerDrag::Scrollbar(drag));
        cx.notify();
    }

    pub(crate) fn focus_root(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.root_focus, cx);
    }

    pub(crate) fn start_deck_widget_resize(
        &mut self,
        mut drag: DeckWidgetResizeState,
        cx: &mut Context<Self>,
    ) {
        drag.pre_resize_snapshot.clone_from(&self.scene);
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
        let Some(ref mut drag) = self.pointer_drag else {
            return;
        };
        let px_x = f32::from(ev.position.x);
        let px_y = f32::from(ev.position.y);

        match drag {
            PointerDrag::Splitter(sp) => {
                let axis = sp.axis;
                let start_x = sp.start_x;
                let start_y = sp.start_y;
                let start_val = sp.start_val;
                let delta = match axis {
                    PaneSplitAxis::DeckLeft | PaneSplitAxis::StudioLeft => px_x - start_x,
                    PaneSplitAxis::DeckRight | PaneSplitAxis::StudioRight => start_x - px_x,
                    PaneSplitAxis::StudioCanvas | PaneSplitAxis::StudioPalette => px_y - start_y,
                    PaneSplitAxis::DeckBottom | PaneSplitAxis::StudioLua => start_y - px_y,
                };
                self.pane_layout.apply_delta(axis, start_val, delta);
                self.pane_layout = self.clamped_pane_layout(window);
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
                let mut pending_snap = rs.pre_resize_snapshot.take();
                let resized = if let Some(tab) = self.active_tab_mut()
                    && let Some(cur) = tab.widgets.iter().find(|w| w.id == wid)
                    && (cur.col_span != target_col_span || cur.row_span != target_row_span)
                    && resize_widget_span(tab, &wid, target_col_span, target_row_span).is_ok()
                {
                    true
                } else {
                    false
                };
                if resized {
                    if let Some(snap) = pending_snap.take() {
                        self.deck_history.push_snapshot(snap);
                    }
                    self.mark_scene_dirty(cx);
                    cx.notify();
                } else if let Some(PointerDrag::DeckWidgetResize(rs_mut)) = &mut self.pointer_drag {
                    rs_mut.pre_resize_snapshot = pending_snap;
                }
            }
        }
    }

    fn handle_root_mouse_up(&mut self, _ev: &MouseUpEvent, cx: &mut Context<Self>) {
        let was_resize = matches!(self.pointer_drag, Some(PointerDrag::DeckWidgetResize(_)));
        if self.pointer_drag.take().is_some()
            || self.deck_hover_cell.take().is_some()
            || self.deck_active_drag.take().is_some()
        {
            if was_resize && self.scene_dirty {
                self.schedule_auto_sync(cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn is_scrollbar_dragging(&self, rail_id: &'static str) -> bool {
        matches!(
            self.pointer_drag,
            Some(PointerDrag::Scrollbar(ref sb)) if sb.rail_id == rail_id
        )
    }

    pub(crate) fn is_splitter_dragging(&self, axis: PaneSplitAxis) -> bool {
        matches!(
            self.pointer_drag,
            Some(PointerDrag::Splitter(ref sp)) if sp.axis == axis
        )
    }

    // --- Selection & Helper Accessors ---

    pub(crate) fn first_connected_device(&self) -> Option<&DeviceSnapshot> {
        self.devices
            .iter()
            .find(|d| d.connected && d.latest_telemetry.is_some())
            .or_else(|| self.devices.iter().find(|d| d.connected))
    }

    pub(crate) fn live_preview_context(&self) -> Option<LivePreviewContext<'_>> {
        if !self.live_preview_enabled {
            return None;
        }
        self.live_state.as_ref().map(|live| LivePreviewContext {
            live,
            device: self.first_connected_device(),
        })
    }

    pub(crate) fn count_placed_instances_of(&self, template_id: &str) -> usize {
        let Some(ref scene) = self.scene else {
            return 0;
        };
        let mut count = 0usize;
        for tab in &scene.tabs {
            for w in &tab.widgets {
                if w.template_id.as_deref() == Some(template_id) {
                    count += 1;
                }
            }
        }
        count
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

    pub(crate) fn active_tab(&self) -> Option<&TabDef> {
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

    pub(crate) fn selected_widget(&self) -> Option<&WidgetDef> {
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

    pub(crate) fn set_banner(&mut self, tone: BannerTone, message: impl Into<String>) {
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

    fn mark_scene_dirty(&mut self, cx: &mut Context<Self>) {
        self.scene_dirty = true;
        self.scene_edit_gen = self.scene_edit_gen.wrapping_add(1);
        self.shrink_blockers.clear();
        self.schedule_auto_sync(cx);
    }

    pub(crate) fn schedule_auto_sync(&mut self, cx: &mut Context<Self>) {
        if !self.auto_sync_enabled || self.active_page != ActivePage::DeckConsole {
            self.auto_sync_task = None;
            self.auto_sync_pending = false;
            return;
        }
        let scheduled_gen = self.scene_edit_gen;
        self.auto_sync_pending = true;
        self.auto_sync_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(800))
                .await;
            loop {
                let outcome = this.update(cx, |view, cx| {
                    if !view.auto_sync_enabled
                        || !view.scene_dirty
                        || view.active_page != ActivePage::DeckConsole
                        || view.scene_edit_gen != scheduled_gen
                    {
                        view.auto_sync_pending = false;
                        return false;
                    }
                    if view.in_flight.mutation
                        || view.pointer_drag.is_some()
                        || cx.has_active_drag()
                    {
                        return true;
                    }
                    view.auto_sync_pending = false;
                    view.push_scene(cx);
                    false
                });
                match outcome {
                    Ok(true) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(300))
                            .await;
                    }
                    _ => break,
                }
            }
        }));
    }

    pub(crate) fn toggle_auto_sync(&mut self, cx: &mut Context<Self>) {
        self.auto_sync_enabled = !self.auto_sync_enabled;
        if self.auto_sync_enabled {
            if self.scene_dirty && self.active_page == ActivePage::DeckConsole {
                self.schedule_auto_sync(cx);
            }
            self.set_banner(
                BannerTone::Info,
                "Auto-Sync enabled — Deck edits push automatically after 800 ms",
            );
        } else {
            self.auto_sync_task = None;
            self.auto_sync_pending = false;
            self.set_banner(
                BannerTone::Info,
                "Auto-Sync paused — click Push to Deck (Ctrl+S) when ready",
            );
        }
        cx.notify();
    }

    pub(crate) fn dismiss_banner(&mut self, cx: &mut Context<Self>) {
        if self.banner.take().is_some() {
            cx.notify();
        }
    }

    fn mark_studio_dirty(&mut self) {
        self.studio.dirty = true;
        self.studio_edit_gen = self.studio_edit_gen.wrapping_add(1);
        if !self.studio.lua_user_edited {
            self.lua_sync_needed = true;
        }
    }

    fn bump_studio_edit_gen(&mut self) {
        self.studio_edit_gen = self.studio_edit_gen.wrapping_add(1);
    }

    // --- Header & Global Toggles ---

    pub(crate) fn set_active_page(&mut self, page: ActivePage, cx: &mut Context<Self>) {
        if self.active_page != page {
            self.active_page = page;
            self.pointer_drag = None;
            self.context_menu = None;
            self.theme_popover_open = false;
            self.profile_popover_open = false;
            self.pending_profile_switch = None;
            self.confirm_delete_profile_id = None;
            self.hotkey_capture_active = false;
            self.workspace_ui.grid_popover_open = false;
            self.deck_hover_cell = None;
            self.icon_picker.open = false;
            self.action_builder_open = false;
            self.binding_picker_open = false;
            self.inputs_sync_needed = true;
            if page == ActivePage::MetaWidgetStudio && !self.studio.lua_user_edited {
                self.lua_sync_needed = true;
            }
            self.prefetch_visible_icons(cx);
            cx.notify();
        }
    }

    pub(crate) fn trigger_refresh(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.manual_refresh {
            return;
        }
        self.in_flight.manual_refresh = true;
        let started_epoch = self.poll_epoch;
        let profile_id = self.editing_profile_id.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { fetch_poll_snapshot(&client, &profile_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.apply_poll_snapshot(snapshot, started_epoch, true, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_preview_active(&mut self, cx: &mut Context<Self>) {
        self.preview_active = !self.preview_active;
        cx.notify();
    }

    pub(crate) fn toggle_live_preview(&mut self, cx: &mut Context<Self>) {
        self.live_preview_enabled = !self.live_preview_enabled;
        cx.notify();
    }

    pub(crate) fn toggle_pairing_expanded(&mut self, cx: &mut Context<Self>) {
        self.pairing_expanded = !self.pairing_expanded;
        cx.notify();
    }

    // --- Native Pure-Rust ESP32-S3 Firmware Flasher Modal Controller ---

    pub(crate) fn open_flash_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flash_modal.open = true;
        if !self.flash_modal.is_active() {
            self.flash_scan_ports(cx);
            self.flash_modal.detected_builds = auto_detect_firmware_paths();
            if self.flash_modal.firmware_path.trim().is_empty() {
                if let Some(first) = self.flash_modal.detected_builds.first().cloned() {
                    self.flash_select_firmware_path(&first, window, cx);
                }
            } else if self.flash_modal.parsed_plan.is_none() {
                let raw = self.flash_modal.firmware_path.clone();
                self.flash_set_firmware_path_text(raw, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn open_flash_modal_with_app_bin(
        &mut self,
        path: &Path,
        app_offset: u32,
        preferred_port: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.docs_modal.open = false;
        self.scripts_modal.open = false;
        self.updates_modal.open = false;
        self.flash_modal.open = true;
        if !self.flash_modal.is_active() {
            self.flash_scan_ports(cx);
            if let Some(port) = preferred_port
                && self
                    .flash_modal
                    .ports
                    .iter()
                    .any(|p| p.port_name.eq_ignore_ascii_case(port))
            {
                self.flash_modal.selected_port = Some(port.to_owned());
            }
            self.flash_modal.detected_builds = auto_detect_firmware_paths();
            self.flash_modal.auto_pair_new_device = false;
            self.flash_modal.single_bin_offset_override = Some((path.to_path_buf(), app_offset));
            let text = path.display().to_string();
            self.flash_modal.firmware_path.clone_from(&text);
            self.syncing_inputs = true;
            self.inputs.flash_path.update(cx, |state, cx| {
                state.set_value(text, window, cx);
            });
            self.syncing_inputs = false;
            self.flash_modal.parsed_plan = Some(load_firmware_plan_with_offset(path, app_offset));
        }
        cx.notify();
    }

    pub(crate) fn close_flash_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.flash_modal.is_active() {
            return;
        }
        self.flash_modal.open = false;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    pub(crate) fn flash_scan_ports(&mut self, cx: &mut Context<Self>) {
        if self.flash_modal.is_active() {
            return;
        }
        let ports = list_serial_ports();
        let connected_hub_port = self
            .first_connected_device()
            .and_then(|d| d.port_name.as_deref())
            .map(str::to_owned);

        let preferred = connected_hub_port
            .as_deref()
            .and_then(|hub_p| {
                ports
                    .iter()
                    .find(|p| p.port_name.eq_ignore_ascii_case(hub_p))
                    .map(|p| p.port_name.clone())
            })
            .or_else(|| {
                ports
                    .iter()
                    .find(|p| p.is_espressif)
                    .map(|p| p.port_name.clone())
            })
            .or_else(|| {
                self.flash_modal.selected_port.as_deref().and_then(|cur| {
                    ports
                        .iter()
                        .find(|p| p.port_name.eq_ignore_ascii_case(cur))
                        .map(|p| p.port_name.clone())
                })
            })
            .or_else(|| ports.first().map(|p| p.port_name.clone()));

        self.flash_modal.ports = ports;
        self.flash_modal.selected_port = preferred;
        cx.notify();
    }

    pub(crate) fn flash_select_port(&mut self, port_name: String, cx: &mut Context<Self>) {
        if self.flash_modal.is_active() {
            return;
        }
        self.flash_modal.selected_port = Some(port_name);
        cx.notify();
    }

    pub(crate) fn flash_select_baud(&mut self, baud: u32, cx: &mut Context<Self>) {
        if self.flash_modal.is_active() {
            return;
        }
        self.flash_modal.baud = baud;
        cx.notify();
    }

    pub(crate) fn flash_toggle_auto_pair(&mut self, cx: &mut Context<Self>) {
        if self.flash_modal.is_active() {
            return;
        }
        self.flash_modal.auto_pair_new_device = !self.flash_modal.auto_pair_new_device;
        cx.notify();
    }

    pub(crate) fn flash_select_firmware_path(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.flash_modal.is_active() {
            return;
        }
        let text = path.display().to_string();
        self.flash_modal.firmware_path.clone_from(&text);
        self.syncing_inputs = true;
        self.inputs.flash_path.update(cx, |state, cx| {
            state.set_value(text, window, cx);
        });
        self.syncing_inputs = false;
        self.flash_modal.single_bin_offset_override = None;
        self.flash_modal.parsed_plan = Some(load_firmware_plan(path));
        cx.notify();
    }

    pub(crate) fn flash_set_firmware_path_text(&mut self, raw: String, cx: &mut Context<Self>) {
        self.flash_modal.firmware_path = raw;
        let trimmed = self.flash_modal.firmware_path.trim();
        if trimmed.is_empty() {
            self.flash_modal.single_bin_offset_override = None;
            self.flash_modal.parsed_plan = None;
        } else {
            let candidate = Path::new(trimmed);
            if candidate.exists() {
                let offset = self
                    .flash_modal
                    .single_bin_offset_override
                    .as_ref()
                    .filter(|(p, _)| p == candidate)
                    .map_or(0x0, |(_, off)| *off);
                if offset == 0x0 {
                    self.flash_modal.single_bin_offset_override = None;
                }
                self.flash_modal.parsed_plan =
                    Some(load_firmware_plan_with_offset(candidate, offset));
            } else {
                self.flash_modal.parsed_plan = Some(Err("Path does not exist.".to_owned()));
            }
        }
        cx.notify();
    }

    pub(crate) fn flash_matched_hub_device_id(&self) -> Option<String> {
        let port = self.flash_modal.selected_port.as_deref()?;
        self.devices.iter().find_map(|d| {
            let dev_port = d.port_name.as_deref()?;
            if dev_port.eq_ignore_ascii_case(port) {
                Some(d.device_id.clone())
            } else {
                None
            }
        })
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn start_firmware_flash(&mut self, cx: &mut Context<Self>) {
        if self.flash_modal.is_active() {
            return;
        }
        let Some(port_name) = self.flash_modal.selected_port.clone() else {
            return;
        };
        let Some(Ok(plan)) = self.flash_modal.parsed_plan.clone() else {
            return;
        };

        let baud = self.flash_modal.baud;
        let auto_pair_new_device = self.flash_modal.auto_pair_new_device;
        let matched_device_id = self.flash_matched_hub_device_id();
        let release_target = matched_device_id.clone().unwrap_or_else(|| {
            if port_name.contains('/') || port_name.contains('\\') {
                "all".to_owned()
            } else {
                port_name.clone()
            }
        });
        let known_paired_ids: HashSet<String> = self
            .devices
            .iter()
            .map(|d| d.device_id.to_ascii_lowercase())
            .collect();
        let client = self.client.clone();

        self.flash_modal.phase = FlashPhase::ReleasingSerial;
        self.flash_modal.chip_badge = None;
        self.flash_modal.current_segment_label = None;
        self.flash_modal.current_segment_idx = 0;
        self.flash_modal.total_segments = plan.segments.len();
        self.flash_modal.bytes_written_before_segment = 0;
        self.flash_modal.current_segment_written = 0;
        self.flash_modal.total_bytes = plan.total_bytes;
        self.flash_modal.last_progress_fraction = 0.0;
        self.flash_modal.error_message = None;
        self.flash_modal.last_elapsed_ms = None;
        self.flash_modal.logs.clear();
        self.flash_modal.push_log(format!(
            "Starting flash on {port_name} @ {baud} baud ({} segments, {})",
            plan.segments.len(),
            format_bytes_human(u32::try_from(plan.total_bytes).unwrap_or(u32::MAX))
        ));

        let (tx, rx) = mpsc::channel::<FlashProgressEvent>();
        let thread_port = port_name.clone();
        let thread_plan = plan.clone();

        let spawn_res = std::thread::Builder::new()
            .name("openplaten-espflash".to_owned())
            .spawn(move || {
                // Always ask openplaten-hub to release serial before opening espflash (non-fatal if Hub is offline).
                let _ = tx.send(FlashProgressEvent::ReleasingHubSerial {
                    device_id: release_target.clone(),
                });
                if client.release_serial(&release_target, 180).is_ok() {
                    // Brief settle delay so openplaten-hub finishes closing the OS COM handle.
                    std::thread::sleep(Duration::from_millis(250));
                }

                let hook_client = client.clone();
                let hook_tx = tx.clone();
                let flash_res = flash_firmware_blocking_with_hook(
                    &thread_port,
                    baud,
                    &thread_plan,
                    &tx,
                    move |_chip, mac_opt| {
                        if !auto_pair_new_device {
                            return Ok(None);
                        }
                        let Some(mac) = mac_opt else {
                            return Ok(None);
                        };
                        let Some(device_id) = mac_to_device_id(mac) else {
                            return Ok(None);
                        };
                        if known_paired_ids.contains(&device_id) {
                            let _ = hook_tx.send(FlashProgressEvent::PairedDevice {
                                device_id,
                                wrote_nvs: false,
                            });
                            return Ok(None);
                        }

                        let _ = hook_tx.send(FlashProgressEvent::PairingDevice {
                            device_id: device_id.clone(),
                        });
                        let resp = hook_client
                            .pair_device(&device_id, Some("OpenPlaten Deck"), None)
                            .map_err(|err| {
                                format!(
                                    "Auto-pair failed for '{device_id}': {err}. Uncheck Auto-pair to flash offline."
                                )
                            })?;
                        let psk_bytes = decode_psk_hex(&resp.psk_hex).map_err(|err| {
                            format!("Auto-pair returned invalid PSK for '{device_id}': {err}")
                        })?;
                        let nvs_bytes = build_nvs_auth_partition(psk_bytes.as_slice())?;
                        let _ = hook_tx.send(FlashProgressEvent::PairedDevice {
                            device_id,
                            wrote_nvs: true,
                        });
                        Ok(Some(FlashSegment {
                            offset: NVS_PARTITION_OFFSET,
                            label: "nvs (auto-pair PSK)".to_owned(),
                            path: PathBuf::from("nvs_auth.bin"),
                            bytes: nvs_bytes,
                        }))
                    },
                );

                // Unconditionally reclaim serial in openplaten-hub even if flashing failed.
                let _ = tx.send(FlashProgressEvent::ReclaimingHubSerial {
                    device_id: release_target.clone(),
                });
                let _ = client.reclaim_serial(&release_target);

                match flash_res {
                    Ok((elapsed_ms, total_bytes)) => {
                        let _ = tx.send(FlashProgressEvent::Finished {
                            total_bytes,
                            elapsed_ms,
                        });
                    }
                    Err(message) => {
                        let _ = tx.send(FlashProgressEvent::Failed { message });
                    }
                }
            });

        if let Err(err) = spawn_res {
            self.flash_modal.phase = FlashPhase::Failed;
            let msg = format!("Failed to spawn flasher thread: {err}");
            self.flash_modal.error_message = Some(msg.clone());
            self.flash_modal.push_log(msg);
            cx.notify();
            return;
        }

        let poll_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;

                let mut batch = Vec::new();
                let mut disconnected = false;
                loop {
                    match rx.try_recv() {
                        Ok(ev) => batch.push(ev),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }

                let outcome = this.update(cx, |view, cx| {
                    let mut done = false;
                    let had_events = !batch.is_empty();
                    for ev in batch {
                        if view.apply_flash_event(ev, cx) {
                            done = true;
                        }
                    }
                    if !done && disconnected && view.flash_modal.is_active() {
                        view.apply_flash_event(
                            FlashProgressEvent::Failed {
                                message: "Flasher thread terminated unexpectedly.".to_owned(),
                            },
                            cx,
                        );
                        done = true;
                    }
                    if had_events || done {
                        cx.notify();
                    }
                    done
                });

                match outcome {
                    Ok(true) | Err(_) => break,
                    Ok(false) => {}
                }
            }
        });

        self.flash_modal.poll_task = Some(poll_task);
        cx.notify();
    }

    #[allow(clippy::too_many_lines)]
    fn apply_flash_event(&mut self, ev: FlashProgressEvent, cx: &mut Context<Self>) -> bool {
        match ev {
            FlashProgressEvent::ReleasingHubSerial { device_id } => {
                self.flash_modal.phase = FlashPhase::ReleasingSerial;
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                self.flash_modal.push_log(format!(
                    "Releasing COM port from Hub device '{device_id}'..."
                ));
                false
            }
            FlashProgressEvent::Connecting { port_name, baud } => {
                self.flash_modal.phase = FlashPhase::Connecting;
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                self.flash_modal.push_log(format!(
                    "Opening {port_name} at 115200 -> switching to {baud} baud..."
                ));
                false
            }
            FlashProgressEvent::ChipDetected {
                chip,
                mac,
                flash_size,
            } => {
                let badge = match mac {
                    Some(ref m) if !m.is_empty() => format!("{chip} · {flash_size} · {m}"),
                    _ => format!("{chip} · {flash_size}"),
                };
                self.flash_modal.push_log(format!("Connected: {badge}"));
                self.flash_modal.chip_badge = Some(badge);
                false
            }
            FlashProgressEvent::PairingDevice { device_id } => {
                self.flash_modal.phase = FlashPhase::Pairing;
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                self.flash_modal.push_log(format!(
                    "Auto-pairing new device '{device_id}' with openplaten-hub..."
                ));
                false
            }
            FlashProgressEvent::PairedDevice {
                device_id,
                wrote_nvs,
            } => {
                if wrote_nvs {
                    self.flash_modal.push_log(format!(
                        "Paired '{device_id}' — writing 64 KiB NVS PSK @ 0x{NVS_PARTITION_OFFSET:x}"
                    ));
                } else {
                    self.flash_modal.push_log(format!(
                        "Device '{device_id}' already paired — preserving existing NVS"
                    ));
                }
                false
            }
            FlashProgressEvent::PlanUpdated {
                total_segments,
                total_bytes,
            } => {
                self.flash_modal.total_segments = total_segments;
                self.flash_modal.total_bytes = total_bytes;
                false
            }
            FlashProgressEvent::SegmentStart {
                idx,
                total,
                label,
                offset,
                size_bytes,
            } => {
                if idx > 0 && idx > self.flash_modal.current_segment_idx {
                    self.flash_modal.bytes_written_before_segment = self
                        .flash_modal
                        .bytes_written_before_segment
                        .saturating_add(self.flash_modal.current_segment_written);
                }
                self.flash_modal.phase = FlashPhase::Flashing;
                self.flash_modal.current_segment_idx = idx;
                self.flash_modal.total_segments = total;
                self.flash_modal.current_segment_label = Some(label.clone());
                self.flash_modal.current_segment_written = 0;
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                self.flash_modal.push_log(format!(
                    "[{}/{}] Writing {label} @ 0x{offset:x} ({})",
                    idx + 1,
                    total,
                    format_bytes_human(u32::try_from(size_bytes).unwrap_or(u32::MAX))
                ));
                false
            }
            FlashProgressEvent::SegmentProgress {
                idx,
                total,
                written,
                total_bytes,
            } => {
                self.flash_modal.phase = FlashPhase::Flashing;
                self.flash_modal.current_segment_idx = idx;
                self.flash_modal.total_segments = total;
                self.flash_modal.current_segment_written = written.min(total_bytes);
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                false
            }
            FlashProgressEvent::Resetting => {
                self.flash_modal.phase = FlashPhase::Resetting;
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                self.flash_modal
                    .push_log("Write verified — hard-resetting ESP32-S3...");
                false
            }
            FlashProgressEvent::ReclaimingHubSerial { device_id } => {
                self.flash_modal.phase = FlashPhase::ReclaimingSerial;
                self.flash_modal.last_progress_fraction = self.flash_modal.progress_fraction();
                self.flash_modal.push_log(format!(
                    "Reclaiming COM port in openplaten-hub ('{device_id}')..."
                ));
                false
            }
            FlashProgressEvent::Finished {
                total_bytes,
                elapsed_ms,
            } => {
                self.flash_modal.phase = FlashPhase::Succeeded;
                self.flash_modal.last_progress_fraction = 1.0;
                self.flash_modal.last_elapsed_ms = Some(elapsed_ms);
                self.flash_modal.poll_task = None;
                let summary = format!(
                    "Flashed {} in {:.1}s",
                    format_bytes_human(u32::try_from(total_bytes).unwrap_or(u32::MAX)),
                    (elapsed_ms as f64) / 1000.0
                );
                self.flash_modal.push_log(summary.clone());
                self.set_banner(
                    BannerTone::Success,
                    format!("ESP32-S3 firmware: {summary}."),
                );
                self.trigger_refresh(cx);
                true
            }
            FlashProgressEvent::Failed { message } => {
                self.flash_modal.phase = FlashPhase::Failed;
                self.flash_modal.error_message = Some(message.clone());
                self.flash_modal.poll_task = None;
                self.flash_modal.push_log(format!("ERROR: {message}"));
                self.set_banner(
                    BannerTone::Error,
                    format!("Firmware flash failed: {message}"),
                );
                self.trigger_refresh(cx);
                true
            }
        }
    }

    // --- Deck Console Full CRUD, Tab CRUD, Grid 16x12, Move/Swap & Theme Presets ---

    pub(crate) fn deck_apply_scene_theme(
        &mut self,
        preset_id: &'static str,
        cx: &mut Context<Self>,
    ) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(ref mut scene) = self.scene
            && apply_scene_theme_preset(scene, preset_id)
            && *scene != before
        {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            self.inputs_sync_needed = true;
            self.theme_popover_open = false;
            self.set_banner(
                BannerTone::Info,
                format!("Applied `{preset_id}` scene theme — click Push to Deck to deploy"),
            );
            cx.notify();
        }
    }

    pub(crate) fn deck_add_preset_auto(
        &mut self,
        preset_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preset) = find_preset(preset_id) else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_preset_auto(scene, &tab_id, preset) {
            Ok(wid) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(wid.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.prefetch_visible_icons(cx);
                if preset.auto_open_action {
                    self.workspace_ui.deck_inspector_open = true;
                    self.action_builder_open = true;
                }
                self.set_banner(
                    BannerTone::Success,
                    format!("Added `{}` ({wid}) — Push to Deck to deploy", preset.label),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_drop_preset_at_cell(
        &mut self,
        preset_id: &str,
        col: u8,
        row: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preset) = find_preset(preset_id) else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_preset_at_cell(scene, &tab_id, preset, col, row) {
            Ok(wid) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(wid.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.prefetch_visible_icons(cx);
                if preset.auto_open_action {
                    self.workspace_ui.deck_inspector_open = true;
                    self.action_builder_open = true;
                }
                self.set_banner(
                    BannerTone::Success,
                    format!(
                        "Dropped `{}` ({wid}) at ({col}, {row}) — Push to Deck to deploy",
                        preset.label
                    ),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_apply_tile_style_preset(
        &mut self,
        preset: TileStylePreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(widget) = self.selected_widget_mut() {
            apply_tile_style_preset(widget, preset);
            if self.scene.as_ref() != Some(&before) {
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Applied `{}` tile style", preset.label),
                );
                cx.notify();
            }
        }
    }

    pub(crate) fn deck_copy_selected_widget(&mut self, cx: &mut Context<Self>) {
        let Some(wid) = self.selected_widget_id.clone() else {
            return;
        };
        let Some(scene) = self.scene.as_ref() else {
            return;
        };
        let Some(widget) = self
            .active_tab()
            .and_then(|t| t.widgets.iter().find(|w| w.id == wid))
            .cloned()
        else {
            return;
        };
        let mut actions = BTreeMap::new();
        if let Some(act) = scene.actions.get(&widget.id).cloned() {
            actions.insert(widget.id.clone(), act);
        }
        for node in &widget.nodes {
            if let Some(ref nid) = node.id
                && let Some(act) = scene.actions.get(nid).cloned()
            {
                actions.insert(nid.clone(), act);
            }
        }
        let label = widget.label.clone();
        self.widget_clipboard = Some((widget, actions));
        self.set_banner(BannerTone::Info, format!("Copied widget \"{label}\""));
        cx.notify();
    }

    pub(crate) fn deck_paste_widget(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((orig, actions)) = self.widget_clipboard.clone() else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match paste_widget_into_tab(scene, &tab_id, &orig, &actions) {
            Ok(new_id) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(new_id.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.prefetch_visible_icons(cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Pasted \"{}\" ({new_id})", orig.label),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_duplicate_tab(
        &mut self,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match duplicate_tab(scene, tab_id) {
            Ok(new_id) => {
                self.deck_history.push_snapshot(before);
                self.active_tab_id = Some(new_id.clone());
                self.reconcile_selection();
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.prefetch_visible_icons(cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Duplicated tab `{tab_id}` -> `{new_id}`"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn studio_copy_node_style(&mut self, node_idx: usize, cx: &mut Context<Self>) {
        if let Some(node) = self.studio.draft.nodes.get(node_idx) {
            self.style_clipboard = Some(copy_node_style(node));
            self.set_banner(
                BannerTone::Info,
                format!("Copied style from node #{node_idx}"),
            );
            cx.notify();
        }
    }

    pub(crate) fn studio_paste_node_style(
        &mut self,
        node_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(style) = self.style_clipboard else {
            return;
        };
        if node_idx >= self.studio.draft.nodes.len() {
            return;
        }
        self.record_studio_undo();
        paste_node_style(&mut self.studio.draft.nodes[node_idx], style);
        self.mark_studio_dirty();
        self.sync_all_inputs_now(true, window, cx);
        self.set_banner(
            BannerTone::Success,
            format!("Pasted style onto node #{node_idx}"),
        );
        cx.notify();
    }

    pub(crate) fn deck_add_basic_widget(
        &mut self,
        kind: WidgetKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match add_basic_widget_to_tab(scene, &tab_id, kind) {
            Ok(wid) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(wid.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Success,
                    format!(
                        "Added {} `{wid}` — click Push to Deck to deploy",
                        kind.display_name()
                    ),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_delete_selected_widget(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(wid) = self.selected_widget_id.clone() else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match delete_widget_from_tab(scene, &tab_id, &wid) {
            Ok(next_sel) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = next_sel;
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Deleted widget `{wid}` (and cleaned up orphaned actions)"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_duplicate_selected_widget(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(wid) = self.selected_widget_id.clone() else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match duplicate_widget_in_tab(scene, &tab_id, &wid) {
            Ok(dup_id) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(dup_id.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.prefetch_visible_icons(cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Duplicated `{wid}` -> `{dup_id}` — click Push to Deck to deploy"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    /// Save ANY placed Deck widget (Button, Slider, Gauge, Clock, `MediaCard`, or Composite)
    /// into the reusable Hub Meta-Widget Library via `PUT /api/v1/meta-widgets/{id}`,
    /// expand the left Library sidebar so the user immediately sees it, and display a confirmation banner.
    pub(crate) fn deck_save_widget_to_library(&mut self, widget_id: &str, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        let Some((widget, actions)) = self.scene.as_ref().and_then(|scene| {
            let tab = self.active_tab()?;
            let found = tab.widgets.iter().find(|w| w.id == widget_id)?.clone();
            Some((found, scene.actions.clone()))
        }) else {
            self.set_banner(
                BannerTone::Error,
                format!("Widget `{widget_id}` not found on active tab"),
            );
            cx.notify();
            return;
        };

        let existing_ids: Vec<String> = self.studio.library.iter().map(|t| t.id.clone()).collect();
        let tpl = widget_to_meta_widget_template(&widget, &actions, &existing_ids);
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
                        view.workspace_ui.deck_sidebar_open = true;
                        view.prefetch_visible_icons(cx);
                        view.set_banner(
                            BannerTone::Success,
                            format!("Saved \"{}\" to Library", saved.name),
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- Floating Context Menu & Quick Operations ---

    pub(crate) fn open_context_menu(
        &mut self,
        pos: Point<Pixels>,
        target: ContextMenuTarget,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(ContextMenuState { pos, target });
        cx.notify();
    }

    pub(crate) fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn deck_open_widget_context_menu(
        &mut self,
        widget_id: String,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_widget_id.as_deref() != Some(widget_id.as_str()) {
            self.selected_widget_id = Some(widget_id.clone());
            self.sync_all_inputs_now(true, window, cx);
        }
        self.open_context_menu(pos, ContextMenuTarget::DeckWidget { widget_id }, cx);
    }

    pub(crate) fn deck_add_basic_widget_at(
        &mut self,
        kind: WidgetKind,
        col: u8,
        row: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match add_basic_widget_at_cell(scene, &tab_id, kind, col, row) {
            Ok(wid) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(wid.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Added {} at ({col}, {row})", kind.display_name()),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_copy_widget_style(&mut self, widget_id: &str, cx: &mut Context<Self>) {
        let copied = self
            .active_tab()
            .and_then(|t| t.widgets.iter().find(|w| w.id == widget_id))
            .map(|w| (copy_widget_style(w), w.label.clone()));
        if let Some((style, label)) = copied {
            self.style_clipboard = Some(style);
            self.set_banner(BannerTone::Info, format!("Copied style from \"{label}\""));
            cx.notify();
        }
    }

    pub(crate) fn deck_paste_widget_style(
        &mut self,
        widget_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(style) = self.style_clipboard else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let mut applied_label = None;
        if let Some(ref mut scene) = self.scene
            && let Some(tab) = scene.tabs.iter_mut().find(|t| t.id == tab_id)
            && let Some(w) = tab.widgets.iter_mut().find(|w| w.id == widget_id)
        {
            paste_widget_style(w, style);
            applied_label = Some(w.label.clone());
        }
        if let Some(lbl) = applied_label {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            self.sync_all_inputs_now(true, window, cx);
            self.set_banner(BannerTone::Success, format!("Pasted style onto \"{lbl}\""));
            cx.notify();
        }
    }

    pub(crate) fn deck_reset_widget_colors(
        &mut self,
        widget_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let mut reset_label = None;
        if let Some(ref mut scene) = self.scene
            && let Some(tab) = scene.tabs.iter_mut().find(|t| t.id == tab_id)
            && let Some(w) = tab.widgets.iter_mut().find(|w| w.id == widget_id)
        {
            reset_widget_colors(w);
            reset_label = Some(w.label.clone());
        }
        if let Some(lbl) = reset_label {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            self.sync_all_inputs_now(true, window, cx);
            self.set_banner(BannerTone::Info, format!("Reset colors on \"{lbl}\""));
            cx.notify();
        }
    }

    pub(crate) fn deck_move_widget_to_tab(
        &mut self,
        widget_id: &str,
        dest_tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(from_tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        let dest_title = scene
            .tabs
            .iter()
            .find(|t| t.id == dest_tab_id)
            .map_or_else(|| dest_tab_id.to_owned(), |t| t.title.clone());
        match move_widget_to_tab(scene, &from_tab_id, dest_tab_id, widget_id) {
            Ok((c, r)) => {
                self.deck_history.push_snapshot(before);
                self.active_tab_id = Some(dest_tab_id.to_owned());
                self.selected_widget_id = Some(widget_id.to_owned());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Moved widget to tab \"{dest_title}\" ({c}, {r})"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn studio_open_node_context_menu(
        &mut self,
        node_idx: usize,
        pos: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if node_idx < self.studio.draft.nodes.len() {
            if self.studio.selected_node_idx != node_idx {
                self.studio.selected_node_idx = node_idx;
                self.inputs_force_sync_needed = true;
            }
            self.open_context_menu(pos, ContextMenuTarget::StudioNode { node_idx }, cx);
        }
    }

    pub(crate) fn studio_reset_node_styling(
        &mut self,
        node_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if node_idx >= self.studio.draft.nodes.len() {
            return;
        }
        self.record_studio_undo();
        reset_node_styling(&mut self.studio.draft.nodes[node_idx]);
        self.mark_studio_dirty();
        self.sync_all_inputs_now(true, window, cx);
        self.set_banner(
            BannerTone::Info,
            format!("Reset styling on node #{node_idx}"),
        );
        cx.notify();
    }

    pub(crate) fn studio_insert_child_or_after(
        &mut self,
        node_idx: usize,
        kind: CompositeNodeKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = if self
            .studio
            .draft
            .nodes
            .get(node_idx)
            .is_some_and(|n| n.kind.is_container())
        {
            TreeDropMode::Into
        } else {
            TreeDropMode::After
        };
        let before = self.studio.draft.clone();
        match insert_node_at(&mut self.studio.draft.nodes, node_idx, kind, mode) {
            Ok(new_idx) => {
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = new_idx;
                self.mark_studio_dirty();
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Success,
                    format!("Added {} (#{new_idx})", kind.display_name()),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    // --- Interactive Lua 5.4 Script Editor & Debounced Live Preview ---

    fn on_lua_editor_changed(&mut self, code: String, cx: &mut Context<Self>) {
        self.studio.lua_user_edited = true;
        self.studio.lua_eval_gen = self.studio.lua_eval_gen.wrapping_add(1);
        let eval_gen = self.studio.lua_eval_gen;
        self.lua_eval_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(450))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.run_eval_lua(eval_gen, code, cx);
            });
        }));
        cx.notify();
    }

    pub(crate) fn studio_apply_lua_now(&mut self, cx: &mut Context<Self>) {
        let code = self.inputs.lua_editor.read(cx).value().to_string();
        self.studio.lua_user_edited = true;
        self.studio.lua_eval_gen = self.studio.lua_eval_gen.wrapping_add(1);
        let eval_gen = self.studio.lua_eval_gen;
        self.lua_eval_task = None;
        self.run_eval_lua(eval_gen, code, cx);
    }

    fn run_eval_lua(&mut self, eval_gen: u64, lua_code: String, cx: &mut Context<Self>) {
        if eval_gen != self.studio.lua_eval_gen {
            return;
        }
        self.studio.lua_evaluating = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.eval_meta_widget_lua(&lua_code) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if eval_gen != view.studio.lua_eval_gen {
                    return;
                }
                view.studio.lua_evaluating = false;
                match res {
                    Ok(resp) if resp.ok => {
                        if let Some(mut evaluated) = resp.template {
                            if evaluated.id.is_empty() {
                                evaluated.id.clone_from(&view.studio.draft.id);
                            }
                            if evaluated.id == view.studio.draft.id {
                                evaluated.has_builtin_default = evaluated.has_builtin_default
                                    || view.studio.draft.has_builtin_default;
                            } else if is_builtin_id(&evaluated.id) {
                                evaluated.has_builtin_default = true;
                            }
                            view.record_studio_undo();
                            view.studio.draft = evaluated;
                            view.studio.clamp_selected_node();
                            view.studio.dirty = true;
                            view.studio_edit_gen = view.studio_edit_gen.wrapping_add(1);
                            view.studio.lua_error = None;
                            view.inputs_sync_needed = true;
                            view.prefetch_visible_icons(cx);
                        }
                    }
                    Ok(resp) => {
                        view.studio.lua_error = Some(
                            resp.error
                                .unwrap_or_else(|| "Lua script evaluation failed".to_owned()),
                        );
                    }
                    Err(err) => {
                        view.studio.lua_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn studio_copy_lua_to_clipboard(&mut self, cx: &mut Context<Self>) {
        let raw = self.inputs.lua_editor.read(cx).value().to_string();
        let text = if raw.trim().is_empty() {
            generate_lua_preview(&self.studio.draft)
        } else {
            raw
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_banner(BannerTone::Success, "Copied Lua to clipboard");
        cx.notify();
    }

    pub(crate) fn studio_reset_lua_from_visual(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.studio.lua_user_edited = false;
        self.studio.lua_error = None;
        self.studio.lua_evaluating = false;
        self.studio.lua_eval_gen = self.studio.lua_eval_gen.wrapping_add(1);
        self.lua_eval_task = None;
        self.sync_lua_editor_now(true, window, cx);
        self.set_banner(BannerTone::Info, "Reset Lua script from visual layout");
        cx.notify();
    }

    fn deck_nudge_selected_widget(&mut self, dcol: i8, drow: i8, cx: &mut Context<Self>) {
        let Some((wid, cur_c, cur_r)) =
            self.selected_widget().map(|w| (w.id.clone(), w.col, w.row))
        else {
            return;
        };
        let next_c = (i16::from(cur_c) + i16::from(dcol)).max(0) as u8;
        let next_r = (i16::from(cur_r) + i16::from(drow)).max(0) as u8;
        self.deck_move_widget(&wid, next_c, next_r, cx);
    }

    fn deck_commit_widget_id(
        &mut self,
        candidate: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(old_id) = self.selected_widget_id.clone() else {
            return;
        };
        if candidate == old_id {
            return;
        }
        if !is_valid_identifier(candidate) {
            self.set_banner(
                BannerTone::Error,
                "Widget ID must be 1..=64 ASCII letters, digits, `_`, or `-`",
            );
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
            return;
        }
        if self
            .scene
            .as_ref()
            .is_some_and(|s| collect_all_scene_ids(s).contains(candidate))
        {
            self.set_banner(
                BannerTone::Error,
                format!("Widget ID `{candidate}` is already in use"),
            );
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
            return;
        }
        self.record_deck_undo();
        if let Some(ref mut scene) = self.scene {
            if let Some(act) = scene.actions.remove(&old_id) {
                scene.actions.insert(candidate.to_owned(), act);
            }
            for tab in &mut scene.tabs {
                if let Some(w) = tab.widgets.iter_mut().find(|w| w.id == old_id) {
                    candidate.clone_into(&mut w.id);
                }
            }
            self.selected_widget_id = Some(candidate.to_owned());
            self.mark_scene_dirty(cx);
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn deck_add_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        let new_id = add_tab(scene);
        self.deck_history.push_snapshot(before);
        self.active_tab_id = Some(new_id.clone());
        self.selected_widget_id = None;
        self.tab_editor_open = true;
        self.mark_scene_dirty(cx);
        self.sync_all_inputs_now(true, window, cx);
        self.set_banner(BannerTone::Success, format!("Created new tab `{new_id}`"));
        cx.notify();
    }

    pub(crate) fn deck_rename_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(old_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let new_title = self.inputs.tab_title.read(cx).value().to_string();
        let new_id = self.inputs.tab_id.read(cx).value().to_string();
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match rename_tab(scene, &old_id, &new_title, &new_id) {
            Ok(final_id) => {
                if *scene != before {
                    self.deck_history.push_snapshot(before);
                    self.mark_scene_dirty(cx);
                }
                self.active_tab_id = Some(final_id.clone());
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(BannerTone::Success, format!("Updated tab `{final_id}`"));
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_toggle_active_tab_scope(&mut self, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(ref mut scene) = self.scene
            && let Some(scope) = toggle_tab_scope(scene, &tab_id)
        {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            self.set_banner(
                BannerTone::Info,
                format!("Tab `{tab_id}` scope set to {}", scope.badge_label()),
            );
            cx.notify();
        }
    }

    pub(crate) fn deck_set_active_tab_target_id(
        &mut self,
        target_id: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(ref mut scene) = self.scene
            && set_tab_target_id(scene, &tab_id, target_id.map(ToOwned::to_owned))
        {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            let msg = match target_id {
                Some(tid) => format!("Bound tab `{tab_id}` to target `{tid}`"),
                None => format!("Cleared target binding on tab `{tab_id}`"),
            };
            self.set_banner(BannerTone::Info, msg);
            cx.notify();
        }
    }

    pub(crate) fn deck_set_default_tab(&mut self, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(ref mut scene) = self.scene
            && scene.active_tab != tab_id
            && set_default_tab(scene, &tab_id)
        {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            self.set_banner(
                BannerTone::Info,
                format!("Set `{tab_id}` as default boot tab"),
            );
            cx.notify();
        }
    }

    pub(crate) fn deck_delete_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match delete_tab(scene, &tab_id) {
            Ok(next_id) => {
                self.deck_history.push_snapshot(before);
                self.active_tab_id = Some(next_id);
                self.tab_editor_open = false;
                self.reconcile_selection();
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Deleted tab `{tab_id}` and cleaned up switch_tab actions"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_resize_tab_grid(
        &mut self,
        new_cols: u8,
        new_rows: u8,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.active_tab() {
            if tab.cols == new_cols && tab.rows == new_rows {
                return;
            }
            let blockers = find_grid_shrink_blockers(tab, new_cols, new_rows);
            if !blockers.is_empty() {
                self.shrink_blockers = blockers;
                self.set_banner(
                    BannerTone::Error,
                    format!(
                        "Cannot shrink to {new_cols}×{new_rows}: move or shrink {} highlighted widget(s) first",
                        self.shrink_blockers.len()
                    ),
                );
                cx.notify();
                return;
            }
        }
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        match resize_tab_grid(tab, new_cols, new_rows) {
            Ok(()) => {
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Tab grid updated to {new_cols}×{new_rows} — click Push to Deck"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_step_tab_cols(&mut self, delta: i8, cx: &mut Context<Self>) {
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

    pub(crate) fn deck_step_tab_rows(&mut self, delta: i8, cx: &mut Context<Self>) {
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

    pub(crate) fn deck_move_widget(
        &mut self,
        widget_id: &str,
        dest_col: u8,
        dest_row: u8,
        cx: &mut Context<Self>,
    ) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let prev_pos = tab
            .widgets
            .iter()
            .find(|w| w.id == widget_id)
            .map(|w| (w.col, w.row));
        match move_or_swap_widget_to_cell(tab, widget_id, dest_col, dest_row) {
            Ok((final_col, final_row, swapped_id)) => {
                self.selected_widget_id = Some(widget_id.to_owned());
                if prev_pos != Some((final_col, final_row)) {
                    self.deck_history.push_snapshot(before);
                    self.mark_scene_dirty(cx);
                    let msg = if let Some(other) = swapped_id {
                        format!("Swapped `{widget_id}` ↔ `{other}` — Push to Deck to save")
                    } else {
                        format!(
                            "Moved `{widget_id}` to ({final_col}, {final_row}) — Push to Deck to save"
                        )
                    };
                    self.set_banner(BannerTone::Info, msg);
                }
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_resize_selected_span(
        &mut self,
        new_col_span: u8,
        new_row_span: u8,
        cx: &mut Context<Self>,
    ) {
        let Some(wid) = self.selected_widget_id.clone() else {
            return;
        };
        if self
            .selected_widget()
            .is_some_and(|w| w.col_span == new_col_span && w.row_span == new_row_span)
        {
            return;
        }
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        match resize_widget_span(tab, &wid, new_col_span, new_row_span) {
            Ok(()) => {
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Resized `{wid}` to {new_col_span}×{new_row_span}"),
                );
            }
            Err(msg) => self.set_banner(BannerTone::Error, msg),
        }
        cx.notify();
    }

    pub(crate) fn deck_step_selected_span(&mut self, dcol: i8, drow: i8, cx: &mut Context<Self>) {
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

    pub(crate) fn deck_step_widget_radius(&mut self, delta: i16, cx: &mut Context<Self>) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(w) = self.selected_widget_mut() {
            let cur = i16::from(w.radius_px.unwrap_or(10));
            let next = Some((cur + delta).clamp(0, 64) as u8);
            if w.radius_px != next {
                w.radius_px = next;
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn deck_step_widget_border(&mut self, delta: i16, cx: &mut Context<Self>) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(w) = self.selected_widget_mut() {
            let cur = i16::from(w.border_px.unwrap_or(1));
            let next = Some((cur + delta).clamp(0, 8) as u8);
            if w.border_px != next {
                w.border_px = next;
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn deck_drop_template_at_cell(
        &mut self,
        template_id: &str,
        col: u8,
        row: u8,
        window: &mut Window,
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
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_meta_widget_at(scene, &tab_id, &tpl, col, row) {
            Ok(wid) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(wid.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.prefetch_visible_icons(cx);
                self.set_banner(
                    BannerTone::Success,
                    format!(
                        "Dropped `{}` ({wid}) at ({col}, {row}) — Push to Deck to deploy",
                        tpl.name
                    ),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn deck_add_template_auto(
        &mut self,
        template_id: &str,
        window: &mut Window,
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
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_meta_widget_into_scene(scene, &tab_id, &tpl) {
            Ok(wid) => {
                self.deck_history.push_snapshot(before);
                self.selected_widget_id = Some(wid.clone());
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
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

    // --- Unified Live Data Binding & Action Builder Actions ---

    pub(crate) fn apply_target_binding(
        &mut self,
        bind: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.active_page {
            ActivePage::DeckConsole => {
                let Some(before) = self.scene.clone() else {
                    return;
                };
                if let Some(w) = self.selected_widget_mut()
                    && w.bind != bind
                {
                    w.bind.clone_from(&bind);
                    self.deck_history.push_snapshot(before);
                    self.mark_scene_dirty(cx);
                }
            }
            ActivePage::MetaWidgetStudio => {
                let idx = self.studio.selected_node_idx;
                if self
                    .studio
                    .draft
                    .nodes
                    .get(idx)
                    .is_some_and(|n| n.bind != bind)
                {
                    self.record_studio_undo();
                    if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                        n.bind.clone_from(&bind);
                        self.mark_studio_dirty();
                    }
                }
            }
            ActivePage::Displays => return,
        }
        self.sync_all_inputs_now(true, window, cx);
        let msg = bind.map_or_else(
            || "Cleared live data binding".to_owned(),
            |b| format!("Bound live data key `{b}`"),
        );
        self.set_banner(BannerTone::Info, msg);
        cx.notify();
    }

    pub(crate) fn select_action_builder_kind(
        &mut self,
        kind: ActionKindChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.action_draft = ActionDraft::default_for_kind(kind);
        self.sync_action_inputs_now(true, window, cx);
        self.apply_current_action_draft(cx);
    }

    fn read_action_draft_from_inputs(&mut self, cx: &App) -> Option<serde_json::Value> {
        self.action_draft.primary = self.inputs.action_primary.read(cx).value().to_string();
        self.action_draft.secondary = self.inputs.action_secondary.read(cx).value().to_string();
        if let Ok(n) = self
            .inputs
            .action_number
            .read(cx)
            .value()
            .trim()
            .parse::<i32>()
        {
            self.action_draft.number = match self.action_draft.kind {
                ActionKindChoice::VolumeStep => volume_step_pct_to_wire(n),
                ActionKindChoice::VolumeSet => volume_set_pct_to_wire(n),
                _ => n,
            };
        }
        self.action_draft.to_json()
    }

    pub(crate) fn test_current_action_draft(&mut self, cx: &mut Context<Self>) {
        let Some(action) = self.read_action_draft_from_inputs(cx) else {
            self.set_banner(BannerTone::Info, "Select an action before testing");
            cx.notify();
            return;
        };
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.test_action(&action) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(outcome) if outcome.ok && outcome.simulated => {
                        view.set_banner(
                            BannerTone::Info,
                            format!("Simulated: {}", outcome.message),
                        );
                    }
                    Ok(outcome) if outcome.ok => {
                        view.set_banner(BannerTone::Success, outcome.message);
                    }
                    Ok(outcome) => {
                        view.set_banner(BannerTone::Error, outcome.message);
                    }
                    Err(HubClientError::ApiError {
                        status: 422,
                        message,
                        ..
                    }) => {
                        view.set_banner(
                            BannerTone::Error,
                            format!("Action test failed: {message}"),
                        );
                    }
                    Err(HubClientError::ApiError { status: 404, .. }) => {
                        view.set_banner(
                            BannerTone::Error,
                            "Hub does not support POST /api/v1/actions/test (HTTP 404)",
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn apply_current_action_draft(&mut self, cx: &mut Context<Self>) {
        let encoded = self.read_action_draft_from_inputs(cx);

        match self.active_page {
            ActivePage::DeckConsole => {
                let Some(wid) = self.selected_widget_id.clone() else {
                    return;
                };
                let Some(before) = self.scene.clone() else {
                    return;
                };
                if let Some(ref mut scene) = self.scene {
                    if scene.actions.get(&wid) == encoded.as_ref() {
                        return;
                    }
                    self.deck_history.push_snapshot(before);
                    if let Some(val) = encoded {
                        scene.actions.insert(wid.clone(), val);
                        self.set_banner(
                            BannerTone::Info,
                            format!("Updated action for `{wid}` — click Push to Deck"),
                        );
                    } else {
                        scene.actions.remove(&wid);
                        self.set_banner(BannerTone::Info, format!("Cleared action for `{wid}`"));
                    }
                    self.mark_scene_dirty(cx);
                }
            }
            ActivePage::MetaWidgetStudio => {
                let idx = self.studio.selected_node_idx;
                if idx >= self.studio.draft.nodes.len() {
                    return;
                }
                let current_act = self.studio.draft.nodes[idx]
                    .id
                    .as_deref()
                    .and_then(|nid| self.studio.draft.default_actions.get(nid));
                if current_act == encoded.as_ref() {
                    return;
                }
                let before = self.studio.draft.clone();
                if let Some(val) = encoded {
                    if let Some(nid) = ensure_node_id(&mut self.studio.draft.nodes, idx) {
                        self.studio_history.push_snapshot(before);
                        self.studio.draft.default_actions.insert(nid.clone(), val);
                        self.mark_studio_dirty();
                        self.inputs_sync_needed = true;
                        self.set_banner(
                            BannerTone::Info,
                            format!(
                                "Bound `{}` action to node `{nid}`",
                                self.action_draft.kind.label()
                            ),
                        );
                    }
                } else if let Some(nid) = self.studio.draft.nodes[idx].id.clone() {
                    self.studio_history.push_snapshot(before);
                    self.studio.draft.default_actions.remove(&nid);
                    self.mark_studio_dirty();
                    self.set_banner(
                        BannerTone::Info,
                        format!("Cleared action binding for `{nid}`"),
                    );
                }
            }
            ActivePage::Displays => return,
        }
        cx.notify();
    }

    // --- State-Based Icons & Searchable Lucide Icon Picker ---

    pub(crate) fn toggle_icon_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.icon_picker.open = !self.icon_picker.open;
        if self.icon_picker.open {
            if !self.icon_picker.catalog_loaded && !self.icon_picker.catalog_fetching {
                self.fetch_icon_catalog(cx);
            }
            self.prefetch_visible_icons(cx);
            let handle = self.inputs.icon_search.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    pub(crate) fn set_icon_picker_category(&mut self, cat: &'static str, cx: &mut Context<Self>) {
        cat.clone_into(&mut self.icon_picker.category);
        self.icon_picker.visible_limit = ICON_PICKER_PAGE_STEP;
        self.prefetch_visible_icons(cx);
        cx.notify();
    }

    pub(crate) fn icon_picker_show_more(&mut self, cx: &mut Context<Self>) {
        self.icon_picker.visible_limit = self
            .icon_picker
            .visible_limit
            .saturating_add(ICON_PICKER_PAGE_STEP);
        self.prefetch_visible_icons(cx);
        cx.notify();
    }

    fn mutate_target_icon_slot(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Option<IconSpec>),
    ) {
        let slot = self.icon_picker.slot;
        let changed = match self.active_page {
            ActivePage::DeckConsole => {
                let Some(before) = self.scene.clone() else {
                    return;
                };
                if let Some(w) = self.selected_widget_mut() {
                    let target = match slot {
                        IconSlot::Default => &mut w.icon,
                        IconSlot::Active => &mut w.active_icon,
                    };
                    let prev_slot = target.clone();
                    edit(target);
                    if *target == prev_slot {
                        false
                    } else {
                        self.deck_history.push_snapshot(before);
                        self.mark_scene_dirty(cx);
                        true
                    }
                } else {
                    false
                }
            }
            ActivePage::MetaWidgetStudio => {
                let idx = self.studio.selected_node_idx;
                let Some(prev_slot) = self.studio.draft.nodes.get(idx).map(|n| match slot {
                    IconSlot::Default => n.icon.clone(),
                    IconSlot::Active => n.active_icon.clone(),
                }) else {
                    return;
                };
                let mut next_slot = prev_slot.clone();
                edit(&mut next_slot);
                if next_slot == prev_slot {
                    false
                } else {
                    self.record_studio_undo();
                    if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                        match slot {
                            IconSlot::Default => n.icon = next_slot,
                            IconSlot::Active => n.active_icon = next_slot,
                        }
                        self.mark_studio_dirty();
                        true
                    } else {
                        false
                    }
                }
            }
            ActivePage::Displays => false,
        };
        if changed {
            self.prefetch_visible_icons(cx);
            cx.notify();
        }
    }

    pub(crate) fn apply_picked_icon_name(&mut self, name: &str, cx: &mut Context<Self>) {
        let owned = name.to_owned();
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(existing) = slot.as_mut() {
                existing.name = owned;
            } else {
                *slot = Some(IconSpec::named(&owned));
            }
        });
    }

    pub(crate) fn clear_target_icon(&mut self, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            *slot = None;
        });
    }

    pub(crate) fn set_target_icon_tint(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(spec) = slot.as_mut() {
                spec.color_rgb = color.map(|c| c & MAX_RGB_COLOR);
            }
        });
    }

    pub(crate) fn step_target_icon_size(&mut self, delta: i16, cx: &mut Context<Self>) {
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

    pub(crate) fn set_target_icon_stroke(&mut self, sw_x10: u8, cx: &mut Context<Self>) {
        self.mutate_target_icon_slot(cx, |slot| {
            if let Some(spec) = slot.as_mut() {
                spec.stroke_width_x10 = Some(sw_x10);
            }
        });
    }

    pub(crate) fn set_target_active_bg(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        let masked = color.map(|c| c & MAX_RGB_COLOR);
        match self.active_page {
            ActivePage::DeckConsole => {
                let Some(before) = self.scene.clone() else {
                    return;
                };
                if let Some(w) = self.selected_widget_mut()
                    && w.active_bg_rgb != masked
                {
                    w.active_bg_rgb = masked;
                    self.deck_history.push_snapshot(before);
                    self.mark_scene_dirty(cx);
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                let idx = self.studio.selected_node_idx;
                if self
                    .studio
                    .draft
                    .nodes
                    .get(idx)
                    .is_some_and(|n| n.active_bg_rgb != masked)
                {
                    self.record_studio_undo();
                    if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                        n.active_bg_rgb = masked;
                        self.mark_studio_dirty();
                        cx.notify();
                    }
                }
            }
            ActivePage::Displays => {}
        }
    }

    pub(crate) fn set_target_active_fg(&mut self, color: Option<u32>, cx: &mut Context<Self>) {
        let masked = color.map(|c| c & MAX_RGB_COLOR);
        match self.active_page {
            ActivePage::DeckConsole => {
                let Some(before) = self.scene.clone() else {
                    return;
                };
                if let Some(w) = self.selected_widget_mut()
                    && w.active_fg_rgb != masked
                {
                    w.active_fg_rgb = masked;
                    self.deck_history.push_snapshot(before);
                    self.mark_scene_dirty(cx);
                    cx.notify();
                }
            }
            ActivePage::MetaWidgetStudio => {
                let idx = self.studio.selected_node_idx;
                if self
                    .studio
                    .draft
                    .nodes
                    .get(idx)
                    .is_some_and(|n| n.active_fg_rgb != masked)
                {
                    self.record_studio_undo();
                    if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
                        n.active_fg_rgb = masked;
                        self.mark_studio_dirty();
                        cx.notify();
                    }
                }
            }
            ActivePage::Displays => {}
        }
    }

    // --- Selection & Hub Mutations ---

    pub(crate) fn select_tab(
        &mut self,
        tab_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_root(window, cx);
        self.hotkey_capture_active = false;
        self.active_tab_id = Some(tab_id);
        self.selected_widget_id = self
            .active_tab()
            .and_then(|t| t.widgets.first().map(|w| w.id.clone()));
        self.shrink_blockers.clear();
        self.sync_all_inputs_now(true, window, cx);
        cx.notify();
    }

    pub(crate) fn select_widget(
        &mut self,
        widget_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_root(window, cx);
        self.hotkey_capture_active = false;
        self.selected_widget_id = Some(widget_id);
        self.sync_all_inputs_now(true, window, cx);
        cx.notify();
    }

    pub(crate) fn set_active_target(&mut self, target_id: String, cx: &mut Context<Self>) {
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

    pub(crate) fn send_ping_toast(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.send_toast("Ping from OpenPlaten", 2500, None) })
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

    pub(crate) fn apply_preset_to_selected(
        &mut self,
        preset_rgb: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(widget) = self.selected_widget_mut() {
            apply_color_preset(widget, preset_rgb);
            if self.scene.as_ref() != Some(&before) {
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    "Updated widget color locally — click Push to Deck to apply to deck",
                );
                cx.notify();
            }
        }
    }

    pub(crate) fn step_selected_value(&mut self, delta_pct: i32, cx: &mut Context<Self>) {
        let Some(before) = self.scene.clone() else {
            return;
        };
        if let Some(widget) = self.selected_widget_mut()
            && step_widget_value(widget, delta_pct)
            && self.scene.as_ref() != Some(&before)
        {
            self.deck_history.push_snapshot(before);
            self.mark_scene_dirty(cx);
            self.inputs_sync_needed = true;
            cx.notify();
        }
    }

    pub(crate) fn discard_local_scene_edits(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref server) = self.server_scene {
            self.scene = Some(server.clone());
            self.scene_dirty = false;
            self.auto_sync_task = None;
            self.auto_sync_pending = false;
            self.scene_edit_gen = self.scene_edit_gen.wrapping_add(1);
            self.shrink_blockers.clear();
            self.reconcile_selection();
            self.sync_all_inputs_now(true, window, cx);
            self.prefetch_visible_icons(cx);
            self.set_banner(BannerTone::Info, "Discarded unsaved local scene edits");
            cx.notify();
        }
    }

    pub(crate) fn push_scene(&mut self, cx: &mut Context<Self>) {
        let Some(scene_to_push) = self.scene.clone() else {
            return;
        };
        if self.in_flight.mutation {
            return;
        }
        self.in_flight.mutation = true;
        let pushed_gen = self.scene_edit_gen;
        let profile_id = self.editing_profile_id.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.put_profile_scene(&profile_id, &scene_to_push) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(updated) => {
                        let rev = updated.revision;
                        let prof_name =
                            profile_display_label(&view.editing_profile_id, &view.profiles);
                        let deck_summary = view
                            .profiles
                            .iter()
                            .find(|p| p.id == view.editing_profile_id)
                            .map_or_else(
                                || "decks".to_owned(),
                                |p| profile_assignment_summary(p, &view.devices),
                            );
                        view.bump_poll_epoch();
                        if let Some(prof) = view
                            .profiles
                            .iter_mut()
                            .find(|p| p.id == view.editing_profile_id)
                        {
                            prof.revision = rev;
                        }
                        view.server_scene = Some(updated.clone());
                        if view.scene_edit_gen == pushed_gen {
                            view.scene = Some(updated);
                            view.scene_dirty = false;
                            view.auto_sync_task = None;
                            view.auto_sync_pending = false;
                            view.reconcile_selection();
                            view.inputs_sync_needed = true;
                            view.set_banner(
                                BannerTone::Success,
                                format!("Saved {prof_name} (rev {rev}) · {deck_summary}"),
                            );
                        } else {
                            view.set_banner(
                                BannerTone::Info,
                                format!(
                                    "Saved {prof_name} rev {rev}; newer local edits remain unsaved"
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

    // --- Multi-Display Profiles & Per-Device Display Power Actions ---

    pub(crate) fn open_new_profile_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_profile_form_open = true;
        self.new_profile_name.clear();
        self.new_profile_error = None;
        self.new_profile_clone_from
            .clone_from(&self.editing_profile_id);
        self.syncing_inputs = true;
        self.inputs.profile_name.update(cx, |s, cx| {
            s.set_value(String::new(), window, cx);
        });
        self.syncing_inputs = false;
        let fh = self.inputs.profile_name.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    pub(crate) fn close_new_profile_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_profile_form_open = false;
        self.new_profile_name.clear();
        self.new_profile_error = None;
        self.syncing_inputs = true;
        self.inputs.profile_name.update(cx, |s, cx| {
            s.set_value(String::new(), window, cx);
        });
        self.syncing_inputs = false;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    pub(crate) fn submit_new_profile_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_name = self.inputs.profile_name.read(cx).value().trim().to_owned();
        if raw_name.is_empty() {
            self.new_profile_error = Some("Enter a profile name first.".to_owned());
            cx.notify();
            return;
        }
        let mut display_name = String::new();
        push_bounded_utf8(&mut display_name, &raw_name, MAX_PROFILE_NAME_LEN, false);
        let slug = sanitize_profile_slug(&display_name);
        if validate_profile_id(&slug).is_err() {
            self.new_profile_error =
                Some("Name must include at least one letter or number.".to_owned());
            cx.notify();
            return;
        }
        if slug == DEFAULT_PROFILE_ID {
            self.new_profile_error =
                Some("`default` is reserved — choose another name.".to_owned());
            cx.notify();
            return;
        }
        if self.profiles.iter().any(|p| p.id == slug) {
            self.new_profile_error = Some(format!("Layout `{slug}` already exists."));
            cx.notify();
            return;
        }
        let clone_from = self.new_profile_clone_from.clone();
        let client = self.client.clone();
        self.new_profile_error = None;
        self.close_new_profile_form(window, cx);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let created =
                        client.create_profile(&slug, Some(&display_name), Some(&clone_from))?;
                    let profiles = client.list_profiles().ok().map(|r| r.profiles);
                    Ok::<_, HubClientError>((created, profiles))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok((created, profiles)) => {
                        view.bump_poll_epoch();
                        if let Some(list) = profiles {
                            view.profiles = list;
                        } else {
                            view.profiles.push(created.clone());
                        }
                        view.set_banner(
                            BannerTone::Success,
                            format!("Created layout profile `{}`", created.name),
                        );
                    }
                    Err(err) => {
                        view.new_profile_form_open = true;
                        view.new_profile_error = Some(err.to_string());
                        view.handle_mutation_error(&err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn request_switch_editing_profile(
        &mut self,
        target_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if target_id == self.editing_profile_id {
            self.profile_popover_open = false;
            self.pending_profile_switch = None;
            cx.notify();
            return;
        }
        if self.scene_dirty {
            self.pending_profile_switch = Some(target_id);
            cx.notify();
            return;
        }
        self.switch_editing_profile(target_id, window, cx);
    }

    pub(crate) fn save_and_switch_editing_profile(
        &mut self,
        target_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(scene_to_push) = self.scene.clone() else {
            self.switch_editing_profile(target_id, window, cx);
            return;
        };
        let current_id = self.editing_profile_id.clone();
        let client = self.client.clone();
        self.profile_popover_open = false;
        self.pending_profile_switch = None;
        self.auto_sync_task = None;
        self.auto_sync_pending = false;
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let _ = client.put_profile_scene(&current_id, &scene_to_push)?;
                    let next_scene = client.get_profile_scene(&target_id)?;
                    Ok::<_, HubClientError>((target_id, next_scene))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok((next_id, next_scene)) => {
                        view.apply_switched_profile_scene(next_id, next_scene, cx);
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_profile_in_designer(
        &mut self,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_active_page(ActivePage::DeckConsole, cx);
        if profile_id != self.editing_profile_id {
            self.switch_editing_profile(profile_id, window, cx);
        }
    }

    pub(crate) fn switch_editing_profile(
        &mut self,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.profile_popover_open = false;
        self.pending_profile_switch = None;
        self.auto_sync_task = None;
        self.auto_sync_pending = false;
        self.scene_dirty = false;
        self.bump_poll_epoch();
        self.deck_history = UndoHistory::default();
        self.shrink_blockers.clear();
        self.syncing_inputs = false;

        let client = self.client.clone();
        let req_id = profile_id.clone();
        let _ = window;
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.get_profile_scene(&req_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(scene) => view.apply_switched_profile_scene(profile_id, scene, cx),
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_switched_profile_scene(
        &mut self,
        profile_id: String,
        scene: SceneDocument,
        cx: &mut Context<Self>,
    ) {
        self.bump_poll_epoch();
        self.editing_profile_id = profile_id;
        self.scene = Some(scene.clone());
        self.server_scene = Some(scene);
        self.scene_dirty = false;
        self.auto_sync_task = None;
        self.auto_sync_pending = false;
        self.active_tab_id = None;
        self.selected_widget_id = None;
        self.deck_history = UndoHistory::default();
        self.reconcile_selection();
        self.inputs_sync_needed = true;
        self.inputs_force_sync_needed = true;
        self.prefetch_visible_icons(cx);
        let label = profile_display_label(&self.editing_profile_id, &self.profiles);
        self.set_banner(BannerTone::Info, format!("Editing layout: {label}"));
    }

    pub(crate) fn delete_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        if profile_id == DEFAULT_PROFILE_ID {
            return;
        }
        self.confirm_delete_profile_id = None;
        let client = self.client.clone();
        let was_editing = self.editing_profile_id == profile_id;
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let del = client.delete_profile(&profile_id)?;
                    let profiles = client.list_profiles().ok().map(|r| r.profiles);
                    let devices = client.devices().ok().map(|r| r.devices);
                    let default_scene = if was_editing {
                        client.get_profile_scene(DEFAULT_PROFILE_ID).ok()
                    } else {
                        None
                    };
                    Ok::<_, HubClientError>((del, profiles, devices, default_scene))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok((del, profiles, devices, default_scene)) => {
                        view.bump_poll_epoch();
                        if let Some(list) = profiles {
                            view.profiles = list;
                        } else {
                            view.profiles.retain(|p| p.id != del.id);
                        }
                        if let Some(devs) = devices {
                            view.devices = devs;
                        }
                        if was_editing {
                            if let Some(scene) = default_scene {
                                view.apply_switched_profile_scene(
                                    DEFAULT_PROFILE_ID.to_owned(),
                                    scene,
                                    cx,
                                );
                            } else {
                                DEFAULT_PROFILE_ID.clone_into(&mut view.editing_profile_id);
                            }
                        }
                        let msg = if del.reassigned_devices.is_empty() {
                            format!("Deleted layout profile `{}`", del.id)
                        } else {
                            format!(
                                "Deleted `{}` — {} deck(s) reverted to Default",
                                del.id,
                                del.reassigned_devices.len()
                            )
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

    pub(crate) fn assign_device_profile(
        &mut self,
        device_id: String,
        profile: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let target_id = profile
            .filter(|p| !p.is_empty())
            .unwrap_or(DEFAULT_PROFILE_ID)
            .to_owned();
        if self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .is_some_and(|d| d.scene_profile == target_id)
        {
            return;
        }
        let prev_profile = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map(|d| d.scene_profile.clone());
        if let Some(dev) = self.devices.iter_mut().find(|d| d.device_id == device_id) {
            dev.scene_profile.clone_from(&target_id);
        }
        self.device_save_feedback
            .insert(device_id.clone(), DeviceSaveFeedback::Saving);
        cx.notify();

        let client = self.client.clone();
        let req_dev = device_id.clone();
        let req_prof = (target_id != DEFAULT_PROFILE_ID).then_some(target_id.clone());
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let resp = client.set_device_profile(&req_dev, req_prof.as_deref())?;
                    let profiles = client.list_profiles().ok().map(|r| r.profiles);
                    Ok::<_, HubClientError>((resp, profiles))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok((resp, profiles)) => {
                        view.bump_poll_epoch();
                        if let Some(dev) = view
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == resp.device_id)
                        {
                            dev.scene_profile.clone_from(&resp.scene_profile);
                        }
                        if let Some(list) = profiles {
                            view.profiles = list;
                        }
                        view.device_save_feedback.insert(
                            resp.device_id,
                            DeviceSaveFeedback::Saved {
                                at: std::time::Instant::now(),
                            },
                        );
                    }
                    Err(err) => {
                        if let Some(prev) = prev_profile
                            && let Some(dev) =
                                view.devices.iter_mut().find(|d| d.device_id == device_id)
                        {
                            dev.scene_profile = prev;
                        }
                        view.device_save_feedback.insert(
                            device_id,
                            DeviceSaveFeedback::Error {
                                message: "Failed".to_owned(),
                            },
                        );
                        view.handle_mutation_error(&err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn make_independent_profile_copy(
        &mut self,
        device_id: String,
        device_name: &str,
        clone_from: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing_ids: Vec<String> = self.profiles.iter().map(|p| p.id.clone()).collect();
        let slug = unique_profile_slug(&device_id, existing_ids.iter().map(String::as_str));
        let mut display_name = String::new();
        push_bounded_utf8(&mut display_name, device_name, MAX_PROFILE_NAME_LEN, false);
        if display_name.trim().is_empty() {
            display_name.clone_from(&slug);
        }
        self.device_save_feedback
            .insert(device_id.clone(), DeviceSaveFeedback::Saving);
        let client = self.client.clone();
        let fb_device_id = device_id.clone();
        let dev_display_name = display_name.clone();
        let _ = window;
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let created =
                        client.create_profile(&slug, Some(&display_name), Some(&clone_from))?;
                    let _ = client.set_device_profile(&device_id, Some(&created.id))?;
                    let scene = client.get_profile_scene(&created.id)?;
                    let profiles = client.list_profiles().ok().map(|r| r.profiles);
                    let devices = client.devices().ok().map(|r| r.devices);
                    Ok::<_, HubClientError>((device_id, created, scene, profiles, devices))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok((dev_id, created, scene, profiles, devices)) => {
                        view.bump_poll_epoch();
                        if let Some(list) = profiles {
                            view.profiles = list;
                        } else {
                            view.profiles.push(created.clone());
                        }
                        if let Some(devs) = devices {
                            view.devices = devs;
                        }
                        view.device_save_feedback.insert(
                            dev_id,
                            DeviceSaveFeedback::Saved {
                                at: std::time::Instant::now(),
                            },
                        );
                        view.set_active_page(ActivePage::DeckConsole, cx);
                        view.apply_switched_profile_scene(created.id.clone(), scene, cx);
                        view.set_banner(
                            BannerTone::Success,
                            format!(
                                "Created independent layout `{}` for {dev_display_name}",
                                created.name
                            ),
                        );
                    }
                    Err(err) => {
                        view.device_save_feedback.insert(
                            fb_device_id,
                            DeviceSaveFeedback::Error {
                                message: "Failed".to_owned(),
                            },
                        );
                        view.handle_mutation_error(&err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn update_device_display_power(
        &mut self,
        device_id: String,
        cfg: DeviceDisplayPowerConfig,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = cfg.validate() {
            self.handle_mutation_error(&err);
            cx.notify();
            return;
        }
        let prev_cfg = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map(|d| d.display_power);
        if let Some(dev) = self.devices.iter_mut().find(|d| d.device_id == device_id) {
            dev.display_power = cfg;
        }
        self.device_save_feedback
            .insert(device_id.clone(), DeviceSaveFeedback::Saving);
        cx.notify();

        let client = self.client.clone();
        let req_dev = device_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.set_device_display_power(&req_dev, &cfg) })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(resp) => {
                        if let Some(dev) = view
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == resp.device_id)
                        {
                            dev.display_power = resp.display_power;
                        }
                        view.device_save_feedback.insert(
                            resp.device_id,
                            DeviceSaveFeedback::Saved {
                                at: std::time::Instant::now(),
                            },
                        );
                    }
                    Err(err) => {
                        if let Some(prev) = prev_cfg
                            && let Some(dev) =
                                view.devices.iter_mut().find(|d| d.device_id == device_id)
                        {
                            dev.display_power = prev;
                        }
                        view.device_save_feedback.insert(
                            device_id,
                            DeviceSaveFeedback::Error {
                                message: "Failed".to_owned(),
                            },
                        );
                        view.handle_mutation_error(&err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn resync_device(&mut self, device_id: String, cx: &mut Context<Self>) {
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

    pub(crate) fn resync_all_connected(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn release_device_serial(&mut self, device_id: String, cx: &mut Context<Self>) {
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

    pub(crate) fn reclaim_device_serial(&mut self, device_id: String, cx: &mut Context<Self>) {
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

    // --- 1-Click USB Wi-Fi & WSS Provisioning ---

    pub(crate) fn cycle_provision_usb_device(&mut self, cx: &mut Context<Self>) {
        if cycle_usb_device_selection(&mut self.provision.selected_usb_device_id, &self.devices) {
            cx.notify();
        }
    }

    pub(crate) fn reset_provision_wss_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.provision.reset_wss_url_to_auto(self.pairing.as_ref());
        let url = self.provision.hub_wss_url.clone();
        self.syncing_inputs = true;
        self.inputs.prov_wss_url.update(cx, |s, cx| {
            s.set_value(url, window, cx);
        });
        self.syncing_inputs = false;
        cx.notify();
    }

    pub(crate) fn submit_provision_net(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.provision.submitting || self.in_flight.mutation {
            return;
        }
        self.provision.wifi_ssid = self.inputs.prov_ssid.read(cx).value().to_string();
        self.provision.wifi_pass =
            Zeroizing::new(self.inputs.prov_pass.read(cx).value().to_string());
        self.provision.hub_wss_url = self.inputs.prov_wss_url.read(cx).value().to_string();
        // Immediately wipe the visible password input widget as well!
        self.syncing_inputs = true;
        self.inputs.prov_pass.update(cx, |s, cx| {
            s.set_value(String::new(), window, cx);
        });
        self.syncing_inputs = false;

        let Some(device_id) = self.provision.selected_usb_device_id.clone().or_else(|| {
            self.devices
                .iter()
                .find(|d| d.connected && d.transport == Some(ActiveTransport::Usb))
                .map(|d| d.device_id.clone())
        }) else {
            self.provision.clear_password();
            self.set_banner(
                BannerTone::Error,
                "Connect a deck over USB before pushing Wi-Fi & WSS credentials.",
            );
            cx.notify();
            return;
        };

        let suggested: Vec<String> = self
            .pairing
            .as_ref()
            .map_or_default(|p| p.suggested_wss_urls.clone());
        let req = match build_provision_request_and_clear_password(
            &self.provision.wifi_ssid,
            &mut self.provision.wifi_pass,
            &self.provision.hub_wss_url,
            &suggested,
        ) {
            Ok(req) => req,
            Err(msg) => {
                self.set_banner(BannerTone::Error, msg);
                cx.notify();
                return;
            }
        };

        self.provision.submitting = true;
        self.in_flight.mutation = true;
        let wss_port = self.pairing.as_ref().and_then(|p| p.wss_port);
        let client = self.client.clone();
        self.set_banner(
            BannerTone::Info,
            format!("Pushing Wi-Fi & WSS credentials to `{device_id}` over USB..."),
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.provision_net(&device_id, &req) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.provision.submitting = false;
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) if resp.ok => {
                        view.bump_poll_epoch();
                        view.set_banner(
                            BannerTone::Success,
                            format_provision_success_banner(wss_port, resp.wifi_ip.as_deref()),
                        );
                    }
                    Ok(resp) => {
                        let reason = resp
                            .err
                            .unwrap_or_else(|| "deck rejected provisioning payload".to_owned());
                        view.set_banner(
                            BannerTone::Error,
                            format!("Provisioning failed: {reason}"),
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- Meta-Widget Studio Actions (Dirty Guard, Sync Instances, Structural Ops, Layout) ---

    pub(crate) fn studio_select_template(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.studio.selected_template_id.as_deref() == Some(id) && !self.studio.dirty {
            return;
        }
        if self.studio.dirty {
            self.studio.pending_template_switch = Some(id.to_owned());
            cx.notify();
            return;
        }
        if self.studio.select_library_template(id) {
            self.studio_history.clear();
            self.bump_studio_edit_gen();
            self.sync_all_inputs_now(true, window, cx);
            self.prefetch_visible_icons(cx);
            cx.notify();
        }
    }

    pub(crate) fn studio_confirm_discard_and_switch(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(target_id) = self.studio.pending_template_switch.take()
            && self.studio.select_library_template(&target_id)
        {
            self.studio_history.clear();
            self.bump_studio_edit_gen();
            self.sync_all_inputs_now(true, window, cx);
            self.prefetch_visible_icons(cx);
            self.set_banner(
                BannerTone::Info,
                format!("Discarded unsaved edits and switched to `{target_id}`"),
            );
            cx.notify();
        }
    }

    pub(crate) fn studio_save_and_switch(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.studio.pending_template_switch.take();
        self.studio_save_meta_widget_impl(pending, false, cx);
    }

    pub(crate) fn studio_new_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_studio_undo();
        self.studio.create_new_custom();
        self.bump_studio_edit_gen();
        self.sync_all_inputs_now(true, window, cx);
        self.set_banner(
            BannerTone::Info,
            format!("Created custom template `{}`", self.studio.draft.id),
        );
        cx.notify();
    }

    pub(crate) fn studio_clone_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let orig_id = self.studio.draft.id.clone();
        self.record_studio_undo();
        let new_id = self.studio.clone_current_as_user();
        self.bump_studio_edit_gen();
        self.sync_all_inputs_now(true, window, cx);
        self.set_banner(
            BannerTone::Info,
            format!("Cloned `{orig_id}` -> editable user template `{new_id}`"),
        );
        cx.notify();
    }

    pub(crate) fn studio_select_node(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if idx < self.studio.draft.nodes.len() {
            self.focus_root(window, cx);
            self.hotkey_capture_active = false;
            self.studio.selected_node_idx = idx;
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn studio_select_node_no_win(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.studio.draft.nodes.len() {
            self.studio.selected_node_idx = idx;
            self.inputs_force_sync_needed = true;
            self.focus_root_needed = true;
            cx.notify();
        }
    }

    pub(crate) fn studio_add_primitive(
        &mut self,
        kind: CompositeNodeKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        match insert_node(&mut candidate_nodes, self.studio.selected_node_idx, kind) {
            Ok(new_idx) => {
                let before = self.studio.draft.clone();
                self.studio.draft.nodes = candidate_nodes;
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = new_idx;
                self.mark_studio_dirty();
                self.studio.node_tree_scroll.scroll_to_item(new_idx);
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    format!(
                        "Added {} (#{new_idx}) — {}/{} nodes",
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

    pub(crate) fn studio_move_node(&mut self, idx: usize, move_down: bool, cx: &mut Context<Self>) {
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        if let Some(new_idx) = move_node_sibling(&mut candidate_nodes, idx, move_down)
            && candidate_nodes != self.studio.draft.nodes
        {
            let before = self.studio.draft.clone();
            self.studio.draft.nodes = candidate_nodes;
            self.studio_history.push_snapshot(before);
            self.studio.selected_node_idx = new_idx;
            self.mark_studio_dirty();
            self.studio.node_tree_scroll.scroll_to_item(new_idx);
            self.inputs_force_sync_needed = true;
            cx.notify();
        }
    }

    pub(crate) fn studio_delete_node(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        let mut candidate_actions = self.studio.draft.default_actions.clone();
        match delete_node_subtree(&mut candidate_nodes, &mut candidate_actions, idx) {
            Ok(next_sel) => {
                let before = self.studio.draft.clone();
                self.studio.draft.nodes = candidate_nodes;
                self.studio.draft.default_actions = candidate_actions;
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = next_sel;
                self.mark_studio_dirty();
                self.sync_all_inputs_now(true, window, cx);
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

    pub(crate) fn studio_wrap_selected(
        &mut self,
        kind: CompositeNodeKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.studio.selected_node_idx;
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        match wrap_node_in_container(&mut candidate_nodes, idx, kind) {
            Ok(wrap_idx) => {
                let before = self.studio.draft.clone();
                self.studio.draft.nodes = candidate_nodes;
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = wrap_idx;
                self.mark_studio_dirty();
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Wrapped #{idx} in {} (#{wrap_idx})", kind.display_name()),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn studio_flip_selected(&mut self, cx: &mut Context<Self>) {
        let idx = self.studio.selected_node_idx;
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        if flip_container_direction(&mut candidate_nodes, idx) {
            let before = self.studio.draft.clone();
            self.studio.draft.nodes = candidate_nodes;
            self.studio_history.push_snapshot(before);
            self.mark_studio_dirty();
            cx.notify();
        }
    }

    pub(crate) fn studio_unwrap_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let idx = self.studio.selected_node_idx;
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        let mut candidate_actions = self.studio.draft.default_actions.clone();
        match unwrap_container_node(&mut candidate_nodes, &mut candidate_actions, idx) {
            Ok(next_idx) => {
                let before = self.studio.draft.clone();
                self.studio.draft.nodes = candidate_nodes;
                self.studio.draft.default_actions = candidate_actions;
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = next_idx;
                self.mark_studio_dirty();
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(BannerTone::Info, format!("Unwrapped container #{idx}"));
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn studio_duplicate_selected(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.studio.selected_node_idx;
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        let mut candidate_actions = self.studio.draft.default_actions.clone();
        match duplicate_node_subtree(&mut candidate_nodes, &mut candidate_actions, idx) {
            Ok(dup_idx) => {
                let before = self.studio.draft.clone();
                self.studio.draft.nodes = candidate_nodes;
                self.studio.draft.default_actions = candidate_actions;
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = dup_idx;
                self.mark_studio_dirty();
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Info,
                    format!("Duplicated node #{idx} -> #{dup_idx}"),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    /// Safe `Clear ID`: NEVER silently destroys a node's `default_actions`!
    pub(crate) fn studio_safe_clear_node_id(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.studio.selected_node_idx;
        let Some(old_id) = self.studio.draft.nodes.get(idx).and_then(|n| n.id.clone()) else {
            return;
        };
        if self.studio.draft.default_actions.contains_key(&old_id) {
            self.set_banner(
                BannerTone::Error,
                format!(
                    "Node `{old_id}` has a bound action — set Action to Unbound first before clearing its ID (action preserved)."
                ),
            );
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
            return;
        }
        self.record_studio_undo();
        if let Some(n) = self.studio.draft.nodes.get_mut(idx) {
            n.id = None;
            self.mark_studio_dirty();
            self.sync_all_inputs_now(true, window, cx);
            self.set_banner(
                BannerTone::Info,
                format!("Cleared ID `{old_id}` on node #{idx}"),
            );
            cx.notify();
        }
    }

    fn studio_commit_node_id(
        &mut self,
        candidate: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.studio.selected_node_idx;
        if idx >= self.studio.draft.nodes.len() {
            return;
        }
        let old_id = self.studio.draft.nodes[idx].id.clone();
        if candidate.is_empty() {
            if old_id.is_some() {
                self.studio_safe_clear_node_id(window, cx);
            }
            return;
        }
        if old_id.as_deref() == Some(candidate) {
            return;
        }
        if !is_valid_identifier(candidate) {
            self.set_banner(
                BannerTone::Error,
                "Node ID must be 1..=64 ASCII letters, digits, `_`, or `-`",
            );
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
            return;
        }
        self.record_studio_undo();
        let collision = self
            .studio
            .draft
            .nodes
            .iter()
            .enumerate()
            .any(|(i, n)| i != idx && n.id.as_deref() == Some(candidate));
        let final_id = if collision {
            crate::studio::next_unique_node_id(&self.studio.draft.nodes, candidate)
        } else {
            candidate.to_owned()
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
        self.mark_studio_dirty();
        self.sync_all_inputs_now(true, window, cx);
        cx.notify();
    }

    pub(crate) fn studio_set_span(&mut self, col_span: u8, row_span: u8, cx: &mut Context<Self>) {
        if self.studio.draft.default_col_span == col_span
            && self.studio.draft.default_row_span == row_span
        {
            return;
        }
        self.record_studio_undo();
        self.studio.draft.default_col_span = col_span;
        self.studio.draft.default_row_span = row_span;
        self.mark_studio_dirty();
        cx.notify();
    }

    pub(crate) fn studio_step_span(&mut self, dcol: i8, drow: i8, cx: &mut Context<Self>) {
        let next_col_span = (i16::from(self.studio.draft.default_col_span) + i16::from(dcol))
            .clamp(1, i16::from(MAX_UI_COLS_PER_TAB)) as u8;
        let next_row_span = (i16::from(self.studio.draft.default_row_span) + i16::from(drow))
            .clamp(1, i16::from(MAX_UI_ROWS_PER_TAB)) as u8;
        self.studio_set_span(next_col_span, next_row_span, cx);
    }

    pub(crate) fn studio_drop_palette_at(
        &mut self,
        target_idx: usize,
        kind: CompositeNodeKind,
        mode: TreeDropMode,
        cx: &mut Context<Self>,
    ) {
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        match insert_node_at(&mut candidate_nodes, target_idx, kind, mode) {
            Ok(new_idx) => {
                let before = self.studio.draft.clone();
                self.studio.draft.nodes = candidate_nodes;
                self.studio_history.push_snapshot(before);
                self.studio.selected_node_idx = new_idx;
                self.mark_studio_dirty();
                self.studio.node_tree_scroll.scroll_to_item(new_idx);
                self.inputs_force_sync_needed = true;
                self.set_banner(
                    BannerTone::Info,
                    format!("Dropped {} at #{new_idx}", kind.display_name()),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn studio_drop_node_at(
        &mut self,
        src_idx: usize,
        target_idx: usize,
        mode: TreeDropMode,
        cx: &mut Context<Self>,
    ) {
        let mut candidate_nodes = self.studio.draft.nodes.clone();
        match reparent_or_reorder_node(&mut candidate_nodes, src_idx, target_idx, mode) {
            Ok(new_idx) => {
                if candidate_nodes != self.studio.draft.nodes {
                    let before = self.studio.draft.clone();
                    self.studio.draft.nodes = candidate_nodes;
                    self.studio_history.push_snapshot(before);
                    self.studio.selected_node_idx = new_idx;
                    self.mark_studio_dirty();
                    self.studio.node_tree_scroll.scroll_to_item(new_idx);
                    self.inputs_force_sync_needed = true;
                    self.set_banner(
                        BannerTone::Info,
                        format!("Moved node #{src_idx} -> #{new_idx}"),
                    );
                }
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    fn mutate_selected_studio_node(&mut self, edit: impl FnOnce(&mut CompositeNode)) -> bool {
        let idx = self.studio.selected_node_idx;
        let Some(mut candidate) = self.studio.draft.nodes.get(idx).cloned() else {
            return false;
        };
        edit(&mut candidate);
        if self.studio.draft.nodes.get(idx) == Some(&candidate) {
            return false;
        }
        self.record_studio_undo();
        if let Some(node) = self.studio.draft.nodes.get_mut(idx) {
            *node = candidate;
            self.mark_studio_dirty();
            return true;
        }
        false
    }

    pub(crate) fn studio_set_sizing_mode(
        &mut self,
        mode: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutate_selected_studio_node(|n| match mode {
            "hug" => {
                n.grow = None;
                n.w_px = None;
                n.h_px = None;
            }
            "fill" => {
                n.grow = Some(n.grow.unwrap_or(1).max(1));
                n.w_px = None;
                n.h_px = None;
            }
            "fixed" => {
                n.grow = None;
                if n.w_px.is_none() {
                    n.w_px = Some(64);
                }
                if n.h_px.is_none() {
                    n.h_px = Some(40);
                }
            }
            _ => {}
        }) {
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn studio_toggle_node_square(&mut self, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            let next = !n.square.unwrap_or(false);
            n.square = if next { Some(true) } else { None };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_align_main(&mut self, val: &'static str, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.align_main = if val == "start" {
                None
            } else {
                Some(val.to_owned())
            };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_align_cross(&mut self, val: &'static str, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.align_cross = if val == "center" {
                None
            } else {
                Some(val.to_owned())
            };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_text_align(&mut self, val: &'static str, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.text_align = if val == "left" {
                None
            } else {
                Some(val.to_owned())
            };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_max_lines(&mut self, ml: u8, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.max_lines = Some(ml.clamp(1, 3));
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_toggle_scroll_text(&mut self, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            let next = !n.scroll_text.unwrap_or(false);
            n.scroll_text = if next { Some(true) } else { None };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_icon_pos(&mut self, val: &'static str, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.icon_pos = if val == "left" {
                None
            } else {
                Some(val.to_owned())
            };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_image_fit(&mut self, val: &'static str, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.image_fit = if val == "auto" {
                None
            } else {
                Some(val.to_owned())
            };
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_node_font_size(&mut self, fs: u8, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            n.font_size = Some(fs);
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_toggle_node_vertical(&mut self, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            let next = !n.vertical.unwrap_or(false);
            n.vertical = Some(next);
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_step_node_value(&mut self, delta_pct: i32, cx: &mut Context<Self>) {
        if self.mutate_selected_studio_node(|n| {
            let _ = step_node_value(n, delta_pct);
        }) {
            cx.notify();
        }
    }

    pub(crate) fn studio_set_node_bg(
        &mut self,
        color: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutate_selected_studio_node(|n| {
            n.bg_rgb = color.map(|c| c & MAX_RGB_COLOR);
        }) {
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn studio_set_node_fg(
        &mut self,
        color: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutate_selected_studio_node(|n| {
            n.fg_rgb = color.map(|c| c & MAX_RGB_COLOR);
        }) {
            self.sync_all_inputs_now(true, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn studio_save_meta_widget(&mut self, cx: &mut Context<Self>) {
        self.studio_save_meta_widget_impl(None, false, cx);
    }

    pub(crate) fn studio_save_and_apply_to_deck(&mut self, cx: &mut Context<Self>) {
        self.studio_save_meta_widget_impl(None, true, cx);
    }

    #[allow(clippy::too_many_lines)]
    fn studio_save_meta_widget_impl(
        &mut self,
        switch_after_save: Option<String>,
        sync_instances_after: bool,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight.mutation {
            return;
        }
        let pushed_gen = self.studio_edit_gen;
        let mut tpl = self.studio.draft.clone();
        tpl.source = MetaWidgetSource::User;
        if self.studio.lua_user_edited && self.studio.lua_error.is_none() {
            let editor_src = self.inputs.lua_editor.read(cx).value().to_string();
            tpl.lua_code = Some(if editor_src.trim().is_empty() {
                generate_lua_preview(&tpl)
            } else {
                editor_src
            });
        } else {
            tpl.lua_code = Some(generate_lua_preview(&tpl));
        }
        let save_id = tpl.id.clone();

        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let saved = client.put_meta_widget(&save_id, &tpl)?;
                    let refreshed = client.list_meta_widgets().ok().map(|r| r.templates);
                    let synced = if sync_instances_after {
                        let req = SyncInstancesRequest {
                            widget_ids: None,
                            preserve_span: Some(true),
                            preserve_custom_actions: Some(true),
                        };
                        client
                            .sync_meta_widget_instances(&saved.template.id, &req)
                            .ok()
                    } else {
                        None
                    };
                    Ok::<_, HubClientError>((saved.template, refreshed, synced))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok((saved, maybe_list, maybe_synced)) => {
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
                        view.studio.last_saved_template_id = Some(saved.id.clone());
                        if let Some(sync_resp) = maybe_synced {
                            view.server_scene = Some(sync_resp.scene.clone());
                            view.scene = Some(sync_resp.scene);
                            view.scene_dirty = false;
                            view.reconcile_selection();
                        }
                        if let Some(target_id) = switch_after_save
                            && view.studio.select_library_template(&target_id)
                        {
                            view.studio_history.clear();
                            view.bump_studio_edit_gen();
                            view.inputs_force_sync_needed = true;
                            view.lua_force_sync_needed = true;
                            view.prefetch_visible_icons(cx);
                            view.set_banner(
                                BannerTone::Success,
                                format!("Saved \"{}\" and switched templates", saved.name),
                            );
                        } else if view.studio_edit_gen == pushed_gen {
                            view.studio.selected_template_id = Some(saved.id.clone());
                            view.studio.draft = saved.clone();
                            view.studio.dirty = false;
                            view.studio.lua_user_edited = false;
                            view.studio.lua_error = None;
                            view.studio.clamp_selected_node();
                            view.inputs_force_sync_needed = true;
                            view.lua_force_sync_needed = true;
                            let msg = if sync_instances_after {
                                format!(
                                    "Saved \"{}\" and updated placed widgets on your deck",
                                    saved.name
                                )
                            } else {
                                format!("Saved \"{}\"", saved.name)
                            };
                            view.set_banner(BannerTone::Success, msg);
                        } else {
                            view.set_banner(
                                BannerTone::Info,
                                format!(
                                    "Saved \"{}\"; newer local Studio edits remain unsaved",
                                    saved.name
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

    pub(crate) fn studio_sync_instances_to_deck(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.mutation {
            return;
        }
        let tpl_id = self.studio.draft.id.clone();
        let req = SyncInstancesRequest {
            widget_ids: None,
            preserve_span: Some(true),
            preserve_custom_actions: Some(true),
        };
        self.in_flight.mutation = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.sync_meta_widget_instances(&tpl_id, &req) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.in_flight.mutation = false;
                match res {
                    Ok(resp) => {
                        view.bump_poll_epoch();
                        view.server_scene = Some(resp.scene.clone());
                        view.scene = Some(resp.scene);
                        view.scene_dirty = false;
                        view.reconcile_selection();
                        view.inputs_sync_needed = true;
                        view.set_banner(
                            BannerTone::Success,
                            format!(
                                "Synced {} placed instance(s) of `{}` (rev {}) to Deck",
                                resp.updated_widget_ids.len(),
                                resp.template_id,
                                resp.template_revision,
                            ),
                        );
                    }
                    Err(err) => view.handle_mutation_error(&err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn studio_delete_meta_widget(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let can_reset = self.studio.can_reset_selected_to_default();
        let can_delete = self.studio.can_delete_selected();
        if self.in_flight.mutation || (!can_reset && !can_delete) {
            return;
        }
        let Some(del_id) = self.studio.selected_template_id.clone() else {
            return;
        };
        let _ = window;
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
                        } else if let Some(ref restored) = resp.template {
                            if let Some(slot) =
                                view.studio.library.iter_mut().find(|t| t.id == restored.id)
                            {
                                *slot = restored.clone();
                            } else {
                                view.studio.library.push(restored.clone());
                            }
                        } else {
                            view.studio.library.retain(|t| t.id != resp.id);
                        }

                        if resp.reset_to_default {
                            let restored = resp.template.or_else(|| {
                                view.studio
                                    .library
                                    .iter()
                                    .find(|t| t.id == resp.id)
                                    .cloned()
                            });
                            if let Some(factory) = restored {
                                view.studio.selected_template_id = Some(factory.id.clone());
                                view.studio.draft = factory;
                                view.studio.selected_node_idx = 0;
                                view.studio.dirty = false;
                                view.studio.lua_user_edited = false;
                                view.studio.lua_error = None;
                                view.studio_history.clear();
                                view.bump_studio_edit_gen();
                            }
                            view.inputs_force_sync_needed = true;
                            view.lua_force_sync_needed = true;
                            view.set_banner(
                                BannerTone::Success,
                                format!("Reset `{}` back to factory starter default", resp.id),
                            );
                        } else {
                            if let Some(first) = view.studio.library.first().cloned() {
                                view.studio.selected_template_id = Some(first.id.clone());
                                view.studio.draft = first;
                                view.studio.selected_node_idx = 0;
                                view.studio.dirty = false;
                                view.studio.lua_user_edited = false;
                                view.studio.lua_error = None;
                                view.studio_history.clear();
                                view.bump_studio_edit_gen();
                            } else {
                                view.studio.create_new_custom();
                                view.bump_studio_edit_gen();
                            }
                            view.inputs_force_sync_needed = true;
                            view.lua_force_sync_needed = true;
                            view.set_banner(
                                BannerTone::Success,
                                format!("Deleted template `{}`", resp.id),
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

    pub(crate) fn studio_add_to_active_deck(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.active_tab().map(|t| t.id.clone()) else {
            self.set_banner(
                BannerTone::Error,
                "No active scene loaded from openplaten-hub yet — wait for connection",
            );
            cx.notify();
            return;
        };
        let tpl = self.studio.draft.clone();
        let Some(before) = self.scene.clone() else {
            return;
        };
        let Some(ref mut scene) = self.scene else {
            return;
        };
        match instantiate_meta_widget_into_scene(scene, &tab_id, &tpl) {
            Ok(widget_id) => {
                self.deck_history.push_snapshot(before);
                self.mark_scene_dirty(cx);
                self.selected_widget_id = Some(widget_id.clone());
                self.active_page = ActivePage::DeckConsole;
                self.sync_all_inputs_now(true, window, cx);
                self.set_banner(
                    BannerTone::Success,
                    format!(
                        "Added `{}` ({widget_id}) to tab `{tab_id}` — click Push to Deck to deploy!",
                        tpl.name
                    ),
                );
            }
            Err(err) => self.set_banner(BannerTone::Error, err.to_string()),
        }
        cx.notify();
    }

    /// Open the selected Deck composite widget in Studio, harvesting ALL matching `scene.actions`
    /// into `default_actions` AND tracking `editing_instance_widget_id` for 1-click Sync!
    pub(crate) fn edit_selected_composite_in_studio(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(widget) = self.selected_widget().cloned() else {
            return;
        };
        if widget.kind != WidgetKind::Composite {
            return;
        }
        if self.studio.dirty {
            if let Some(ref tid) = widget.template_id
                && self.studio.library.iter().any(|t| &t.id == tid)
            {
                self.studio.pending_template_switch = Some(tid.clone());
                self.active_page = ActivePage::MetaWidgetStudio;
            }
            self.set_banner(
                BannerTone::Error,
                format!(
                    "Studio has unsaved edits to `{}` — Save or Discard in Studio before opening `{}`",
                    self.studio.draft.id, widget.id
                ),
            );
            cx.notify();
            return;
        }
        if let Some(ref tid) = widget.template_id
            && self.studio.select_library_template(tid)
        {
            self.studio.editing_instance_widget_id = Some(widget.id.clone());
            self.pointer_drag = None;
            self.studio_history.clear();
            self.bump_studio_edit_gen();
            self.active_page = ActivePage::MetaWidgetStudio;
            self.sync_all_inputs_now(true, window, cx);
            self.prefetch_visible_icons(cx);
            self.set_banner(
                BannerTone::Info,
                format!(
                    "Opened template `{tid}` for instance `{}` in Studio",
                    widget.id
                ),
            );
            cx.notify();
            return;
        }

        // Harvest every matching action from scene.actions for this composite's sub-nodes!
        let mut harvested_actions = BTreeMap::new();
        if let Some(ref scene) = self.scene {
            for node in &widget.nodes {
                if let Some(ref nid) = node.id
                    && let Some(act) = scene.actions.get(nid)
                {
                    harvested_actions.insert(nid.clone(), act.clone());
                }
            }
        }

        let existing: Vec<String> = self.studio.library.iter().map(|t| t.id.clone()).collect();
        let id =
            allocate_unique_template_id(&widget.id, &existing, &mut self.studio.next_custom_seq);
        self.studio.selected_template_id = None;
        self.studio.editing_instance_widget_id = Some(widget.id.clone());
        self.studio.draft = MetaWidgetTemplate {
            id,
            name: widget.label,
            description: "Imported from active deck scene".to_owned(),
            default_col_span: widget.col_span,
            default_row_span: widget.row_span,
            bg_rgb: widget.bg_rgb,
            fg_rgb: widget.fg_rgb,
            nodes: widget.nodes,
            default_actions: harvested_actions,
            source: MetaWidgetSource::User,
            has_builtin_default: false,
            lua_code: None,
            revision: 0,
            extra: BTreeMap::new(),
        };
        self.studio.selected_node_idx = 0;
        self.studio_history.clear();
        self.pointer_drag = None;
        self.mark_studio_dirty();
        self.active_page = ActivePage::MetaWidgetStudio;
        self.sync_all_inputs_now(true, window, cx);
        self.prefetch_visible_icons(cx);
        cx.notify();
    }
}

impl Render for ControlConsole {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_root_needed {
            self.focus_root_needed = false;
            window.focus(&self.root_focus, cx);
        }
        if self.inputs_force_sync_needed {
            self.sync_all_inputs_now(true, window, cx);
        } else if self.inputs_sync_needed {
            self.sync_all_inputs_now(false, window, cx);
        } else if self.prov_wss_url_sync_needed {
            self.sync_prov_wss_url_now(window, cx);
        }
        if self.lua_force_sync_needed {
            self.sync_lua_editor_now(true, window, cx);
        } else if self.lua_sync_needed {
            self.sync_lua_editor_now(false, window, cx);
        }
        if let Some(content) = self.scripts_modal.pending_editor_content.take() {
            self.syncing_inputs = true;
            self.inputs.set_script_editor_value(content, window, cx);
            self.syncing_inputs = false;
        }
        if self.scripts_modal.pending_clear_new_name {
            self.scripts_modal.pending_clear_new_name = false;
            self.syncing_inputs = true;
            self.inputs.script_new_name.update(cx, |s, cx| {
                s.set_value(String::new(), window, cx);
            });
            self.syncing_inputs = false;
        }
        if let Some(handoff) = self.updates_modal.pending_flash_handoff.take() {
            self.open_flash_modal_with_app_bin(
                &handoff.path,
                handoff.app_offset,
                handoff.preferred_port.as_deref(),
                window,
                cx,
            );
        }

        let vp = window.viewport_size();
        let layout = self.clamped_pane_layout(window);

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
                .when(self.workspace_ui.deck_sidebar_open, |el| {
                    el.child(self.render_deck_left_sidebar(layout, cx)).child(
                        self.render_splitter_bar(
                            "split-deck-left",
                            PaneSplitAxis::DeckLeft,
                            true,
                            cx,
                        ),
                    )
                })
                .when(!self.workspace_ui.deck_sidebar_open, |el| {
                    el.child(
                        crate::ui_shared::collapsed_side_pane_rail(
                            "deck-expand-left-rail",
                            gpui_component::IconName::ChevronRight,
                            gpui_component::IconName::PanelLeft,
                        )
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.workspace_ui.deck_sidebar_open = true;
                            cx.notify();
                        })),
                    )
                })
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
                        .when(self.workspace_ui.devices_drawer_open, |el| {
                            el.child(self.render_splitter_bar(
                                "split-deck-bottom",
                                PaneSplitAxis::DeckBottom,
                                false,
                                cx,
                            ))
                            .child(self.render_devices_strip(layout, cx))
                        })
                        .when(!self.workspace_ui.devices_drawer_open, |el| {
                            el.child(self.render_devices_footer_bar(cx))
                        }),
                )
                .when(self.workspace_ui.deck_inspector_open, |el| {
                    el.child(self.render_splitter_bar(
                        "split-deck-right",
                        PaneSplitAxis::DeckRight,
                        true,
                        cx,
                    ))
                    .child(self.render_inspector_and_pairing(layout, cx))
                })
                .when(!self.workspace_ui.deck_inspector_open, |el| {
                    el.child(
                        crate::ui_shared::collapsed_side_pane_rail(
                            "deck-expand-right-rail",
                            gpui_component::IconName::ChevronLeft,
                            gpui_component::IconName::Inspector,
                        )
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.workspace_ui.deck_inspector_open = true;
                            cx.notify();
                        })),
                    )
                })
                .into_any_element(),
            ActivePage::Displays => self.render_displays_page(cx).into_any_element(),
            ActivePage::MetaWidgetStudio => self.render_studio_page(layout, cx).into_any_element(),
        };

        div()
            .id("openplaten-root")
            .relative()
            .track_focus(&self.root_focus)
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .bg(rgb(BG_VOID))
            .text_color(rgb(TEXT_PRIMARY))
            .p_1p5()
            .flex()
            .flex_col()
            .gap_1p5()
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, window, cx| {
                view.handle_global_key_down(ev, window, cx);
            }))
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
            .children(self.render_update_banner(cx))
            .children(self.render_banner(cx))
            .child(body)
            .children(self.render_theme_popover_overlay(cx))
            .children(self.render_profile_popover_overlay(cx))
            .children(self.render_context_menu_overlay(vp, cx))
            .children(self.render_flash_modal(cx))
            .children(self.render_scripts_modal(cx))
            .children(self.render_docs_modal(cx))
            .children(self.render_updates_modal(cx))
    }
}

// --- Background Polling Helper ---

fn fetch_poll_snapshot(client: &HubClient, editing_profile_id: &str) -> PollSnapshot {
    let health = client.health();
    if health.is_err() {
        return PollSnapshot {
            editing_profile_id: editing_profile_id.to_owned(),
            health,
            devices: None,
            profiles: None,
            targets: None,
            scene: None,
            pairing: None,
            meta_widgets: None,
            live_state: None,
        };
    }

    let devices = client.devices().ok().map(|r| r.devices);
    let profiles = client.list_profiles().ok().map(|r| r.profiles);
    let targets = client.targets().ok().map(|r| (r.active_target, r.targets));
    let scene = client
        .get_profile_scene(editing_profile_id)
        .ok()
        .or_else(|| {
            (editing_profile_id == DEFAULT_PROFILE_ID)
                .then(|| client.get_scene().ok())
                .flatten()
        });
    let pairing = client.hub_pairing().ok();
    let meta_widgets = client.list_meta_widgets().ok().map(|r| r.templates);
    let live_state = client.live_state().ok();

    PollSnapshot {
        editing_profile_id: editing_profile_id.to_owned(),
        health,
        devices,
        profiles,
        targets,
        scene,
        pairing,
        meta_widgets,
        live_state,
    }
}

pub(crate) const fn studio_node_kind_color(kind: CompositeNodeKind) -> u32 {
    match kind {
        CompositeNodeKind::Row | CompositeNodeKind::Col => SEMANTIC_LUA,
        CompositeNodeKind::Button => ACCENT,
        CompositeNodeKind::Slider | CompositeNodeKind::Bar => SEMANTIC_SUCCESS,
        CompositeNodeKind::Label => TEXT_PRIMARY,
        CompositeNodeKind::Image => SEMANTIC_WARN,
        CompositeNodeKind::Spacer => TEXT_MUTED,
    }
}

pub(crate) fn format_node_tree_summary(node: &CompositeNode) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ref id) = node.id {
        parts.push(id.clone());
    }
    if let Some(ref text) = node.text {
        parts.push(format!("\"{text}\""));
    }
    if let Some(ref bind) = node.bind {
        parts.push(format!("@{bind}"));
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

// --- Pure Geometry, Sizing, Grid, Value & Provisioning Helpers ---

/// Move `widget_id` to `(dest_col, dest_row)` inside `tab`, clamping the anchor inside grid bounds
/// when dragging near the right/bottom edge and rejecting overlapping drops cleanly.
#[cfg(test)]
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

/// Resize a tab's grid dimensions (`2..=16` cols, `2..=12` rows), refusing to clip existing widgets.
pub fn resize_tab_grid(tab: &mut TabDef, new_cols: u8, new_rows: u8) -> Result<(), &'static str> {
    if !(MIN_UI_COLS_PER_TAB..=MAX_UI_COLS_PER_TAB).contains(&new_cols)
        || !(MIN_UI_ROWS_PER_TAB..=MAX_UI_ROWS_PER_TAB).contains(&new_rows)
    {
        return Err("tab grid dimensions must be 2..=16 cols by 2..=12 rows");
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
#[cfg(test)]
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
#[cfg(test)]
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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
                "Enter a Hub wss:// URL (no LAN URL was auto-detected by openplaten-hub)"
                    .to_owned(),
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

// --- Deck Preview Top Chrome Helpers ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PowerPill {
    pub label: String,
    pub fg_rgb: u32,
    pub bg_rgba: u32,
    pub border_rgb: u32,
}

pub(crate) fn format_power_pill(power: Option<&PowerTelemetry>) -> PowerPill {
    let Some(p) = power else {
        return PowerPill {
            label: "PWR --".to_owned(),
            fg_rgb: TEXT_SECONDARY,
            bg_rgba: 0x6474_8b20,
            border_rgb: BORDER_SUBTLE,
        };
    };

    if let Some(soc) = p.state_of_charge {
        let pct = soc.min(100);
        if p.charging == Some(true) {
            return PowerPill {
                label: format!("CHG {pct}%"),
                fg_rgb: SEMANTIC_SUCCESS,
                bg_rgba: 0x22c5_5e24,
                border_rgb: SEMANTIC_SUCCESS,
            };
        }
        let (fg_rgb, bg_rgba, border_rgb) = if pct >= 50 {
            (SEMANTIC_SUCCESS, 0x22c5_5e24, SEMANTIC_SUCCESS)
        } else if pct >= 20 {
            (SEMANTIC_WARN, 0xf59e_0b24, SEMANTIC_WARN)
        } else {
            (SEMANTIC_DANGER, 0xef44_4428, SEMANTIC_DANGER)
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
            fg_rgb: SEMANTIC_WARN,
            bg_rgba: 0xf59e_0b24,
            border_rgb: SEMANTIC_WARN,
        }
    }
}

fn format_hh_mm(hour: u16, minute: u16) -> String {
    format!("{:02}:{:02}", hour.min(23), minute.min(59))
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn local_clock_hh_mm() -> String {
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
pub(crate) fn local_clock_hh_mm() -> String {
    #[repr(C)]
    #[allow(clippy::struct_field_names)]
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
pub(crate) fn local_clock_hh_mm() -> String {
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
    #[cfg(test)]
    use crate::hub_client::MAX_HUB_WSS_URL_LEN;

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
            bind: None,
            radius_px: None,
            border_px: None,
            border_rgb: None,
            nodes: Vec::new(),
            template_id: None,
            template_revision: None,
            template_node_ids: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn deck_canvas_preserves_exact_1024_by_600_aspect_ratio() {
        assert_eq!(DECK_CANVAS_W as u32 * 600, DECK_CANVAS_H as u32 * 1024);
    }

    #[test]
    fn compute_widget_rect_spans_grid_cells_accurately() {
        let (x, y, w, h) = compute_widget_rect(0, 0, 2, 1, 5, 4, 500.0, 300.0, 10.0);
        assert!((x - 0.0).abs() < 1e-4);
        assert!((y - 0.0).abs() < 1e-4);
        assert!((w - 194.0).abs() < 1e-4);
        assert!((h - 67.5).abs() < 1e-4);
    }

    #[test]
    fn step_widget_value_clamps_within_bounds_and_updates_sublabel() {
        let mut slider = sample_widget("slider_master", 4, 0, 1, 3);
        slider.kind = WidgetKind::Slider;
        slider.label = "Master".to_owned();
        slider.sublabel = Some("50%".to_owned());
        slider.min_value = Some(0);
        slider.max_value = Some(1000);
        slider.value = Some(950);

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
        let mut button = sample_widget("btn_1", 0, 0, 1, 1);
        button.bg_rgb = Some(0x001E_293B);
        button.fg_rgb = Some(0x00F8_FAFC);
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
        let mut extreme = sample_widget("slider_extreme", 0, 0, 1, 1);
        extreme.kind = WidgetKind::Slider;
        extreme.min_value = Some(i32::MIN);
        extreme.max_value = Some(i32::MAX);
        extreme.value = Some(0);

        let ratio = compute_value_ratio(&extreme);
        assert!((ratio - 0.5).abs() < 1e-4, "expected ~0.5, got {ratio}");

        assert!(step_widget_value(&mut extreme, 10));
        assert!(extreme.value.expect("val") > 0);
        assert_eq!(extreme.sublabel.as_deref(), Some("60%"));

        extreme.value = Some(i32::MAX);
        assert!((compute_value_ratio(&extreme) - 1.0).abs() < 1e-6);
        assert!(!step_widget_value(&mut extreme, 10));

        extreme.value = Some(i32::MIN);
        assert!((compute_value_ratio(&extreme) - 0.0).abs() < 1e-6);
        assert!(!step_widget_value(&mut extreme, -10));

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
            scene_profile: DEFAULT_PROFILE_ID.to_owned(),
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

        let mut mb = String::new();
        assert!(push_bounded_utf8(
            &mut mb,
            &"é".repeat(20),
            MAX_WIFI_SSID_LEN,
            false
        ));
        assert_eq!(mb.len(), 32);
        assert_eq!(mb.chars().count(), 16);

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

        assert!(pass.is_empty());
        assert_eq!(req.wifi_ssid.as_deref(), Some("Studio24G"));
        assert_eq!(req.wifi_pass.as_deref(), Some("secret-pass-42"));
        assert_eq!(
            req.hub_wss_url.as_deref(),
            Some("wss://192.168.0.121:4171/ws/deck")
        );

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
        assert_eq!(offline.fg_rgb, TEXT_SECONDARY);

        let chg = format_power_pill(Some(&sample_power(Some(84), Some(true), true)));
        assert_eq!(chg.label, "CHG 84%");
        assert_eq!(chg.fg_rgb, SEMANTIC_SUCCESS);

        let chg_clamped = format_power_pill(Some(&sample_power(Some(140), Some(true), true)));
        assert_eq!(chg_clamped.label, "CHG 100%");

        let bat_high = format_power_pill(Some(&sample_power(Some(50), Some(false), false)));
        assert_eq!(bat_high.label, "BAT 50%");
        assert_eq!(bat_high.fg_rgb, SEMANTIC_SUCCESS);

        let bat_mid = format_power_pill(Some(&sample_power(Some(49), None, false)));
        assert_eq!(bat_mid.label, "BAT 49%");
        assert_eq!(bat_mid.fg_rgb, SEMANTIC_WARN);

        let bat_mid_low = format_power_pill(Some(&sample_power(Some(20), Some(false), false)));
        assert_eq!(bat_mid_low.label, "BAT 20%");
        assert_eq!(bat_mid_low.fg_rgb, SEMANTIC_WARN);

        let bat_low = format_power_pill(Some(&sample_power(Some(19), Some(false), false)));
        assert_eq!(bat_low.label, "BAT 19%");
        assert_eq!(bat_low.fg_rgb, SEMANTIC_DANGER);

        let usb = format_power_pill(Some(&sample_power(None, None, true)));
        assert_eq!(usb.label, "PWR USB");
        assert_eq!(usb.fg_rgb, ACCENT);

        let bat_unknown = format_power_pill(Some(&sample_power(None, None, false)));
        assert_eq!(bat_unknown.label, "BAT");
        assert_eq!(bat_unknown.fg_rgb, SEMANTIC_WARN);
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

    #[test]
    fn deck_grid_move_and_resize_enforce_bounds_and_collision() {
        let mut tab = TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: crate::hub_client::TabScope::Global,
            target_id: None,
            cols: 6,
            rows: 4,
            widgets: vec![
                sample_widget("w_media", 0, 0, 2, 2),
                sample_widget("w_btn", 2, 0, 1, 1),
            ],
            extra: BTreeMap::new(),
        };

        resize_widget_span(&mut tab, "w_media", 2, 3).expect("resize 2x3");
        assert_eq!(tab.widgets[0].col_span, 2);
        assert_eq!(tab.widgets[0].row_span, 3);

        assert!(resize_widget_span(&mut tab, "w_media", 3, 3).is_err());
        assert!(resize_widget_span(&mut tab, "w_media", 2, 5).is_err());

        move_widget_to_cell(&mut tab, "w_media", 3, 1).expect("move to 3,1");
        assert_eq!((tab.widgets[0].col, tab.widgets[0].row), (3, 1));

        assert!(move_widget_to_cell(&mut tab, "w_btn", 3, 1).is_err());

        move_widget_to_cell(&mut tab, "w_media", 4, 1).expect("self-overlap move");
        assert_eq!((tab.widgets[0].col, tab.widgets[0].row), (4, 1));
    }

    #[test]
    fn tab_grid_resize_supports_up_to_16x12_and_protects_widgets_from_clipping() {
        let mut tab = TabDef {
            id: "main".to_owned(),
            title: "Main".to_owned(),
            scope: crate::hub_client::TabScope::Global,
            target_id: None,
            cols: 6,
            rows: 4,
            widgets: vec![sample_widget("w_edge", 4, 2, 2, 2)],
            extra: BTreeMap::new(),
        };

        // Expanding to full protocol max 16×12 succeeds
        resize_tab_grid(&mut tab, 16, 12).expect("expand to 16x12");
        assert_eq!((tab.cols, tab.rows), (16, 12));

        // Out-of-range grid dimensions rejected
        assert!(resize_tab_grid(&mut tab, 1, 4).is_err());
        assert!(resize_tab_grid(&mut tab, 17, 4).is_err());
        assert!(resize_tab_grid(&mut tab, 6, 13).is_err());

        // Shrinking below widget bounding box rejected
        assert!(resize_tab_grid(&mut tab, 5, 4).is_err());
        assert!(resize_tab_grid(&mut tab, 6, 3).is_err());

        resize_tab_grid(&mut tab, 6, 4).expect("shrink to exact fit");
        assert_eq!((tab.cols, tab.rows), (6, 4));
    }

    #[test]
    fn pointer_delta_to_span_quantizes_and_clamps() {
        assert_eq!(
            pointer_delta_to_span(1, 1, 110.0, 170.0, 100.0, 80.0, 5.0, 4, 4),
            (2, 3)
        );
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
            assert!((layout.value(axis) - min_v).abs() < 1e-4);
            layout.apply_delta(axis, start, 10_000.0);
            assert!((layout.value(axis) - max_v).abs() < 1e-4);
        }

        let huge = PaneLayout {
            deck_left_w: 900.0,
            deck_right_w: 1100.0,
            deck_bottom_h: 900.0,
            studio_left_w: 900.0,
            studio_right_w: 1100.0,
            studio_canvas_h: 900.0,
            studio_lua_h: 900.0,
            studio_palette_h: 900.0,
        };
        let narrow = huge.clamped_for_viewport(800.0, 560.0, (true, true), (true, true));
        assert!(narrow.deck_left_w + narrow.deck_right_w <= 800.0 - 200.0 - 28.0 + 1e-3);
        assert!(narrow.studio_left_w + narrow.studio_right_w <= 800.0 - 200.0 - 28.0 + 1e-3);
        assert!(narrow.deck_bottom_h <= 560.0 - 88.0 - 120.0 + 1e-3);
        assert!(narrow.studio_canvas_h <= 560.0 - 88.0 - 120.0 + 1e-3);
        assert!(narrow.studio_lua_h <= 560.0 - 88.0 - 120.0 + 1e-3);
        assert!(narrow.studio_palette_h <= 560.0 - 88.0 - 100.0 + 1e-3);

        // On wide viewports, panes can expand far past old narrow caps (e.g., 900px)
        let wide = huge.clamped_for_viewport(2400.0, 1400.0, (true, false), (false, true));
        assert!(wide.deck_left_w >= 899.0);
        assert!(wide.deck_bottom_h >= 899.0);
        assert!(wide.studio_right_w >= 1099.0);

        let mut label = String::new();
        push_bounded_utf8(&mut label, "Mic Off\r\n", MAX_ACTIVE_LABEL_LEN, false);
        assert_eq!(label, "Mic Off");
    }

    #[test]
    fn workspace_ui_state_defaults_keep_advanced_and_drawers_collapsed() {
        let ui = WorkspaceUiState::default();
        // Primary workspace sidebars stay open for immediate discovery
        assert!(ui.deck_sidebar_open);
        assert!(ui.deck_inspector_open);
        assert!(ui.studio_sidebar_open);
        assert!(ui.studio_inspector_open);

        // Power-user drawers, popovers, and inspector accordions start collapsed
        assert!(!ui.devices_drawer_open);
        assert!(!ui.grid_popover_open);
        assert!(!ui.studio_lua_open);
        assert!(!ui.deck_live_state_open);
        assert!(!ui.deck_advanced_open);
        assert!(!ui.studio_appearance_open);
        assert!(!ui.studio_active_state_open);
        assert!(!ui.studio_technical_open);
    }
}
