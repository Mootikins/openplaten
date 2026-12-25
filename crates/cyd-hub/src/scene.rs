//! Declarative scene graph, Phase 1B default layout, CBOR encoding, and chunked scene transfer.
//!
//! Matches `protocol/schema.cddl` (`wire_scene_document`, `wire_tab`, `wire_widget`) and
//! `docs/ARCHITECTURE.md` §4.4 & §5.1:
//! - Hub encodes only the visual scene layout into compact integer-keyed CBOR for the deck.
//! - Hub retains [`ButtonAction`] bindings server-side so the low-trust deck peripheral never
//!   authorizes or dictates OS actions directly.

use std::collections::{BTreeMap, HashSet};

use cyd_agent::{AgentCommand, HotkeyMode, KeyCode, MediaCmd, Modifier, PhysicalKey, VolumeTarget};
use cyd_assets::{
    IconSpec, MAX_ICON_SIZE_PX, MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10,
    lucide_exists,
};
use cyd_protocol::{
    MAX_LABEL_LEN, MAX_SCENE_CHUNK, MAX_WIDGET_ID_LEN, Payload, SceneBegin, SceneChunk, SceneCommit,
};
use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Canonical wire scene schema version matching `protocol/schema.cddl`.
pub const WIRE_SCENE_SCHEMA_VERSION: u32 = 1;

/// Maximum serialized CBOR byte size for a single scene document matching `protocol/schema.cddl`
/// and firmware `scene_store.hpp` (`16 KiB`).
pub const MAX_SCENE_BYTES: usize = 16_384;

/// Alias for [`MAX_SCENE_BYTES`].
pub const MAX_SCENE_DOCUMENT_BYTES: usize = MAX_SCENE_BYTES;

/// Maximum allowed 24-bit RGB value (`0x00RRGGBB`).
pub const MAX_RGB_COLOR: u32 = 0x00FF_FFFF;

/// Maximum tabs permitted in a wire scene document (`protocol/schema.cddl`).
pub const MAX_TABS_PER_SCENE: usize = 8;

/// Maximum widgets permitted in a single tab (`protocol/schema.cddl`).
pub const MAX_WIDGETS_PER_TAB: usize = 24;

/// Maximum grid columns permitted in a wire tab (`protocol/schema.cddl`).
pub const MAX_COLS_PER_TAB: u8 = 16;

/// Maximum grid rows permitted in a wire tab (`protocol/schema.cddl`).
pub const MAX_ROWS_PER_TAB: u8 = 12;

/// Maximum child nodes inside a single `WidgetKind::Composite` widget (`protocol/schema.cddl`).
pub const MAX_NODES_PER_COMPOSITE: usize = 24;

/// Maximum cumulative composite child nodes across all composite widgets on a single tab.
pub const MAX_COMPOSITE_NODES_PER_TAB: usize = 96;

/// Maximum nesting depth permitted in a composite node tree (root = depth 0; max = 4).
pub const MAX_COMPOSITE_DEPTH: usize = 4;

/// Maximum flex-grow weight (`wire_node` key 6).
pub const MAX_NODE_GROW: u8 = 16;

/// Maximum explicit node width in pixels (`wire_node` key 7).
pub const MAX_NODE_W_PX: u16 = 1024;

/// Maximum explicit node height in pixels (`wire_node` key 8).
pub const MAX_NODE_H_PX: u16 = 600;

/// Maximum flex gap in pixels (`wire_node` key 9).
pub const MAX_NODE_GAP_PX: u16 = 64;

/// Maximum container padding in pixels (`wire_node` key 10).
pub const MAX_NODE_PAD_PX: u16 = 64;

/// Default display width in pixels (Waveshare `ESP32-S3-Touch-LCD-5B`).
pub const DEFAULT_SCREEN_W: u16 = 1024;

/// Default display height in pixels (Waveshare `ESP32-S3-Touch-LCD-5B`).
pub const DEFAULT_SCREEN_H: u16 = 600;

/// Default long-press threshold in milliseconds.
pub const DEFAULT_LONG_PRESS_MS: u32 = 500;

/// Errors produced while validating, encoding, or chunking scene documents.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SceneError {
    /// Scene document failed semantic validation.
    #[error("invalid scene document: {0}")]
    Validation(&'static str),

    /// Scene CBOR payload is empty.
    #[error("scene CBOR payload cannot be empty")]
    EmptyPayload,

    /// Serialized scene exceeds [`MAX_SCENE_DOCUMENT_BYTES`].
    #[error("scene CBOR length {len} exceeds maximum {max} bytes")]
    TooLarge { len: usize, max: usize },

    /// Supplied SHA-256 digest does not match scene bytes.
    #[error("scene SHA-256 digest mismatch")]
    DigestMismatch,

    /// CBOR encoding error.
    #[error("scene CBOR encode error: {0}")]
    Encode(String),

    /// CBOR decoding error.
    #[error("scene CBOR decode error: {0}")]
    Decode(String),

    /// Widget or composite node referenced an unknown Lucide icon name.
    #[error("unknown Lucide icon `{0}`")]
    UnknownIcon(String),

    /// Failed to render or cache a Lucide icon asset.
    #[error("icon render error: {0}")]
    IconRender(String),
}

/// Visual widget catalog supported in v1 (`protocol/schema.cddl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
#[serde(rename_all = "snake_case")]
pub enum WidgetKind {
    /// Tactile button supporting press, release, and long-press.
    #[n(0)]
    Button = 0,
    /// Interactive linear slider (e.g. master or per-app volume).
    #[n(1)]
    Slider = 1,
    /// Numeric/percentage progress gauge (e.g. CPU/RAM telemetry).
    #[n(2)]
    Gauge = 2,
    /// RTC clock display widget.
    #[n(3)]
    Clock = 3,
    /// Compound Now-Playing media card widget.
    #[n(4)]
    MediaCard = 4,
    /// Composable flex-layout meta-widget (`wire_widget` key 14: `nodes`).
    #[n(5)]
    Composite = 5,
}

/// Composite child node kinds matching `protocol/schema.cddl` `wire_node` key `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
#[cbor(index_only)]
#[serde(rename_all = "snake_case")]
pub enum CompositeNodeKind {
    #[n(0)]
    Row = 0,
    #[n(1)]
    Col = 1,
    #[n(2)]
    Button = 2,
    #[n(3)]
    Slider = 3,
    #[n(4)]
    Label = 4,
    #[n(5)]
    Image = 5,
    #[n(6)]
    Bar = 6,
    #[n(7)]
    Spacer = 7,
}

/// Flat pre-order composite node stored in [`WidgetDef::nodes`] and [`crate::meta_widgets::MetaWidgetTemplate::nodes`]
/// (matching `protocol/schema.cddl` `wire_node` keys `0..16`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositeNode {
    /// Node kind (`row`, `col`, `button`, `slider`, `label`, `image`, `bar`, `spacer`).
    pub kind: CompositeNodeKind,
    /// Parent node index in flat pre-order (`None` or `Some(-1)` for root `0`; `0 <= p < i` otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_idx: Option<i16>,
    /// Optional sub-element identifier for `InputEvent` and `WidgetPatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional display text (`Label` / `Button`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Optional 24-bit RGB background color (`<= 0x00FFFFFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgb: Option<u32>,
    /// Optional 24-bit RGB foreground color (`<= 0x00FFFFFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgb: Option<u32>,
    /// Optional flex-grow weight (`0..=16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grow: Option<u8>,
    /// Optional explicit width in pixels (`0..=1024`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w_px: Option<u16>,
    /// Optional explicit height in pixels (`0..=600`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h_px: Option<u16>,
    /// Optional flex gap in pixels (`0..=64`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_px: Option<u16>,
    /// Optional container padding in pixels (`0..=64`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_px: Option<u16>,
    /// Optional font size (`0` = default 16, or `14`/`16`/`20`/`24`/`32`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u8>,
    /// Optional vertical orientation flag (for `Slider`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical: Option<bool>,
    /// Optional current value (for `Slider` / `Bar`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<i32>,
    /// Optional minimum value (for `Slider` / `Bar`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_value: Option<i32>,
    /// Optional maximum value (for `Slider` / `Bar`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<i32>,
    /// Optional 16-byte LVGL asset cache key as 32 lowercase hex characters (`Image` / `Button`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_hash16: Option<String>,
    /// Optional Lucide icon specification resolved to an LVGL asset by the Hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconSpec>,
    /// Optional Lucide icon displayed when this node's runtime state is `active = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_icon: Option<IconSpec>,
    /// Optional label text displayed when this node's runtime state is `active = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_label: Option<String>,
    /// Optional 24-bit RGB background color applied when `active = true` (`<= 0x00FFFFFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bg_rgb: Option<u32>,
    /// Optional 24-bit RGB foreground color applied when `active = true` (`<= 0x00FFFFFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fg_rgb: Option<u32>,
}

/// Declarative widget definition stored in [`SceneDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetDef {
    /// Stable widget identifier referenced by `InputEvent.widget_id` and `WidgetDelta.widget_id`.
    pub id: String,
    /// Visual widget kind.
    pub kind: WidgetKind,
    /// Primary label text.
    pub label: String,
    /// Optional secondary label text.
    #[serde(default)]
    pub sublabel: Option<String>,
    /// Zero-based grid row.
    pub row: u8,
    /// Zero-based grid column.
    pub col: u8,
    /// Grid row span (`>= 1`).
    pub row_span: u8,
    /// Grid column span (`>= 1`).
    pub col_span: u8,
    /// Optional 24-bit RGB background color (`0x00RRGGBB`).
    #[serde(default)]
    pub bg_rgb: Option<u32>,
    /// Optional 24-bit RGB foreground color (`0x00RRGGBB`).
    #[serde(default)]
    pub fg_rgb: Option<u32>,
    /// Optional minimum value (sliders / gauges).
    #[serde(default)]
    pub min_value: Option<i32>,
    /// Optional maximum value (sliders / gauges).
    #[serde(default)]
    pub max_value: Option<i32>,
    /// Optional initial value.
    #[serde(default)]
    pub value: Option<i32>,
    /// Optional local long-press threshold in milliseconds.
    #[serde(default)]
    pub long_press_ms: Option<u32>,
    /// Optional 16-byte LVGL asset cache key as 32 lowercase hex characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_hash16: Option<String>,
    /// Optional Lucide icon specification resolved to an LVGL asset by the Hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconSpec>,
    /// Optional Lucide icon displayed when this widget's runtime state is `active = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_icon: Option<IconSpec>,
    /// Optional label text displayed when this widget's runtime state is `active = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_label: Option<String>,
    /// Optional 24-bit RGB background color applied when `active = true` (`<= 0x00FFFFFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bg_rgb: Option<u32>,
    /// Optional 24-bit RGB foreground color applied when `active = true` (`<= 0x00FFFFFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fg_rgb: Option<u32>,
    /// Flat pre-order composite flex child nodes (`WidgetKind::Composite` only; `1..=24` nodes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<CompositeNode>,
    /// Optional meta-widget template identifier from which this widget was instantiated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
}

/// Scope of a scene tab (`docs/ARCHITECTURE.md` §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabScope {
    /// Tab applies globally regardless of active target.
    Global,
    /// Tab is scoped to the currently active target computer.
    TargetBound,
}

/// Declarative grid tab within a [`SceneDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabDef {
    /// Stable tab identifier.
    pub id: String,
    /// Tab title shown in chrome strip.
    pub title: String,
    /// Global or target-bound scope.
    pub scope: TabScope,
    /// Number of grid columns (`1..=16`).
    pub cols: u8,
    /// Number of grid rows (`1..=12`).
    pub rows: u8,
    /// Flat list of widgets placed on this tab's grid.
    pub widgets: Vec<WidgetDef>,
}

/// Hub-side action bound to a widget identifier.
///
/// Retained strictly on the Hub; never transmitted inside the wire scene CBOR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ButtonAction {
    /// Execute a typed [`AgentCommand`] on the resolved target agent.
    Agent(AgentCommand),
    /// Momentary key hold: acquires a tracked key lease on `Press` and releases on `Release`
    /// (bound to the immutable [`cyd_agent::ActionContext`] captured at `Press`).
    HoldKey {
        keys: Vec<KeyCode>,
        #[serde(default)]
        mods: Vec<Modifier>,
        #[serde(default)]
        ttl_ms: Option<u64>,
    },
    /// Live volume slider bound to a [`VolumeTarget`] (`0..=1000` per-mille scale).
    VolumeSlider { target: VolumeTarget },
    /// Switch the Hub's active target to a specific `target_id`.
    SwitchTarget { target_id: String },
    /// Cycle the Hub's active target to the next registered target.
    CycleTarget,
    /// Switch the active UI tab on the deck.
    SwitchTab { tab_id: String },
}

/// Complete declarative scene document plus Hub-side widget action bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneDocument {
    /// Monotonic committed scene revision (`>= 1`).
    #[serde(default)]
    pub revision: u64,
    /// Human-readable profile/scene name.
    pub name: String,
    /// Target display width in pixels.
    #[serde(default = "default_screen_w")]
    pub screen_w: u16,
    /// Target display height in pixels.
    #[serde(default = "default_screen_h")]
    pub screen_h: u16,
    /// Default long-press threshold in milliseconds.
    #[serde(default = "default_long_press_ms")]
    pub long_press_ms: u32,
    /// Initially selected tab identifier.
    pub active_tab: String,
    /// Tabs displayed on the deck.
    pub tabs: Vec<TabDef>,
    /// Hub-side action bindings keyed by `WidgetDef.id`.
    #[serde(default)]
    pub actions: BTreeMap<String, ButtonAction>,
}

const fn default_screen_w() -> u16 {
    DEFAULT_SCREEN_W
}

const fn default_screen_h() -> u16 {
    DEFAULT_SCREEN_H
}

const fn default_long_press_ms() -> u32 {
    DEFAULT_LONG_PRESS_MS
}

/// Canonical wire composite node matching `wire_node` in `protocol/schema.cddl` (keys `0..16`).
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct WireNode {
    #[n(0)]
    pub kind: CompositeNodeKind,
    #[n(1)]
    pub parent_idx: Option<i16>,
    #[n(2)]
    pub id: Option<String>,
    #[n(3)]
    pub text: Option<String>,
    #[n(4)]
    pub bg_rgb: Option<u32>,
    #[n(5)]
    pub fg_rgb: Option<u32>,
    #[n(6)]
    pub grow: Option<u8>,
    #[n(7)]
    pub w_px: Option<u16>,
    #[n(8)]
    pub h_px: Option<u16>,
    #[n(9)]
    pub gap_px: Option<u16>,
    #[n(10)]
    pub pad_px: Option<u16>,
    #[n(11)]
    pub font_size: Option<u8>,
    #[n(12)]
    pub vertical: Option<bool>,
    #[n(13)]
    pub value: Option<i32>,
    #[n(14)]
    pub min_value: Option<i32>,
    #[n(15)]
    pub max_value: Option<i32>,
    #[n(16)]
    #[cbor(with = "minicbor::bytes")]
    pub img_hash16: Option<[u8; 16]>,
}

/// Canonical wire widget descriptor matching `wire_widget` in `protocol/schema.cddl`.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct WireWidget {
    #[n(0)]
    pub id: String,
    #[n(1)]
    pub kind: WidgetKind,
    #[n(2)]
    pub col: u8,
    #[n(3)]
    pub row: u8,
    #[n(4)]
    pub col_span: u8,
    #[n(5)]
    pub row_span: u8,
    #[n(6)]
    pub label: String,
    #[n(7)]
    pub sublabel: Option<String>,
    #[n(8)]
    pub bg_rgb: u32,
    #[n(9)]
    pub fg_rgb: u32,
    #[n(10)]
    pub initial_value: Option<i32>,
    #[n(11)]
    pub min_value: Option<i32>,
    #[n(12)]
    pub max_value: Option<i32>,
    #[n(13)]
    #[cbor(with = "minicbor::bytes")]
    pub img_hash16: Option<[u8; 16]>,
    #[n(14)]
    pub nodes: Option<Vec<WireNode>>,
}

/// Canonical wire tab descriptor matching `wire_tab` in `protocol/schema.cddl`.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct WireTab {
    #[n(0)]
    pub id: String,
    #[n(1)]
    pub title: String,
    #[n(2)]
    pub cols: u8,
    #[n(3)]
    pub rows: u8,
    #[n(4)]
    pub widgets: Vec<WireWidget>,
}

/// Wire-only canonical integer-keyed CBOR projection matching `wire_scene_document`
/// in `protocol/schema.cddl`.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct WireSceneDocument {
    #[n(0)]
    pub schema_version: u32,
    #[n(1)]
    pub revision: u64,
    #[n(2)]
    pub screen_w: u16,
    #[n(3)]
    pub screen_h: u16,
    #[n(4)]
    pub long_press_ms: u32,
    #[n(5)]
    pub tabs: Vec<WireTab>,
    #[n(6)]
    pub active_tab_index: Option<u8>,
}

impl SceneDocument {
    /// Look up the Hub-side [`ButtonAction`] bound to `widget_id`.
    #[must_use]
    pub fn action_for(&self, widget_id: &str) -> Option<&ButtonAction> {
        self.actions.get(widget_id)
    }

    /// Returns `true` if a tab with identifier `tab_id` exists in this scene.
    #[must_use]
    pub fn has_tab(&self, tab_id: &str) -> bool {
        self.tabs.iter().any(|t| t.id == tab_id)
    }

    /// Returns `true` if any tab in this scene contains a top-level widget or composite sub-node
    /// with identifier `widget_id`.
    #[must_use]
    pub fn has_widget(&self, widget_id: &str) -> bool {
        self.tabs.iter().any(|t| {
            t.widgets.iter().any(|w| {
                w.id == widget_id || w.nodes.iter().any(|n| n.id.as_deref() == Some(widget_id))
            })
        })
    }

    /// Collect widget IDs in this scene representing live Now-Playing media cards
    /// (`WidgetKind::MediaCard` or widget ID `"media_now_playing"`).
    #[must_use]
    pub fn media_card_widget_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        for tab in &self.tabs {
            for widget in &tab.widgets {
                if (widget.kind == WidgetKind::MediaCard || widget.id == "media_now_playing")
                    && !out.contains(&widget.id)
                {
                    out.push(widget.id.clone());
                }
            }
        }
        out
    }

    /// Collect all unique, valid 16-byte asset hashes referenced by top-level widgets and
    /// composite sub-nodes in this scene in deterministic traversal order.
    #[must_use]
    pub fn referenced_asset_hashes(&self) -> Vec<[u8; 16]> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for tab in &self.tabs {
            for widget in &tab.widgets {
                if let Some(ref hex_str) = widget.img_hash16
                    && let Ok(hash16) = crate::assets::parse_hash16_hex(hex_str)
                    && seen.insert(hash16)
                {
                    out.push(hash16);
                }
                for node in &widget.nodes {
                    if let Some(ref hex_str) = node.img_hash16
                        && let Ok(hash16) = crate::assets::parse_hash16_hex(hex_str)
                        && seen.insert(hash16)
                    {
                        out.push(hash16);
                    }
                }
            }
        }
        out
    }

    /// Collect widget & composite sub-node IDs in this scene representing master volume sliders
    /// (named `"vol_master"` or `"slider_master"`, or bound to `VolumeSlider { target: Master }`).
    #[must_use]
    pub fn master_volume_widget_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut push_if_master = |id: &str| {
            let is_master = id == "vol_master"
                || id == "slider_master"
                || matches!(
                    self.actions.get(id),
                    Some(ButtonAction::VolumeSlider {
                        target: VolumeTarget::Master
                    })
                );
            if is_master && !out.iter().any(|existing: &String| existing == id) {
                out.push(id.to_owned());
            }
        };
        for tab in &self.tabs {
            for widget in &tab.widgets {
                push_if_master(&widget.id);
                for node in &widget.nodes {
                    if let Some(ref nid) = node.id {
                        push_if_master(nid);
                    }
                }
            }
        }
        out
    }

    /// Validate structural, grid-bounds, RGB, value-range, NUL-safety, and protocol length invariants.
    pub fn validate(&self) -> Result<(), SceneError> {
        if self.revision == 0 {
            return Err(SceneError::Validation("scene revision must be >= 1"));
        }
        if self.name.is_empty() || self.name.len() > MAX_LABEL_LEN || self.name.contains('\0') {
            return Err(SceneError::Validation(
                "scene name invalid or out of bounds",
            ));
        }
        if self.active_tab.contains('\0') {
            return Err(SceneError::Validation(
                "active_tab cannot contain embedded NUL bytes",
            ));
        }
        if self.screen_w == 0 || self.screen_h == 0 {
            return Err(SceneError::Validation("screen dimensions must be >= 1"));
        }
        if self.tabs.is_empty() || self.tabs.len() > MAX_TABS_PER_SCENE {
            return Err(SceneError::Validation("tab count must be in 1..=8"));
        }

        let mut tab_ids = HashSet::with_capacity(self.tabs.len());
        let mut widget_ids = HashSet::new();

        for tab in &self.tabs {
            validate_tab(tab, &mut tab_ids, &mut widget_ids)?;
        }

        if !tab_ids.contains(self.active_tab.as_str()) {
            return Err(SceneError::Validation(
                "active_tab does not match any tab id",
            ));
        }

        for (widget_id, action) in &self.actions {
            if widget_id.contains('\0') {
                return Err(SceneError::Validation(
                    "action widget_id cannot contain embedded NUL bytes",
                ));
            }
            validate_action_no_nul(action)?;
        }

        Ok(())
    }

    /// Project this scene document to its wire-only visual representation (`protocol/schema.cddl`).
    #[must_use]
    pub fn to_wire(&self) -> WireSceneDocument {
        let tabs =
            self.tabs
                .iter()
                .map(|tab| WireTab {
                    id: tab.id.clone(),
                    title: tab.title.clone(),
                    cols: tab.cols,
                    rows: tab.rows,
                    widgets: tab
                        .widgets
                        .iter()
                        .map(|w| WireWidget {
                            id: w.id.clone(),
                            kind: w.kind,
                            col: w.col,
                            row: w.row,
                            col_span: w.col_span,
                            row_span: w.row_span,
                            label: w.label.clone(),
                            sublabel: w.sublabel.clone(),
                            bg_rgb: w.bg_rgb.unwrap_or(0x001E_293B),
                            fg_rgb: w.fg_rgb.unwrap_or(0x00F8_FAFC),
                            initial_value: w.value,
                            min_value: w.min_value,
                            max_value: w.max_value,
                            img_hash16: w
                                .img_hash16
                                .as_deref()
                                .and_then(|s| crate::assets::parse_hash16_hex(s).ok()),
                            nodes: if w.kind == WidgetKind::Composite {
                                Some(
                                    w.nodes
                                        .iter()
                                        .map(|n| WireNode {
                                            kind: n.kind,
                                            parent_idx: n.parent_idx,
                                            id: n.id.clone(),
                                            text: n.text.clone(),
                                            bg_rgb: n.bg_rgb,
                                            fg_rgb: n.fg_rgb,
                                            grow: n.grow,
                                            w_px: n.w_px,
                                            h_px: n.h_px,
                                            gap_px: n.gap_px,
                                            pad_px: n.pad_px,
                                            font_size: n.font_size,
                                            vertical: n.vertical,
                                            value: n.value,
                                            min_value: n.min_value,
                                            max_value: n.max_value,
                                            img_hash16: n.img_hash16.as_deref().and_then(|s| {
                                                crate::assets::parse_hash16_hex(s).ok()
                                            }),
                                        })
                                        .collect(),
                                )
                            } else {
                                None
                            },
                        })
                        .collect(),
                })
                .collect();

        let active_tab_index = self
            .tabs
            .iter()
            .position(|t| t.id == self.active_tab)
            .and_then(|idx| u8::try_from(idx).ok());

        WireSceneDocument {
            schema_version: WIRE_SCENE_SCHEMA_VERSION,
            revision: self.revision,
            screen_w: self.screen_w,
            screen_h: self.screen_h,
            long_press_ms: self.long_press_ms,
            tabs,
            active_tab_index,
        }
    }
}

pub(crate) fn validate_action_no_nul(action: &ButtonAction) -> Result<(), SceneError> {
    let check_volume_target = |target: &VolumeTarget| -> Result<(), SceneError> {
        if let VolumeTarget::App(app) = target
            && app.contains('\0')
        {
            return Err(SceneError::Validation(
                "action volume app target cannot contain embedded NUL bytes",
            ));
        }
        Ok(())
    };

    match action {
        ButtonAction::SwitchTarget { target_id } if target_id.contains('\0') => Err(
            SceneError::Validation("action target_id cannot contain embedded NUL bytes"),
        ),
        ButtonAction::SwitchTab { tab_id } if tab_id.contains('\0') => Err(SceneError::Validation(
            "action tab_id cannot contain embedded NUL bytes",
        )),
        ButtonAction::VolumeSlider { target } => check_volume_target(target),
        ButtonAction::Agent(cmd) => match cmd {
            AgentCommand::NamedHotkey { id, .. } if id.contains('\0') => Err(
                SceneError::Validation("named hotkey id cannot contain embedded NUL bytes"),
            ),
            AgentCommand::LaunchApp { id_or_name } if id_or_name.contains('\0') => Err(
                SceneError::Validation("launch_app id cannot contain embedded NUL bytes"),
            ),
            AgentCommand::TypeText { text } if text.contains('\0') => Err(SceneError::Validation(
                "type_text payload cannot contain embedded NUL bytes",
            )),
            AgentCommand::RunShell { command } if command.contains('\0') => Err(
                SceneError::Validation("run_shell command cannot contain embedded NUL bytes"),
            ),
            AgentCommand::RunProcess { executable, args }
                if executable.contains('\0') || args.iter().any(|a| a.contains('\0')) =>
            {
                Err(SceneError::Validation(
                    "run_process executable/args cannot contain embedded NUL bytes",
                ))
            }
            AgentCommand::VolumeSet { target, .. } | AgentCommand::VolumeStep { target, .. } => {
                check_volume_target(target)
            }
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

fn validate_tab<'a>(
    tab: &'a TabDef,
    tab_ids: &mut HashSet<&'a str>,
    widget_ids: &mut HashSet<&'a str>,
) -> Result<(), SceneError> {
    if tab.id.is_empty() || tab.id.len() > MAX_WIDGET_ID_LEN || tab.id.contains('\0') {
        return Err(SceneError::Validation("tab id invalid or out of bounds"));
    }
    if tab.title.is_empty() || tab.title.len() > MAX_WIDGET_ID_LEN || tab.title.contains('\0') {
        return Err(SceneError::Validation("tab title invalid or out of bounds"));
    }
    if tab.cols == 0 || tab.cols > MAX_COLS_PER_TAB {
        return Err(SceneError::Validation("tab cols must be in 1..=16"));
    }
    if tab.rows == 0 || tab.rows > MAX_ROWS_PER_TAB {
        return Err(SceneError::Validation("tab rows must be in 1..=12"));
    }
    if !tab_ids.insert(tab.id.as_str()) {
        return Err(SceneError::Validation("duplicate tab id in scene"));
    }
    if tab.widgets.len() > MAX_WIDGETS_PER_TAB {
        return Err(SceneError::Validation(
            "tab widget count exceeds MAX_WIDGETS_PER_TAB (24)",
        ));
    }

    let mut total_composite_nodes: usize = 0;
    for w in &tab.widgets {
        validate_widget(
            w,
            tab.cols,
            tab.rows,
            widget_ids,
            &mut total_composite_nodes,
        )?;
    }
    Ok(())
}

/// Validates a flat pre-order composite node slice (`1..=24` nodes, max depth `4`, valid
/// parent indices pointing to `Row`/`Col`, valid field bounds, and unique non-empty IDs).
#[allow(clippy::too_many_lines)]
pub(crate) fn validate_composite_nodes<'a>(
    nodes: &'a [CompositeNode],
    seen_ids: &mut HashSet<&'a str>,
) -> Result<(), SceneError> {
    if nodes.is_empty() || nodes.len() > MAX_NODES_PER_COMPOSITE {
        return Err(SceneError::Validation(
            "composite widget must contain between 1 and 24 nodes",
        ));
    }

    let mut depths: Vec<usize> = Vec::with_capacity(nodes.len());

    for (idx, n) in nodes.iter().enumerate() {
        let depth = if idx == 0 {
            if !matches!(n.parent_idx, None | Some(-1)) {
                return Err(SceneError::Validation(
                    "composite root node parent_idx must be None or -1",
                ));
            }
            0usize
        } else {
            let Some(p) = n.parent_idx else {
                return Err(SceneError::Validation(
                    "non-root composite node must specify parent_idx",
                ));
            };
            if p < 0 {
                return Err(SceneError::Validation(
                    "non-root composite node parent_idx must be >= 0",
                ));
            }
            let pu = usize::try_from(p)
                .map_err(|_| SceneError::Validation("composite node parent_idx out of bounds"))?;
            if pu >= idx {
                return Err(SceneError::Validation(
                    "composite node parent_idx must precede node index (pre-order)",
                ));
            }
            if !matches!(
                nodes[pu].kind,
                CompositeNodeKind::Row | CompositeNodeKind::Col
            ) {
                return Err(SceneError::Validation(
                    "composite node parent must be a row or col container",
                ));
            }
            let d = depths[pu] + 1;
            if d > MAX_COMPOSITE_DEPTH {
                return Err(SceneError::Validation(
                    "composite node tree exceeds maximum depth (4)",
                ));
            }
            d
        };
        depths.push(depth);

        if let Some(ref id) = n.id {
            if id.is_empty() || id.len() > MAX_WIDGET_ID_LEN || id.contains('\0') {
                return Err(SceneError::Validation(
                    "composite node id invalid or out of bounds",
                ));
            }
            if !seen_ids.insert(id.as_str()) {
                return Err(SceneError::Validation(
                    "duplicate widget or composite sub-node id in scene",
                ));
            }
        }
        if let Some(ref text) = n.text
            && (text.len() > MAX_LABEL_LEN || text.contains('\0'))
        {
            return Err(SceneError::Validation(
                "composite node text invalid or exceeds MAX_LABEL_LEN",
            ));
        }
        if n.bg_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
            return Err(SceneError::Validation(
                "composite node bg_rgb exceeds 0x00FFFFFF",
            ));
        }
        if n.fg_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
            return Err(SceneError::Validation(
                "composite node fg_rgb exceeds 0x00FFFFFF",
            ));
        }
        if n.grow.is_some_and(|g| g > MAX_NODE_GROW) {
            return Err(SceneError::Validation("composite node grow exceeds 16"));
        }
        if n.w_px.is_some_and(|w| w > MAX_NODE_W_PX) {
            return Err(SceneError::Validation("composite node w_px exceeds 1024"));
        }
        if n.h_px.is_some_and(|h| h > MAX_NODE_H_PX) {
            return Err(SceneError::Validation("composite node h_px exceeds 600"));
        }
        if n.gap_px.is_some_and(|g| g > MAX_NODE_GAP_PX) {
            return Err(SceneError::Validation("composite node gap_px exceeds 64"));
        }
        if n.pad_px.is_some_and(|p| p > MAX_NODE_PAD_PX) {
            return Err(SceneError::Validation("composite node pad_px exceeds 64"));
        }
        if n.font_size
            .is_some_and(|fs| !matches!(fs, 0 | 14 | 16 | 20 | 24 | 32))
        {
            return Err(SceneError::Validation(
                "composite node font_size must be one of 0, 14, 16, 20, 24, 32",
            ));
        }
        if let (Some(min_v), Some(max_v)) = (n.min_value, n.max_value)
            && min_v > max_v
        {
            return Err(SceneError::Validation(
                "composite node min_value cannot exceed max_value",
            ));
        }
        if let Some(ref hex_str) = n.img_hash16
            && crate::assets::parse_hash16_hex(hex_str).is_err()
        {
            return Err(SceneError::Validation(
                "composite node img_hash16 must be 32 valid hex characters",
            ));
        }
        if let Some(ref icon) = n.icon {
            validate_icon_spec(icon)?;
        }
        validate_active_state_fields(
            n.active_icon.as_ref(),
            n.active_label.as_deref(),
            n.active_bg_rgb,
            n.active_fg_rgb,
        )?;
    }

    Ok(())
}

fn validate_icon_spec(spec: &IconSpec) -> Result<(), SceneError> {
    if !lucide_exists(&spec.name) {
        return Err(SceneError::UnknownIcon(spec.name.clone()));
    }
    if spec.color_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(SceneError::Validation("icon color_rgb exceeds 0x00FFFFFF"));
    }
    if spec
        .size_px
        .is_some_and(|sz| !(MIN_ICON_SIZE_PX..=MAX_ICON_SIZE_PX).contains(&sz))
    {
        return Err(SceneError::Validation("icon size_px must be in 16..=96"));
    }
    if spec
        .stroke_width_x10
        .is_some_and(|sw| !(MIN_STROKE_WIDTH_X10..=MAX_STROKE_WIDTH_X10).contains(&sw))
    {
        return Err(SceneError::Validation(
            "icon stroke_width_x10 must be in 10..=30",
        ));
    }
    Ok(())
}

fn validate_active_state_fields(
    active_icon: Option<&IconSpec>,
    active_label: Option<&str>,
    active_background: Option<u32>,
    active_foreground: Option<u32>,
) -> Result<(), SceneError> {
    if let Some(icon) = active_icon {
        validate_icon_spec(icon)?;
    }
    if let Some(lbl) = active_label
        && (lbl.len() > MAX_LABEL_LEN || lbl.chars().any(char::is_control))
    {
        return Err(SceneError::Validation(
            "active_label exceeds MAX_LABEL_LEN or contains control characters",
        ));
    }
    if active_background.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(SceneError::Validation("active_bg_rgb exceeds 0x00FFFFFF"));
    }
    if active_foreground.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(SceneError::Validation("active_fg_rgb exceeds 0x00FFFFFF"));
    }
    Ok(())
}

fn validate_widget<'a>(
    w: &'a WidgetDef,
    cols: u8,
    rows: u8,
    widget_ids: &mut HashSet<&'a str>,
    total_composite_nodes: &mut usize,
) -> Result<(), SceneError> {
    if w.id.is_empty() || w.id.len() > MAX_WIDGET_ID_LEN || w.id.contains('\0') {
        return Err(SceneError::Validation("widget id invalid or out of bounds"));
    }
    if w.label.len() > MAX_LABEL_LEN || w.label.contains('\0') {
        return Err(SceneError::Validation(
            "widget label invalid or exceeds MAX_LABEL_LEN",
        ));
    }
    if w.sublabel
        .as_ref()
        .is_some_and(|s| s.len() > MAX_LABEL_LEN || s.contains('\0'))
    {
        return Err(SceneError::Validation(
            "widget sublabel invalid or exceeds MAX_LABEL_LEN",
        ));
    }
    if w.row_span == 0 || w.col_span == 0 {
        return Err(SceneError::Validation("widget span must be >= 1"));
    }
    if u16::from(w.col) + u16::from(w.col_span) > u16::from(cols) {
        return Err(SceneError::Validation("widget exceeds tab column bounds"));
    }
    if u16::from(w.row) + u16::from(w.row_span) > u16::from(rows) {
        return Err(SceneError::Validation("widget exceeds tab row bounds"));
    }
    if w.bg_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(SceneError::Validation("widget bg_rgb exceeds 0x00FFFFFF"));
    }
    if w.fg_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(SceneError::Validation("widget fg_rgb exceeds 0x00FFFFFF"));
    }
    if let (Some(min_v), Some(max_v)) = (w.min_value, w.max_value)
        && min_v > max_v
    {
        return Err(SceneError::Validation(
            "widget min_value cannot exceed max_value",
        ));
    }
    if let Some(ref hex_str) = w.img_hash16
        && crate::assets::parse_hash16_hex(hex_str).is_err()
    {
        return Err(SceneError::Validation(
            "widget img_hash16 must be 32 valid hex characters",
        ));
    }
    if let Some(ref icon) = w.icon {
        validate_icon_spec(icon)?;
    }
    validate_active_state_fields(
        w.active_icon.as_ref(),
        w.active_label.as_deref(),
        w.active_bg_rgb,
        w.active_fg_rgb,
    )?;
    if let Some(ref tid) = w.template_id
        && (tid.is_empty() || tid.len() > MAX_WIDGET_ID_LEN || tid.contains('\0'))
    {
        return Err(SceneError::Validation(
            "widget template_id invalid or out of bounds",
        ));
    }
    if !widget_ids.insert(w.id.as_str()) {
        return Err(SceneError::Validation("duplicate widget id in scene"));
    }

    if w.kind == WidgetKind::Composite {
        validate_composite_nodes(&w.nodes, widget_ids)?;
        *total_composite_nodes = total_composite_nodes.saturating_add(w.nodes.len());
        if *total_composite_nodes > MAX_COMPOSITE_NODES_PER_TAB {
            return Err(SceneError::Validation(
                "tab total composite node count exceeds 96",
            ));
        }
    } else if !w.nodes.is_empty() {
        return Err(SceneError::Validation(
            "only composite widgets may contain child nodes",
        ));
    }
    Ok(())
}

/// Encode a [`SceneDocument`] into canonical integer-keyed CBOR and compute its SHA-256 digest.
pub fn encode_scene_cbor(doc: &SceneDocument) -> Result<(Vec<u8>, [u8; 32]), SceneError> {
    doc.validate()?;
    let wire = doc.to_wire();
    let bytes = minicbor::to_vec(&wire).map_err(|err| SceneError::Encode(err.to_string()))?;
    if bytes.is_empty() {
        return Err(SceneError::EmptyPayload);
    }
    if bytes.len() > MAX_SCENE_DOCUMENT_BYTES {
        return Err(SceneError::TooLarge {
            len: bytes.len(),
            max: MAX_SCENE_DOCUMENT_BYTES,
        });
    }
    let sha256: [u8; 32] = Sha256::digest(&bytes).into();
    Ok((bytes, sha256))
}

/// Decode a wire CBOR byte slice back into [`WireSceneDocument`] (used by tests & diagnostics).
pub fn decode_wire_scene_cbor(bytes: &[u8]) -> Result<WireSceneDocument, SceneError> {
    if bytes.is_empty() {
        return Err(SceneError::EmptyPayload);
    }
    minicbor::decode(bytes).map_err(|err| SceneError::Decode(err.to_string()))
}

/// Split an encoded scene document into the transactional `SceneBegin`, `SceneChunk`
/// (`<= MAX_SCENE_CHUNK` bytes each), and `SceneCommit` protocol payload sequence.
pub fn build_scene_transfer_messages(
    rev: u64,
    bytes: &[u8],
    sha256: [u8; 32],
) -> Result<Vec<Payload>, SceneError> {
    if rev == 0 {
        return Err(SceneError::Validation("scene revision must be >= 1"));
    }
    if bytes.is_empty() {
        return Err(SceneError::EmptyPayload);
    }
    if bytes.len() > MAX_SCENE_DOCUMENT_BYTES {
        return Err(SceneError::TooLarge {
            len: bytes.len(),
            max: MAX_SCENE_DOCUMENT_BYTES,
        });
    }

    let actual_digest: [u8; 32] = Sha256::digest(bytes).into();
    if actual_digest != sha256 {
        return Err(SceneError::DigestMismatch);
    }

    let total_len = u32::try_from(bytes.len()).map_err(|_| SceneError::TooLarge {
        len: bytes.len(),
        max: MAX_SCENE_DOCUMENT_BYTES,
    })?;

    let chunk_count = bytes.len().div_ceil(MAX_SCENE_CHUNK);
    let mut payloads = Vec::with_capacity(chunk_count + 2);

    payloads.push(Payload::SceneBegin(SceneBegin {
        rev,
        total_len,
        sha256,
    }));

    let mut offset: usize = 0;
    for chunk in bytes.chunks(MAX_SCENE_CHUNK) {
        let offset_u32 = u32::try_from(offset).map_err(|_| SceneError::TooLarge {
            len: offset,
            max: MAX_SCENE_DOCUMENT_BYTES,
        })?;
        payloads.push(Payload::SceneChunk(SceneChunk {
            rev,
            offset: offset_u32,
            data: chunk.to_vec(),
        }));
        offset += chunk.len();
    }

    payloads.push(Payload::SceneCommit(SceneCommit { rev }));
    Ok(payloads)
}

/// Convenience helper: encode `doc` and return `(sha256, transfer_payloads)`.
pub fn build_scene_transfer(doc: &SceneDocument) -> Result<([u8; 32], Vec<Payload>), SceneError> {
    let (bytes, sha256) = encode_scene_cbor(doc)?;
    let payloads = build_scene_transfer_messages(doc.revision, &bytes, sha256)?;
    Ok((sha256, payloads))
}

#[cfg(test)]
fn make_button(id: &str, label: &str, row: u8, col: u8, bg_rgb: u32) -> WidgetDef {
    make_button_icon(id, label, row, col, bg_rgb, None)
}

fn make_button_icon(
    id: &str,
    label: &str,
    row: u8,
    col: u8,
    bg_rgb: u32,
    icon: Option<&str>,
) -> WidgetDef {
    WidgetDef {
        id: id.to_owned(),
        kind: WidgetKind::Button,
        label: label.to_owned(),
        sublabel: None,
        row,
        col,
        row_span: 1,
        col_span: 1,
        bg_rgb: Some(bg_rgb),
        fg_rgb: Some(0x00F8_FAFC),
        min_value: None,
        max_value: None,
        value: None,
        long_press_ms: Some(DEFAULT_LONG_PRESS_MS),
        img_hash16: None,
        icon: icon.map(IconSpec::new),
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        active_fg_rgb: None,
        nodes: Vec::new(),
        template_id: None,
    }
}

fn make_button_span(
    id: &str,
    label: &str,
    sublabel: Option<&str>,
    pos: (u8, u8),
    span: (u8, u8),
    bg_rgb: u32,
    icon: Option<&str>,
) -> WidgetDef {
    WidgetDef {
        id: id.to_owned(),
        kind: WidgetKind::Button,
        label: label.to_owned(),
        sublabel: sublabel.map(str::to_owned),
        row: pos.0,
        col: pos.1,
        row_span: span.0,
        col_span: span.1,
        bg_rgb: Some(bg_rgb),
        fg_rgb: Some(0x00F8_FAFC),
        min_value: None,
        max_value: None,
        value: None,
        long_press_ms: Some(DEFAULT_LONG_PRESS_MS),
        img_hash16: None,
        icon: icon.map(IconSpec::new),
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        active_fg_rgb: None,
        nodes: Vec::new(),
        template_id: None,
    }
}

/// Build the compact `6×4` default `1024×600` deck layout using the 3 built-in composable
/// meta-widgets (`media_player`, `sys_monitor`, `volume_strip`) plus quick-action keys:
/// - **Main (`main`)**:
///   - `(0,0)` `2×2` `media_player` (album art, title, artist, progress bar, prev/play/next)
///   - `(2,0)` `2×1` `sys_monitor` (local clock + live CPU/RAM bars)
///   - `(4,0)` `1×1` `Focus 25m` (Pomodoro Lua script)
///   - `(5,0)` `1×2` `volume_strip` (vertical master slider + `+/-` + `MUTE`)
///   - `(2,1)` `1×1` `Copy`, `(3,1)` `1×1` `Paste`, `(4,1)` `1×1` `Switch PC`
///   - `(5,2)` `1×1` `Utilities ->`, `(5,3)` `1×1` `Panic Rel`
///   - Leaves 10 clean macro slots (`cols 0..5, rows 2..4`) open for user customization.
/// - **Utilities (`utilities`)**: `<- Main Deck`, quick audio presets (`Mute`, `Vol 25%`, `Vol 75%`,
///   `Vol 100%`), `Switch PC`, `Hold PTT`, `Release All`, `Stop Media`, and `Host Stats`.
///
/// Copy/Paste bindings use allowlisted `NamedHotkey` IDs (`"edit.copy"` / `"edit.paste"`)
/// rather than high-privilege `ArbitraryKeyboard`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn default_phase1b_scene() -> SceneDocument {
    let media_tpl = crate::meta_widgets::builtin_media_player_template();
    let sys_tpl = crate::meta_widgets::builtin_sys_monitor_template();
    let vol_tpl = crate::meta_widgets::builtin_volume_strip_template();

    let main_widgets = vec![
        // (col=0, row=0) 2x2 Media Player composite meta-widget
        crate::meta_widgets::instantiate_template(&media_tpl, "widget_media_player", 0, 0),
        // (col=2, row=0) 2x1 System Monitor + Local Clock composite meta-widget
        crate::meta_widgets::instantiate_template(&sys_tpl, "widget_sys_monitor", 0, 2),
        // (col=4, row=0) 1x1 Pomodoro Focus button
        make_button_span(
            "btn_focus_pomo",
            "Focus 25m",
            Some("Pomodoro"),
            (0, 4),
            (1, 1),
            0x0005_9669,
            Some("timer"),
        ),
        // (col=5, row=0) 1x2 Master Volume Strip composite meta-widget
        crate::meta_widgets::instantiate_template(&vol_tpl, "widget_volume_strip", 0, 5),
        // (col=2..=4, row=1) Quick Actions Row
        make_button_icon("btn_copy", "Copy", 1, 2, 0x0033_4155, Some("copy")),
        make_button_icon("btn_paste", "Paste", 1, 3, 0x0033_4155, Some("clipboard")),
        make_button_icon(
            "btn_cycle_pc",
            "Switch PC",
            1,
            4,
            0x007C_3AED,
            Some("monitor"),
        ),
        // (col=5, row=2..=3) Right-edge navigation & safety keys
        make_button_icon(
            "btn_tab_utils",
            "Utilities ->",
            2,
            5,
            0x004F_46E5,
            Some("layers"),
        ),
        make_button_icon(
            "btn_release_keys",
            "Panic Rel",
            3,
            5,
            0x0099_1B1B,
            Some("shield-exclamation-point"),
        ),
    ];

    let utilities_widgets = vec![
        make_button_span(
            "btn_tab_main",
            "<- Main Deck",
            None,
            (0, 0),
            (1, 2),
            0x004F_46E5,
            Some("arrow-left"),
        ),
        WidgetDef {
            icon: Some(IconSpec::with_style("volume-2", 0x00E2_E8F0, 28)),
            active_icon: Some(IconSpec::with_style("volume-x", 0x00F8_FAFC, 28)),
            active_bg_rgb: Some(0x0099_1B1B),
            ..make_button_icon("btn_util_mute", "Mute", 0, 2, 0x00B4_5309, None)
        },
        make_button_icon(
            "btn_util_vol_25",
            "Vol 25%",
            0,
            3,
            0x001E_293B,
            Some("volume-1"),
        ),
        make_button_icon(
            "btn_util_vol_75",
            "Vol 75%",
            0,
            4,
            0x001E_293B,
            Some("volume-2"),
        ),
        make_button_icon(
            "btn_util_vol_100",
            "Vol 100%",
            0,
            5,
            0x001E_293B,
            Some("volume-2"),
        ),
        make_button_span(
            "btn_util_cycle",
            "Switch PC",
            None,
            (1, 0),
            (1, 2),
            0x007C_3AED,
            Some("monitor"),
        ),
        make_button_span(
            "btn_hold_ptt",
            "Hold PTT",
            None,
            (1, 2),
            (1, 2),
            0x0005_9669,
            Some("mic"),
        ),
        make_button_span(
            "btn_util_release",
            "Release All",
            None,
            (1, 4),
            (1, 2),
            0x0099_1B1B,
            Some("shield-exclamation-point"),
        ),
        make_button_span(
            "btn_util_stop",
            "Stop Media",
            None,
            (2, 0),
            (1, 2),
            0x007F_1D1D,
            Some("square"),
        ),
        make_button_span(
            "btn_util_stats",
            "Host Stats",
            None,
            (2, 2),
            (1, 2),
            0x000F_766E,
            Some("activity"),
        ),
    ];

    let mut actions = BTreeMap::new();
    // Template default actions (btn_prev, btn_play_pause, btn_next, slider_master, btn_vol_up, btn_vol_down, btn_mute)
    actions.extend(media_tpl.default_actions);
    actions.extend(sys_tpl.default_actions);
    actions.extend(vol_tpl.default_actions);

    // Main tab top-level button actions
    actions.insert(
        "btn_copy".to_owned(),
        ButtonAction::Agent(AgentCommand::NamedHotkey {
            id: "edit.copy".to_owned(),
            press_or_tap: HotkeyMode::Tap,
        }),
    );
    actions.insert(
        "btn_paste".to_owned(),
        ButtonAction::Agent(AgentCommand::NamedHotkey {
            id: "edit.paste".to_owned(),
            press_or_tap: HotkeyMode::Tap,
        }),
    );
    actions.insert(
        "btn_tab_utils".to_owned(),
        ButtonAction::SwitchTab {
            tab_id: "utilities".to_owned(),
        },
    );
    actions.insert("btn_cycle_pc".to_owned(), ButtonAction::CycleTarget);
    actions.insert(
        "btn_release_keys".to_owned(),
        ButtonAction::Agent(AgentCommand::ReleaseAll),
    );

    // Utilities tab actions
    actions.insert(
        "btn_tab_main".to_owned(),
        ButtonAction::SwitchTab {
            tab_id: "main".to_owned(),
        },
    );
    actions.insert(
        "btn_util_mute".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::MuteToggle)),
    );
    actions.insert(
        "btn_util_vol_25".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeSet {
            target: VolumeTarget::Master,
            level_0_to_1000: 250,
        }),
    );
    actions.insert(
        "btn_util_vol_75".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeSet {
            target: VolumeTarget::Master,
            level_0_to_1000: 750,
        }),
    );
    actions.insert(
        "btn_util_vol_100".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeSet {
            target: VolumeTarget::Master,
            level_0_to_1000: 1000,
        }),
    );
    actions.insert("btn_util_cycle".to_owned(), ButtonAction::CycleTarget);
    actions.insert(
        "btn_hold_ptt".to_owned(),
        ButtonAction::HoldKey {
            keys: vec![KeyCode::Physical(PhysicalKey::F13)],
            mods: vec![Modifier::Shift],
            ttl_ms: Some(15_000),
        },
    );
    actions.insert(
        "btn_util_release".to_owned(),
        ButtonAction::Agent(AgentCommand::ReleaseAll),
    );
    actions.insert(
        "btn_util_stop".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Stop)),
    );
    actions.insert(
        "btn_util_stats".to_owned(),
        ButtonAction::Agent(AgentCommand::GetStats),
    );

    SceneDocument {
        revision: 1,
        name: "Phase 1B Standalone Deck".to_owned(),
        screen_w: DEFAULT_SCREEN_W,
        screen_h: DEFAULT_SCREEN_H,
        long_press_ms: DEFAULT_LONG_PRESS_MS,
        active_tab: "main".to_owned(),
        tabs: vec![
            TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                cols: 6,
                rows: 4,
                widgets: main_widgets,
            },
            TabDef {
                id: "utilities".to_owned(),
                title: "Utilities".to_owned(),
                scope: TabScope::Global,
                cols: 6,
                rows: 4,
                widgets: utilities_widgets,
            },
        ],
        actions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn default_phase1b_scene_matches_wire_schema_and_uses_named_hotkeys() {
        let mut scene = default_phase1b_scene();
        scene.validate().expect("default scene must be valid");
        assert_eq!(scene.tabs.len(), 2);

        let main = &scene.tabs[0];
        assert_eq!(main.id, "main");
        assert_eq!(main.cols, 6);
        assert_eq!(main.rows, 4);

        // Verify zero overlaps and 14 occupied cells (freeing 10 clean macro slots!) on the main 6x4 tab.
        let mut occupied = [[false; 6]; 4];
        for w in &main.widgets {
            for r in w.row..(w.row + w.row_span) {
                for c in w.col..(w.col + w.col_span) {
                    assert!(
                        !occupied[r as usize][c as usize],
                        "overlapping widget `{}` at ({c}, {r})",
                        w.id
                    );
                    occupied[r as usize][c as usize] = true;
                }
            }
        }
        let occupied_count = occupied.iter().flatten().filter(|&&cell| cell).count();
        assert_eq!(
            occupied_count, 14,
            "main 6x4 tab must occupy 14 cells and leave 10 free macro slots"
        );

        // Verify composite sub-nodes are discoverable via has_widget() & master_volume_widget_ids().
        assert!(scene.has_widget("media_art"));
        assert!(scene.has_widget("media_title"));
        assert!(scene.has_widget("media_artist"));
        assert!(scene.has_widget("media_prog"));
        assert!(scene.has_widget("clock_time"));
        assert!(scene.has_widget("clock_date"));
        assert!(scene.has_widget("bar_cpu"));
        assert!(scene.has_widget("lbl_cpu"));
        assert!(scene.has_widget("bar_ram"));
        assert!(scene.has_widget("lbl_ram"));
        assert!(scene.has_widget("vol_pct"));
        assert!(scene.has_widget("slider_master"));
        assert_eq!(
            scene.master_volume_widget_ids(),
            vec!["slider_master".to_owned()]
        );

        // Verify zero overlaps on the utilities 6x4 tab as well.
        let utilities = &scene.tabs[1];
        assert_eq!(utilities.id, "utilities");
        assert_eq!(utilities.cols, 6);
        assert_eq!(utilities.rows, 4);
        let mut util_occupied = [[false; 6]; 4];
        for w in &utilities.widgets {
            for r in w.row..(w.row + w.row_span) {
                for c in w.col..(w.col + w.col_span) {
                    assert!(
                        !util_occupied[r as usize][c as usize],
                        "overlapping utilities widget `{}` at ({c}, {r})",
                        w.id
                    );
                    util_occupied[r as usize][c as usize] = true;
                }
            }
        }

        assert_eq!(
            scene.action_for("btn_copy"),
            Some(&ButtonAction::Agent(AgentCommand::NamedHotkey {
                id: "edit.copy".to_owned(),
                press_or_tap: HotkeyMode::Tap,
            }))
        );
        assert_eq!(
            scene.action_for("btn_paste"),
            Some(&ButtonAction::Agent(AgentCommand::NamedHotkey {
                id: "edit.paste".to_owned(),
                press_or_tap: HotkeyMode::Tap,
            }))
        );
        assert_eq!(
            scene.action_for("btn_tab_utils"),
            Some(&ButtonAction::SwitchTab {
                tab_id: "utilities".to_owned(),
            })
        );
        assert_eq!(
            scene.action_for("btn_tab_main"),
            Some(&ButtonAction::SwitchTab {
                tab_id: "main".to_owned(),
            })
        );
        assert_eq!(
            scene.action_for("btn_play_pause"),
            Some(&ButtonAction::Agent(AgentCommand::Media(
                MediaCmd::PlayPause
            )))
        );
        assert_eq!(
            scene.action_for("slider_master"),
            Some(&ButtonAction::VolumeSlider {
                target: VolumeTarget::Master,
            })
        );

        let (cbor, sha256) = encode_scene_cbor(&scene).expect("encode");
        let decoded = decode_wire_scene_cbor(&cbor).expect("decode");
        assert_eq!(decoded.schema_version, WIRE_SCENE_SCHEMA_VERSION);
        assert_eq!(decoded.revision, 1);
        assert_eq!(decoded.screen_w, DEFAULT_SCREEN_W);
        assert_eq!(decoded.screen_h, DEFAULT_SCREEN_H);
        assert_eq!(decoded.active_tab_index, Some(0));
        assert_eq!(decoded.tabs.len(), 2);
        assert_eq!(decoded.tabs[0].widgets.len(), main.widgets.len());
        assert_eq!(decoded.tabs[0].widgets[0].kind, WidgetKind::Composite);
        assert_eq!(
            decoded.tabs[0].widgets[0].nodes.as_ref().map(Vec::len),
            Some(12)
        );

        // Switching active_tab to "utilities" projects active_tab_index = Some(1) on CBOR key 6.
        scene.active_tab = "utilities".to_owned();
        let (cbor2, _) = encode_scene_cbor(&scene).expect("encode tab 1");
        assert!(
            cbor2.ends_with(&[0x06, 0x01]),
            "expected CBOR key 6 = 1 at end of WireSceneDocument"
        );
        let decoded2 = decode_wire_scene_cbor(&cbor2).expect("decode tab 1");
        assert_eq!(decoded2.active_tab_index, Some(1));

        let msgs = build_scene_transfer_messages(scene.revision, &cbor, sha256).expect("chunks");
        assert!(matches!(msgs.first(), Some(Payload::SceneBegin(_))));
        assert!(matches!(msgs.last(), Some(Payload::SceneCommit(_))));
    }

    #[test]
    fn multi_chunk_scene_splits_at_max_scene_chunk_boundary() {
        let payload = vec![0xABu8; MAX_SCENE_CHUNK * 2 + 17];
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let msgs = build_scene_transfer_messages(7, &payload, digest).expect("multi-chunk");
        assert_eq!(msgs.len(), 5);
        if let Payload::SceneChunk(c0) = &msgs[1] {
            assert_eq!(c0.offset, 0);
            assert_eq!(c0.data.len(), MAX_SCENE_CHUNK);
        } else {
            panic!("expected chunk 0");
        }
        if let Payload::SceneChunk(c2) = &msgs[3] {
            assert_eq!(c2.offset as usize, MAX_SCENE_CHUNK * 2);
            assert_eq!(c2.data.len(), 17);
        } else {
            panic!("expected chunk 2");
        }
    }

    #[test]
    fn validates_grid_bounds_rgb_and_min_max_values() {
        let mut out_of_col = default_phase1b_scene();
        out_of_col.tabs[0].widgets[0].col = 5;
        out_of_col.tabs[0].widgets[0].col_span = 2;
        assert!(matches!(
            encode_scene_cbor(&out_of_col),
            Err(SceneError::Validation(_))
        ));

        let mut out_of_row = default_phase1b_scene();
        out_of_row.tabs[0].widgets[0].row = 3;
        out_of_row.tabs[0].widgets[0].row_span = 2;
        assert!(matches!(
            encode_scene_cbor(&out_of_row),
            Err(SceneError::Validation(_))
        ));

        let mut bad_rgb = default_phase1b_scene();
        bad_rgb.tabs[0].widgets[0].bg_rgb = Some(0x0100_0000);
        assert!(matches!(
            encode_scene_cbor(&bad_rgb),
            Err(SceneError::Validation(_))
        ));

        let mut bad_range = default_phase1b_scene();
        bad_range.tabs[0].widgets[0].min_value = Some(100);
        bad_range.tabs[0].widgets[0].max_value = Some(50);
        assert!(matches!(
            encode_scene_cbor(&bad_range),
            Err(SceneError::Validation(_))
        ));
    }

    #[test]
    fn rejects_mismatched_digest_and_enforces_schema_scene_limits() {
        let payload = vec![1u8, 2, 3];
        let bad_digest = [0u8; 32];
        assert_eq!(
            build_scene_transfer_messages(1, &payload, bad_digest),
            Err(SceneError::DigestMismatch)
        );

        // Exceeding MAX_SCENE_BYTES (16384) rejected
        let huge = vec![0x42u8; MAX_SCENE_BYTES + 1];
        let huge_digest: [u8; 32] = Sha256::digest(&huge).into();
        assert_eq!(
            build_scene_transfer_messages(1, &huge, huge_digest),
            Err(SceneError::TooLarge {
                len: MAX_SCENE_BYTES + 1,
                max: MAX_SCENE_BYTES
            })
        );

        // Exceeding MAX_TABS_PER_SCENE (8) rejected
        let mut too_many_tabs = default_phase1b_scene();
        for i in 1..=MAX_TABS_PER_SCENE {
            too_many_tabs.tabs.push(TabDef {
                id: format!("tab_{i}"),
                title: format!("Tab {i}"),
                scope: TabScope::Global,
                cols: 2,
                rows: 2,
                widgets: Vec::new(),
            });
        }
        assert!(matches!(
            encode_scene_cbor(&too_many_tabs),
            Err(SceneError::Validation(_))
        ));

        // Exceeding MAX_WIDGETS_PER_TAB (24) rejected
        let mut too_many_widgets = default_phase1b_scene();
        too_many_widgets.tabs[0].cols = 8;
        too_many_widgets.tabs[0].rows = 4;
        too_many_widgets.tabs[0].widgets = (0..=MAX_WIDGETS_PER_TAB)
            .map(|i| make_button(&format!("w_{i}"), "Btn", (i / 8) as u8, (i % 8) as u8, 0))
            .collect();
        assert!(matches!(
            encode_scene_cbor(&too_many_widgets),
            Err(SceneError::Validation(_))
        ));
    }

    #[test]
    fn rejects_embedded_nul_bytes_in_scene_and_action_strings() {
        let mut bad_name = default_phase1b_scene();
        bad_name.name = "Deck\0Hidden".to_owned();
        assert!(matches!(
            bad_name.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_active_tab = default_phase1b_scene();
        bad_active_tab.active_tab = "main\0x".to_owned();
        assert!(matches!(
            bad_active_tab.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_tab_id = default_phase1b_scene();
        bad_tab_id.tabs[0].id = "main\0x".to_owned();
        bad_tab_id.active_tab = "main\0x".to_owned();
        assert!(matches!(
            bad_tab_id.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_tab_title = default_phase1b_scene();
        bad_tab_title.tabs[0].title = "Main\0Title".to_owned();
        assert!(matches!(
            bad_tab_title.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_widget_id = default_phase1b_scene();
        bad_widget_id.tabs[0].widgets[0].id = "btn_a\0b".to_owned();
        assert!(matches!(
            bad_widget_id.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_widget_label = default_phase1b_scene();
        bad_widget_label.tabs[0].widgets[0].label = "Play\0Inject".to_owned();
        assert!(matches!(
            bad_widget_label.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_widget_sublabel = default_phase1b_scene();
        bad_widget_sublabel.tabs[0].widgets[0].sublabel = Some("50%\0".to_owned());
        assert!(matches!(
            bad_widget_sublabel.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_action_key = default_phase1b_scene();
        bad_action_key
            .actions
            .insert("btn\0evil".to_owned(), ButtonAction::CycleTarget);
        assert!(matches!(
            bad_action_key.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_action_id = default_phase1b_scene();
        bad_action_id.actions.insert(
            "btn_copy".to_owned(),
            ButtonAction::Agent(AgentCommand::NamedHotkey {
                id: "edit.copy\0extra".to_owned(),
                press_or_tap: HotkeyMode::Tap,
            }),
        );
        assert!(matches!(
            bad_action_id.validate(),
            Err(SceneError::Validation(_))
        ));
    }

    fn blank_node(kind: CompositeNodeKind, parent_idx: Option<i16>) -> CompositeNode {
        CompositeNode {
            kind,
            parent_idx,
            id: None,
            text: None,
            bg_rgb: None,
            fg_rgb: None,
            grow: None,
            w_px: None,
            h_px: None,
            gap_px: None,
            pad_px: None,
            font_size: None,
            vertical: None,
            value: None,
            min_value: None,
            max_value: None,
            img_hash16: None,
            icon: None,
            active_icon: None,
            active_label: None,
            active_bg_rgb: None,
            active_fg_rgb: None,
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn composite_nodes_wire_cbor_and_validation_edge_cases() {
        // 1. Valid composite widget with image asset hash projects wire_node keys 0..16 and
        //    appears in referenced_asset_hashes().
        let mut scene = default_phase1b_scene();
        let test_hash = "0123456789abcdef0123456789abcdef";
        scene.tabs[0].widgets[0].nodes[2].img_hash16 = Some(test_hash.to_owned());
        scene.validate().expect("valid composite with img_hash16");
        assert_eq!(
            scene.referenced_asset_hashes(),
            vec![crate::assets::parse_hash16_hex(test_hash).expect("hash")]
        );
        let (cbor, _) = encode_scene_cbor(&scene).expect("encode composite cbor");
        let wire = decode_wire_scene_cbor(&cbor).expect("decode composite cbor");
        let wire_nodes = wire.tabs[0].widgets[0]
            .nodes
            .as_ref()
            .expect("composite nodes present on key 14");
        assert_eq!(
            wire_nodes[2].img_hash16,
            Some(crate::assets::parse_hash16_hex(test_hash).expect("hash"))
        );

        // 2. Empty nodes on Composite rejected
        let mut empty_comp = default_phase1b_scene();
        empty_comp.tabs[0].widgets[0].nodes.clear();
        assert!(matches!(
            empty_comp.validate(),
            Err(SceneError::Validation(_))
        ));

        // 3. Non-Composite widget carrying nodes rejected
        let mut non_comp_nodes = default_phase1b_scene();
        non_comp_nodes.tabs[0].widgets[2]
            .nodes
            .push(blank_node(CompositeNodeKind::Label, None));
        assert!(matches!(
            non_comp_nodes.validate(),
            Err(SceneError::Validation(_))
        ));

        // 4. > 24 nodes in a single Composite rejected
        let mut too_many = default_phase1b_scene();
        let mut nodes25 = vec![blank_node(CompositeNodeKind::Col, None)];
        for _ in 0..24 {
            nodes25.push(blank_node(CompositeNodeKind::Label, Some(0)));
        }
        too_many.tabs[0].widgets[0].nodes = nodes25;
        assert!(matches!(
            too_many.validate(),
            Err(SceneError::Validation(_))
        ));

        // 5. > 96 total composite nodes on a single tab rejected (5 composites * 20 nodes = 100)
        let mut over_tab_cap = default_phase1b_scene();
        over_tab_cap.tabs[0].widgets.clear();
        for idx in 0..5u8 {
            let mut n20 = vec![blank_node(CompositeNodeKind::Col, None)];
            for _ in 0..19 {
                n20.push(blank_node(CompositeNodeKind::Label, Some(0)));
            }
            over_tab_cap.tabs[0].widgets.push(WidgetDef {
                id: format!("comp_{idx}"),
                kind: WidgetKind::Composite,
                label: "C".to_owned(),
                sublabel: None,
                row: 0,
                col: idx,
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
                nodes: n20,
                template_id: None,
            });
        }
        assert!(matches!(
            over_tab_cap.validate(),
            Err(SceneError::Validation(_))
        ));

        // 6. Invalid root parent_idx, non-container parent, pre-order violation, depth > 4
        let mut bad_root = default_phase1b_scene();
        bad_root.tabs[0].widgets[0].nodes = vec![blank_node(CompositeNodeKind::Col, Some(0))];
        assert!(matches!(
            bad_root.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut leaf_parent = default_phase1b_scene();
        leaf_parent.tabs[0].widgets[0].nodes = vec![
            blank_node(CompositeNodeKind::Label, None),
            blank_node(CompositeNodeKind::Button, Some(0)),
        ];
        assert!(matches!(
            leaf_parent.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut bad_preorder = default_phase1b_scene();
        bad_preorder.tabs[0].widgets[0].nodes = vec![
            blank_node(CompositeNodeKind::Col, None),
            blank_node(CompositeNodeKind::Row, Some(2)),
            blank_node(CompositeNodeKind::Row, Some(0)),
        ];
        assert!(matches!(
            bad_preorder.validate(),
            Err(SceneError::Validation(_))
        ));

        let mut too_deep = default_phase1b_scene();
        too_deep.tabs[0].widgets[0].nodes = vec![
            blank_node(CompositeNodeKind::Col, None),      // depth 0
            blank_node(CompositeNodeKind::Row, Some(0)),   // depth 1
            blank_node(CompositeNodeKind::Col, Some(1)),   // depth 2
            blank_node(CompositeNodeKind::Row, Some(2)),   // depth 3
            blank_node(CompositeNodeKind::Col, Some(3)),   // depth 4
            blank_node(CompositeNodeKind::Label, Some(4)), // depth 5 > 4!
        ];
        assert!(matches!(
            too_deep.validate(),
            Err(SceneError::Validation(_))
        ));

        // 7. Bounds violations: grow > 16, w_px > 1024, h_px > 600, gap_px > 64, pad_px > 64,
        //    font_size invalid, rgb > 0xFFFFFF, min > max, NUL byte, bad img_hash16, duplicate ID
        let cases: &[fn(&mut CompositeNode)] = &[
            |n| n.grow = Some(17),
            |n| n.w_px = Some(1025),
            |n| n.h_px = Some(601),
            |n| n.gap_px = Some(65),
            |n| n.pad_px = Some(65),
            |n| n.font_size = Some(18),
            |n| n.bg_rgb = Some(0x0100_0000),
            |n| n.fg_rgb = Some(0x0100_0000),
            |n| {
                n.min_value = Some(10);
                n.max_value = Some(5);
            },
            |n| n.text = Some("bad\0txt".to_owned()),
            |n| n.id = Some(String::new()),
            |n| n.img_hash16 = Some("not_hex".to_owned()),
            |n| n.id = Some("btn_copy".to_owned()), // duplicates top-level widget ID!
        ];
        for mutate in cases {
            let mut s = default_phase1b_scene();
            let mut leaf = blank_node(CompositeNodeKind::Label, None);
            mutate(&mut leaf);
            s.tabs[0].widgets[0].nodes = vec![leaf];
            assert!(
                matches!(s.validate(), Err(SceneError::Validation(_))),
                "expected invalid composite node to be rejected"
            );
        }
    }
}
