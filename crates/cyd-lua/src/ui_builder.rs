//! Sandboxed `ui.*` declarative composite-widget builder for Lua 5.4 (`deck:define_widget`).
//!
//! Exposes a read-only `ui` global table with safe constructors:
//! - Containers: `ui.row([opts,] [children])`, `ui.col([opts,] [children])`
//! - Leaves: `ui.button([opts])`, `ui.slider([opts])`, `ui.label([opts])`, `ui.image([opts])`,
//!   `ui.bar([opts])`, `ui.spacer([opts])`
//!
//! Every constructor returns an immutable Rust [`UiNode`] userdata that eagerly enforces all
//! `protocol/schema.cddl` `wire_node` bounds (`<= 24` nodes, depth `<= 4`, valid pixel/font/RGB
//! ranges, no NUL bytes, no hostile metatables, no cycles/DAG blowup) before flattening into a
//! flat pre-order `Vec<LuaCompositeNode>`.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::str::FromStr;

use cyd_assets::{
    IconSpec, MAX_ICON_SIZE_PX, MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10,
    normalize_icon_name,
};
use cyd_protocol::{MAX_LABEL_LEN, MAX_WIDGET_ID_LEN};
use mlua::{ChunkMode, Function, Lua, Table, UserData, Value};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Maximum composite nodes permitted in a single widget template (`protocol/schema.cddl`).
pub const MAX_UI_NODES: usize = 24;

/// Maximum total `UiNode` instances constructed via `ui.*` during a single script initialization
/// (caps untracked Rust heap allocations independently of Lua's memory limit).
pub const MAX_UI_NODES_CONSTRUCTED_PER_INIT: usize = 1024;

/// Maximum cumulative Rust-heap bytes permitted across all `UiNode` strings and JSON action
/// descriptors constructed via `ui.*` during a single initialization (64 KiB).
pub const MAX_UI_HEAP_BYTES_PER_INIT: usize = 64 * 1024;

/// Maximum nesting depth permitted in a composite widget tree (root = depth 0; max = 6).
pub const MAX_UI_DEPTH: usize = 6;

/// Maximum widget templates a single Lua script may define during initialization.
pub const MAX_WIDGET_TEMPLATES_PER_SCRIPT: usize = 16;

/// Maximum flex-grow weight (`wire_node` key 6).
pub const MAX_UI_GROW: u8 = 16;

/// Maximum explicit pixel width (`wire_node` key 7).
pub const MAX_UI_W_PX: u16 = 1024;

/// Maximum explicit pixel height (`wire_node` key 8).
pub const MAX_UI_H_PX: u16 = 600;

/// Maximum flex gap in pixels (`wire_node` key 9).
pub const MAX_UI_GAP_PX: u16 = 64;

/// Maximum container padding in pixels (`wire_node` key 10).
pub const MAX_UI_PAD_PX: u16 = 64;

/// Maximum corner radius in pixels (`wire_node` key 21 / `wire_widget` key 15).
pub const MAX_UI_RADIUS_PX: u8 = 64;

/// Maximum border width in pixels (`wire_node` key 22 / `wire_widget` key 16).
pub const MAX_UI_BORDER_PX: u8 = 8;

/// Maximum horizontal padding in pixels (`wire_node` key 24).
pub const MAX_UI_PAD_X_PX: u8 = 64;

/// Maximum vertical padding in pixels (`wire_node` key 25).
pub const MAX_UI_PAD_Y_PX: u8 = 64;

/// Maximum `max_lines` value (`1..=3`).
pub const MAX_UI_LINES: u8 = 3;

/// Maximum length of the `<key>` portion of a `lua:<key>` [`DataBinding`].
pub const MAX_LUA_BINDING_KEY_LEN: usize = 64;

/// `wire_node` key 26 (`layout_flags`) bit 0: clamp rendered box to `min(w, h)`.
pub const LAYOUT_FLAG_SQUARE: u16 = 0x0001;

/// `wire_node` key 26 (`layout_flags`) bit 1: `LV_LABEL_LONG_MODE_SCROLL_CIRCULAR` marquee.
pub const LAYOUT_FLAG_SCROLL_TEXT: u16 = 0x0002;

/// Maximum 24-bit RGB value (`0x00RRGGBB`).
pub const MAX_UI_RGB: u32 = 0x00FF_FFFF;

/// Maximum template description byte length.
pub const MAX_TEMPLATE_DESC_LEN: usize = 512;

/// Maximum grid column span for a template (`protocol/schema.cddl`).
pub const MAX_TEMPLATE_COL_SPAN: u8 = 16;

/// Maximum grid row span for a template (`protocol/schema.cddl`).
pub const MAX_TEMPLATE_ROW_SPAN: u8 = 12;

/// Flex main-axis alignment matching `wire_node` key `17`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlexAlignMain {
    Start = 0,
    Center = 1,
    End = 2,
    SpaceBetween = 3,
    SpaceEvenly = 4,
    SpaceAround = 5,
}

impl FlexAlignMain {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Center => "center",
            Self::End => "end",
            Self::SpaceBetween => "space_between",
            Self::SpaceEvenly => "space_evenly",
            Self::SpaceAround => "space_around",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "start" => Ok(Self::Start),
            "center" => Ok(Self::Center),
            "end" => Ok(Self::End),
            "space_between" => Ok(Self::SpaceBetween),
            "space_evenly" => Ok(Self::SpaceEvenly),
            "space_around" => Ok(Self::SpaceAround),
            other => Err(format!(
                "invalid `align_main` `{other}` (expected start, center, end, space_between, space_evenly, or space_around)"
            )),
        }
    }
}

/// Flex cross-axis alignment matching `wire_node` key `18`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlexAlignCross {
    Center = 0,
    Start = 1,
    End = 2,
    Stretch = 3,
}

impl FlexAlignCross {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::Start => "start",
            Self::End => "end",
            Self::Stretch => "stretch",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "center" => Ok(Self::Center),
            "start" => Ok(Self::Start),
            "end" => Ok(Self::End),
            "stretch" => Ok(Self::Stretch),
            other => Err(format!(
                "invalid `align_cross` `{other}` (expected center, start, end, or stretch)"
            )),
        }
    }
}

/// Text horizontal alignment matching `wire_node` key `19`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    Left = 0,
    Center = 1,
    Right = 2,
}

impl TextAlign {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "left" => Ok(Self::Left),
            "center" => Ok(Self::Center),
            "right" => Ok(Self::Right),
            other => Err(format!(
                "invalid `text_align` `{other}` (expected left, center, or right)"
            )),
        }
    }
}

/// Image scaling/fit mode matching `wire_node` key `20`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFit {
    Auto = 0,
    Center = 1,
    Contain = 2,
    Cover = 3,
}

impl ImageFit {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Center => "center",
            Self::Contain => "contain",
            Self::Cover => "cover",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "auto" => Ok(Self::Auto),
            "center" => Ok(Self::Center),
            "contain" => Ok(Self::Contain),
            "cover" => Ok(Self::Cover),
            other => Err(format!(
                "invalid `image_fit` `{other}` (expected auto, center, contain, or cover)"
            )),
        }
    }
}

/// Icon placement relative to button text matching `wire_node` key `26` bits `4..=5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconPos {
    Left = 0,
    Top = 1,
    Right = 2,
    Bottom = 3,
}

impl IconPos {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Top => "top",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "left" => Ok(Self::Left),
            "top" => Ok(Self::Top),
            "right" => Ok(Self::Right),
            "bottom" => Ok(Self::Bottom),
            other => Err(format!(
                "invalid `icon_pos` `{other}` (expected left, top, right, or bottom)"
            )),
        }
    }
}

/// Declarative Hub-side live data binding serialized as clean dotted strings (never sent on wire CBOR).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataBinding {
    MediaCard,
    MediaTitle,
    MediaArtist,
    MediaAlbum,
    MediaArt,
    MediaProgress,
    MediaTimeElapsed,
    MediaTimeTotal,
    MediaIsPlaying,
    AudioVolumePct,
    AudioVolumeLevel,
    AudioMuted,
    SysCpuPct,
    SysCpuBar,
    SysRamPct,
    SysRamBar,
    SysRamUsedGb,
    ClockTime,
    ClockDate,
    HostActiveTarget,
    DeckBatteryPct,
    DeckWifiRssi,
    RexWaitingCount,
    RexWaitingLabel,
    RexWaitingActive,
    RexSummary,
    LuaState(String),
}

impl DataBinding {
    /// Returns `true` if `key` is a valid `<key>` suffix for `lua:<key>` (`1..=64` ASCII `[a-z0-9._:-]`).
    #[must_use]
    pub fn is_valid_lua_key(key: &str) -> bool {
        !key.is_empty()
            && key.len() <= MAX_LUA_BINDING_KEY_LEN
            && key.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b':' | b'-')
            })
    }

    /// Parse a canonical binding string into a [`DataBinding`].
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw {
            "media.card" => Ok(Self::MediaCard),
            "media.title" => Ok(Self::MediaTitle),
            "media.artist" => Ok(Self::MediaArtist),
            "media.album" => Ok(Self::MediaAlbum),
            "media.art" => Ok(Self::MediaArt),
            "media.progress" => Ok(Self::MediaProgress),
            "media.time_elapsed" => Ok(Self::MediaTimeElapsed),
            "media.time_total" => Ok(Self::MediaTimeTotal),
            "media.is_playing" => Ok(Self::MediaIsPlaying),
            "audio.volume_pct" => Ok(Self::AudioVolumePct),
            "audio.volume_level" => Ok(Self::AudioVolumeLevel),
            "audio.muted" => Ok(Self::AudioMuted),
            "sys.cpu_pct" => Ok(Self::SysCpuPct),
            "sys.cpu_bar" => Ok(Self::SysCpuBar),
            "sys.ram_pct" => Ok(Self::SysRamPct),
            "sys.ram_bar" => Ok(Self::SysRamBar),
            "sys.ram_used_gb" => Ok(Self::SysRamUsedGb),
            "clock.time" => Ok(Self::ClockTime),
            "clock.date" => Ok(Self::ClockDate),
            "host.active_target" => Ok(Self::HostActiveTarget),
            "deck.battery_pct" => Ok(Self::DeckBatteryPct),
            "deck.wifi_rssi" => Ok(Self::DeckWifiRssi),
            "rex.waiting_count" => Ok(Self::RexWaitingCount),
            "rex.waiting_label" => Ok(Self::RexWaitingLabel),
            "rex.waiting_active" => Ok(Self::RexWaitingActive),
            "rex.summary" => Ok(Self::RexSummary),
            other => {
                if let Some(key) = other.strip_prefix("lua:") {
                    if Self::is_valid_lua_key(key) {
                        return Ok(Self::LuaState(key.to_owned()));
                    }
                    return Err(format!(
                        "invalid `lua:<key>` binding `{other}` (key must be 1..={MAX_LUA_BINDING_KEY_LEN} ASCII [a-z0-9._:-])"
                    ));
                }
                Err(format!("unknown data binding `{other}`"))
            }
        }
    }

    /// Return the canonical dotted string representation of this binding.
    #[must_use]
    pub fn as_cow_str(&self) -> Cow<'static, str> {
        match self {
            Self::MediaCard => Cow::Borrowed("media.card"),
            Self::MediaTitle => Cow::Borrowed("media.title"),
            Self::MediaArtist => Cow::Borrowed("media.artist"),
            Self::MediaAlbum => Cow::Borrowed("media.album"),
            Self::MediaArt => Cow::Borrowed("media.art"),
            Self::MediaProgress => Cow::Borrowed("media.progress"),
            Self::MediaTimeElapsed => Cow::Borrowed("media.time_elapsed"),
            Self::MediaTimeTotal => Cow::Borrowed("media.time_total"),
            Self::MediaIsPlaying => Cow::Borrowed("media.is_playing"),
            Self::AudioVolumePct => Cow::Borrowed("audio.volume_pct"),
            Self::AudioVolumeLevel => Cow::Borrowed("audio.volume_level"),
            Self::AudioMuted => Cow::Borrowed("audio.muted"),
            Self::SysCpuPct => Cow::Borrowed("sys.cpu_pct"),
            Self::SysCpuBar => Cow::Borrowed("sys.cpu_bar"),
            Self::SysRamPct => Cow::Borrowed("sys.ram_pct"),
            Self::SysRamBar => Cow::Borrowed("sys.ram_bar"),
            Self::SysRamUsedGb => Cow::Borrowed("sys.ram_used_gb"),
            Self::ClockTime => Cow::Borrowed("clock.time"),
            Self::ClockDate => Cow::Borrowed("clock.date"),
            Self::HostActiveTarget => Cow::Borrowed("host.active_target"),
            Self::DeckBatteryPct => Cow::Borrowed("deck.battery_pct"),
            Self::DeckWifiRssi => Cow::Borrowed("deck.wifi_rssi"),
            Self::RexWaitingCount => Cow::Borrowed("rex.waiting_count"),
            Self::RexWaitingLabel => Cow::Borrowed("rex.waiting_label"),
            Self::RexWaitingActive => Cow::Borrowed("rex.waiting_active"),
            Self::RexSummary => Cow::Borrowed("rex.summary"),
            Self::LuaState(key) => Cow::Owned(format!("lua:{key}")),
        }
    }

    /// Validate invariants (ensures `LuaState(key)` satisfies key rules even if constructed directly).
    pub fn validate(&self) -> Result<(), String> {
        if let Self::LuaState(key) = self
            && !Self::is_valid_lua_key(key)
        {
            return Err(format!(
                "invalid `lua:<key>` binding key `{key}` (must be 1..={MAX_LUA_BINDING_KEY_LEN} ASCII [a-z0-9._:-])"
            ));
        }
        Ok(())
    }
}

impl fmt::Display for DataBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_cow_str())
    }
}

impl FromStr for DataBinding {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s)
    }
}

impl Serialize for DataBinding {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_cow_str())
    }
}

impl<'de> Deserialize<'de> for DataBinding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_str(&s).map_err(serde::de::Error::custom)
    }
}

/// Composite node kind matching `protocol/schema.cddl` `wire_node` key `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LuaNodeKind {
    Row = 0,
    Col = 1,
    Button = 2,
    Slider = 3,
    Label = 4,
    Image = 5,
    Bar = 6,
    Spacer = 7,
}

impl LuaNodeKind {
    /// Returns `true` if this node kind is a flex container (`Row` or `Col`).
    #[must_use]
    pub const fn is_container(self) -> bool {
        matches!(self, Self::Row | Self::Col)
    }
}

/// Flat pre-order composite node emitted by Lua `deck:define_widget` (`wire_node` keys `0..26`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LuaCompositeNode {
    pub kind: LuaNodeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_idx: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grow: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_value: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_hash16: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_icon: Option<IconSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align_main: Option<FlexAlignMain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align_cross: Option<FlexAlignCross>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_align: Option<TextAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_fit: Option<ImageFit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_x_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_y_px: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub square: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_text: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_pos: Option<IconPos>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<DataBinding>,
}

/// Declarative meta-widget template produced by `deck:define_widget(...)` during script init.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LuaWidgetTemplateDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub col_span: u8,
    pub row_span: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgb: Option<u32>,
    pub nodes: Vec<LuaCompositeNode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_actions: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua_code: Option<String>,
}

/// Immutable Rust userdata representing a validated subtree constructed by `ui.*`.
///
/// Storing `Rc`-shared immutable children with eager `subtree_nodes` / `subtree_height` bounds
/// guarantees that cycles, hostile metatables, and exponential DAG heap amplification are impossible.
#[derive(Debug, Clone)]
pub(crate) struct UiNode {
    inner: Rc<UiNodeInner>,
}

#[derive(Debug)]
struct UiNodeInner {
    node: LuaCompositeNode,
    action: Option<serde_json::Value>,
    children: Vec<Rc<UiNodeInner>>,
    subtree_nodes: usize,
    subtree_height: usize,
}

impl UserData for UiNode {}

impl UiNode {
    /// Flatten this immutable node tree into canonical pre-order `Vec<LuaCompositeNode>` plus
    /// any inline per-node `action` descriptors, checking unique sub-node IDs, total node count
    /// `<= 24`, and depth `<= 6`.
    pub(crate) fn flatten_with_actions(
        &self,
    ) -> Result<(Vec<LuaCompositeNode>, BTreeMap<String, serde_json::Value>), String> {
        if self.inner.subtree_nodes == 0 || self.inner.subtree_nodes > MAX_UI_NODES {
            return Err(format!(
                "composite widget node count ({}) must be in 1..={MAX_UI_NODES}",
                self.inner.subtree_nodes
            ));
        }
        if self.inner.subtree_height > MAX_UI_DEPTH {
            return Err(format!(
                "composite widget depth ({}) exceeds maximum ({MAX_UI_DEPTH})",
                self.inner.subtree_height
            ));
        }

        let mut out = Vec::with_capacity(self.inner.subtree_nodes);
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut actions: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        self.inner
            .flatten_rec(None, 0, &mut out, &mut seen_ids, &mut actions)?;
        Ok((out, actions))
    }
}

impl UiNodeInner {
    fn flatten_rec(
        &self,
        parent_idx: Option<i16>,
        depth: usize,
        out: &mut Vec<LuaCompositeNode>,
        seen_ids: &mut HashSet<String>,
        actions: &mut BTreeMap<String, serde_json::Value>,
    ) -> Result<(), String> {
        if depth > MAX_UI_DEPTH {
            return Err(format!(
                "composite widget depth ({depth}) exceeds maximum ({MAX_UI_DEPTH})"
            ));
        }
        if out.len() >= MAX_UI_NODES {
            return Err(format!(
                "composite widget node count exceeds maximum ({MAX_UI_NODES})"
            ));
        }

        let mut flat = self.node.clone();
        flat.parent_idx = parent_idx;
        if let Some(ref id) = flat.id {
            if !seen_ids.insert(id.clone()) {
                return Err(format!("duplicate composite sub-node id `{id}`"));
            }
            if let Some(ref action) = self.action {
                actions.insert(id.clone(), action.clone());
            }
        } else if self.action.is_some() {
            return Err("ui node with `action` must also specify a non-empty `id`".to_owned());
        }

        let self_idx = i16::try_from(out.len())
            .map_err(|_| "composite widget node index overflow".to_owned())?;
        out.push(flat);

        if !self.children.is_empty() && !self.node.kind.is_container() {
            return Err("only row and col nodes may contain child nodes".to_owned());
        }

        for child in &self.children {
            child.flatten_rec(Some(self_idx), depth + 1, out, seen_ids, actions)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct UiBuilderGate {
    staging: Rc<Cell<bool>>,
    constructed_nodes: Rc<Cell<usize>>,
    heap_bytes: Rc<Cell<usize>>,
}

impl UiBuilderGate {
    fn new(staging: Rc<Cell<bool>>) -> Self {
        Self {
            staging,
            constructed_nodes: Rc::new(Cell::new(0)),
            heap_bytes: Rc::new(Cell::new(0)),
        }
    }

    fn check_and_charge_node(&self) -> mlua::Result<()> {
        if !self.staging.get() {
            return Err(mlua::Error::RuntimeError(
                "ui.* builders can only be called during script initialization".to_owned(),
            ));
        }
        let next = self.constructed_nodes.get().saturating_add(1);
        if next > MAX_UI_NODES_CONSTRUCTED_PER_INIT {
            return Err(mlua::Error::RuntimeError(format!(
                "ui.* node construction budget ({MAX_UI_NODES_CONSTRUCTED_PER_INIT}) exceeded during initialization"
            )));
        }
        self.constructed_nodes.set(next);
        Ok(())
    }

    fn charge_heap_bytes(&self, bytes: usize) -> mlua::Result<()> {
        let next = self.heap_bytes.get().saturating_add(bytes);
        if next > MAX_UI_HEAP_BYTES_PER_INIT {
            return Err(mlua::Error::RuntimeError(format!(
                "ui.* Rust heap budget ({MAX_UI_HEAP_BYTES_PER_INIT} bytes) exceeded during initialization"
            )));
        }
        self.heap_bytes.set(next);
        Ok(())
    }
}

fn estimate_json_heap_bytes(val: &serde_json::Value) -> usize {
    match val {
        serde_json::Value::Null | serde_json::Value::Bool(_) => 8,
        serde_json::Value::Number(_) => 16,
        serde_json::Value::String(s) => 24usize.saturating_add(s.len()),
        serde_json::Value::Array(arr) => arr.iter().fold(24usize, |acc, item| {
            acc.saturating_add(estimate_json_heap_bytes(item))
        }),
        serde_json::Value::Object(map) => map.iter().fold(48usize, |acc, (k, v)| {
            acc.saturating_add(24)
                .saturating_add(k.len())
                .saturating_add(estimate_json_heap_bytes(v))
        }),
    }
}

/// Estimates Rust-heap bytes owned directly by a newly constructed [`UiNode`] (excluding shared
/// `Rc` children, which were already charged when they were constructed).
fn estimate_ui_node_own_heap_bytes(node: &UiNode) -> usize {
    let inner = &node.inner;
    let mut bytes = std::mem::size_of::<UiNodeInner>().saturating_add(
        inner
            .children
            .len()
            .saturating_mul(std::mem::size_of::<Rc<UiNodeInner>>()),
    );
    let n = &inner.node;
    if let Some(ref s) = n.id {
        bytes = bytes.saturating_add(s.len());
    }
    if let Some(ref s) = n.text {
        bytes = bytes.saturating_add(s.len());
    }
    if let Some(ref s) = n.img_hash16 {
        bytes = bytes.saturating_add(s.len());
    }
    if let Some(ref s) = n.active_label {
        bytes = bytes.saturating_add(s.len());
    }
    if let Some(ref icon) = n.icon {
        bytes = bytes.saturating_add(icon.name.len());
    }
    if let Some(ref icon) = n.active_icon {
        bytes = bytes.saturating_add(icon.name.len());
    }
    if let Some(DataBinding::LuaState(ref key)) = n.bind {
        bytes = bytes.saturating_add(key.len());
    }
    if let Some(ref action) = inner.action {
        bytes = bytes.saturating_add(estimate_json_heap_bytes(action));
    }
    bytes
}

/// Installs the read-only `ui` global builder table into `lua`, strictly gated to `staging = true`
/// and capped at [`MAX_UI_NODES_CONSTRUCTED_PER_INIT`] total constructed nodes and
/// [`MAX_UI_HEAP_BYTES_PER_INIT`] cumulative Rust-heap bytes.
pub(crate) fn install_ui_builder_global(lua: &Lua, staging: Rc<Cell<bool>>) -> mlua::Result<()> {
    let methods = lua.create_table()?;
    let gate = UiBuilderGate::new(staging);

    for (name, kind) in [("row", LuaNodeKind::Row), ("col", LuaNodeKind::Col)] {
        let g = gate.clone();
        methods.set(
            name,
            lua.create_function(move |_, (first, second): (Option<Value>, Option<Value>)| {
                g.check_and_charge_node()?;
                let node = build_container_node(kind, first, second)?;
                g.charge_heap_bytes(estimate_ui_node_own_heap_bytes(&node))?;
                Ok(node)
            })?,
        )?;
    }

    for (name, kind) in [
        ("button", LuaNodeKind::Button),
        ("slider", LuaNodeKind::Slider),
        ("label", LuaNodeKind::Label),
        ("image", LuaNodeKind::Image),
        ("bar", LuaNodeKind::Bar),
        ("spacer", LuaNodeKind::Spacer),
    ] {
        let g = gate.clone();
        methods.set(
            name,
            lua.create_function(move |_, opts: Option<Value>| {
                g.check_and_charge_node()?;
                let node = build_leaf_node(kind, opts)?;
                g.charge_heap_bytes(estimate_ui_node_own_heap_bytes(&node))?;
                Ok(node)
            })?,
        )?;
    }

    // Wrap `methods` inside a read-only proxy table with a protected metatable so scripts cannot
    // overwrite `ui.row` or tamper with `getmetatable(ui)`.
    let make_readonly: Function = lua
        .load(
            r#"
            return function(backing)
                local proxy = {}
                setmetatable(proxy, {
                    __index = backing,
                    __newindex = function()
                        error("ui global table is read-only", 2)
                    end,
                    __metatable = "protected",
                })
                return proxy
            end
            "#,
        )
        .set_mode(ChunkMode::Text)
        .eval()?;

    let readonly_ui: Table = make_readonly.call(methods)?;
    lua.globals().set("ui", readonly_ui)?;
    Ok(())
}

/// Validated metadata fields extracted from `deck:define_widget(id, meta_opts, fn)`.
pub(crate) struct ParsedWidgetMeta {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) col_span: u8,
    pub(crate) row_span: u8,
    pub(crate) bg_rgb: Option<u32>,
    pub(crate) fg_rgb: Option<u32>,
    pub(crate) default_actions: BTreeMap<String, serde_json::Value>,
}

/// Validates and extracts widget metadata options passed to `deck:define_widget(id, [opts,] fn)`.
pub(crate) fn parse_widget_meta_opts(
    id: &str,
    opts_tbl: Option<&Table>,
) -> Result<ParsedWidgetMeta, String> {
    validate_template_id(id)?;

    let mut name = id.to_owned();
    let mut description = String::new();
    let mut col_span: u8 = 1;
    let mut row_span: u8 = 1;
    let mut bg_rgb: Option<u32> = None;
    let mut fg_rgb: Option<u32> = None;
    let mut default_actions = BTreeMap::new();

    if let Some(tbl) = opts_tbl {
        reject_metatable(tbl, "define_widget options")?;

        if let Some(n) = raw_opt_string(tbl, "name", MAX_LABEL_LEN)? {
            if n.trim().is_empty() {
                return Err("define_widget `name` cannot be empty".to_owned());
            }
            if n.chars().any(char::is_control) {
                return Err("define_widget `name` cannot contain control characters".to_owned());
            }
            name = n;
        }
        if let Some(d) = raw_opt_string(tbl, "description", MAX_TEMPLATE_DESC_LEN)? {
            description = d;
        }
        if let Some(cs) = raw_opt_u8(tbl, "col_span", 1, MAX_TEMPLATE_COL_SPAN)? {
            col_span = cs;
        } else if let Some(cs) = raw_opt_u8(tbl, "default_col_span", 1, MAX_TEMPLATE_COL_SPAN)? {
            col_span = cs;
        }
        if let Some(rs) = raw_opt_u8(tbl, "row_span", 1, MAX_TEMPLATE_ROW_SPAN)? {
            row_span = rs;
        } else if let Some(rs) = raw_opt_u8(tbl, "default_row_span", 1, MAX_TEMPLATE_ROW_SPAN)? {
            row_span = rs;
        }
        bg_rgb = raw_opt_rgb(tbl, "bg_rgb")?;
        fg_rgb = raw_opt_rgb(tbl, "fg_rgb")?;
        default_actions = parse_lua_default_actions_map(tbl)?;
    }

    Ok(ParsedWidgetMeta {
        name,
        description,
        col_span,
        row_span,
        bg_rgb,
        fg_rgb,
        default_actions,
    })
}

fn validate_template_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_WIDGET_ID_LEN {
        return Err(format!(
            "widget template id length must be 1..={MAX_WIDGET_ID_LEN}"
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "widget template id `{id}` must contain only ASCII letters, digits, `_`, or `-`"
        ));
    }
    Ok(())
}

fn build_leaf_node(kind: LuaNodeKind, opts: Option<Value>) -> mlua::Result<UiNode> {
    let (node, action) = match opts {
        None | Some(Value::Nil) => (default_node(kind), None),
        Some(Value::Table(tbl)) => {
            parse_node_opts(kind, &tbl).map_err(mlua::Error::RuntimeError)?
        }
        Some(other) => {
            return Err(mlua::Error::RuntimeError(format!(
                "ui leaf constructor expects an options table or nil, got {}",
                other.type_name()
            )));
        }
    };

    Ok(UiNode {
        inner: Rc::new(UiNodeInner {
            node,
            action,
            children: Vec::new(),
            subtree_nodes: 1,
            subtree_height: 0,
        }),
    })
}

fn build_container_node(
    kind: LuaNodeKind,
    first: Option<Value>,
    second: Option<Value>,
) -> mlua::Result<UiNode> {
    let (opts_tbl, children_tbl) = match (first, second) {
        (None | Some(Value::Nil), None | Some(Value::Nil)) => (None, None),
        (Some(Value::Table(a)), None | Some(Value::Nil)) => {
            // Allow `ui.row({ child1, child2 })` shorthand when table is a pure sequence of UiNodes.
            reject_metatable(&a, "ui container argument").map_err(mlua::Error::RuntimeError)?;
            if is_children_array(&a) {
                (None, Some(a))
            } else {
                (Some(a), None)
            }
        }
        (None | Some(Value::Nil), Some(Value::Table(b))) => (None, Some(b)),
        (Some(Value::Table(a)), Some(Value::Table(b))) => (Some(a), Some(b)),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "ui.row/ui.col expects ([opts_table], [children_table])".to_owned(),
            ));
        }
    };

    let (node, action) = match opts_tbl {
        Some(ref tbl) => parse_node_opts(kind, tbl).map_err(mlua::Error::RuntimeError)?,
        None => (default_node(kind), None),
    };

    let mut children: Vec<Rc<UiNodeInner>> = Vec::new();
    let mut total_nodes: usize = 1;
    let mut max_child_height: usize = 0;

    if let Some(ref ctbl) = children_tbl {
        reject_metatable(ctbl, "ui children list").map_err(mlua::Error::RuntimeError)?;
        let len = ctbl.raw_len();
        if len > MAX_UI_NODES {
            return Err(mlua::Error::RuntimeError(format!(
                "ui container child count ({len}) exceeds maximum ({MAX_UI_NODES})"
            )));
        }
        for idx in 1..=len {
            let val: Value = ctbl.raw_get(idx)?;
            let Value::UserData(ud) = val else {
                return Err(mlua::Error::RuntimeError(format!(
                    "ui container child #{idx} must be a ui.* node, got {}",
                    val.type_name()
                )));
            };
            let child = ud.borrow::<UiNode>().map_err(|_| {
                mlua::Error::RuntimeError(format!(
                    "ui container child #{idx} is not a valid ui.* node"
                ))
            })?;
            total_nodes = total_nodes.saturating_add(child.inner.subtree_nodes);
            if total_nodes > MAX_UI_NODES {
                return Err(mlua::Error::RuntimeError(format!(
                    "composite widget exceeds maximum node count ({MAX_UI_NODES})"
                )));
            }
            let next_height = child.inner.subtree_height.saturating_add(1);
            if next_height > MAX_UI_DEPTH {
                return Err(mlua::Error::RuntimeError(format!(
                    "composite widget exceeds maximum nesting depth ({MAX_UI_DEPTH})"
                )));
            }
            if next_height > max_child_height {
                max_child_height = next_height;
            }
            children.push(Rc::clone(&child.inner));
        }
    }

    Ok(UiNode {
        inner: Rc::new(UiNodeInner {
            node,
            action,
            children,
            subtree_nodes: total_nodes,
            subtree_height: max_child_height,
        }),
    })
}

fn is_children_array(tbl: &Table) -> bool {
    let len = tbl.raw_len();
    if len == 0 {
        return false;
    }
    matches!(tbl.raw_get::<Value>(1), Ok(Value::UserData(ud)) if ud.is::<UiNode>())
}

fn default_node(kind: LuaNodeKind) -> LuaCompositeNode {
    LuaCompositeNode {
        kind,
        parent_idx: None,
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
        align_main: None,
        align_cross: None,
        text_align: None,
        image_fit: None,
        radius_px: None,
        border_px: None,
        border_rgb: None,
        pad_x_px: None,
        pad_y_px: None,
        square: None,
        scroll_text: None,
        max_lines: None,
        icon_pos: None,
        bind: None,
    }
}

fn reject_metatable(tbl: &Table, label: &str) -> Result<(), String> {
    if tbl.metatable().is_some() {
        return Err(format!("{label} table cannot have a metatable"));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn parse_node_opts(
    kind: LuaNodeKind,
    tbl: &Table,
) -> Result<(LuaCompositeNode, Option<serde_json::Value>), String> {
    reject_metatable(tbl, "ui node options")?;

    let id = match raw_opt_string(tbl, "id", MAX_WIDGET_ID_LEN)? {
        Some(s) if s.is_empty() => {
            return Err("ui node `id` cannot be empty".to_owned());
        }
        other => other,
    };
    let text = raw_opt_string(tbl, "text", MAX_LABEL_LEN)?;
    let bg_rgb = raw_opt_rgb(tbl, "bg_rgb")?;
    let fg_rgb = raw_opt_rgb(tbl, "fg_rgb")?;
    let grow = raw_opt_u8(tbl, "grow", 0, MAX_UI_GROW)?;
    let w_px = raw_opt_u16(tbl, "w_px", 0, MAX_UI_W_PX)?;
    let h_px = raw_opt_u16(tbl, "h_px", 0, MAX_UI_H_PX)?;
    let gap_px = raw_opt_u16(tbl, "gap_px", 0, MAX_UI_GAP_PX)?;
    let pad_px = raw_opt_u16(tbl, "pad_px", 0, MAX_UI_PAD_PX)?;

    let font_size = raw_opt_u8(tbl, "font_size", 0, 32)?;
    if let Some(fs) = font_size
        && !matches!(fs, 0 | 14 | 16 | 20 | 24 | 32)
    {
        return Err(format!(
            "ui node `font_size` ({fs}) must be one of 0, 14, 16, 20, 24, 32"
        ));
    }

    let vertical = raw_opt_bool(tbl, "vertical")?;
    let value = raw_opt_i32(tbl, "value")?;
    let min_value = raw_opt_i32(tbl, "min_value")?;
    let max_value = raw_opt_i32(tbl, "max_value")?;
    if let (Some(min_v), Some(max_v)) = (min_value, max_value)
        && min_v > max_v
    {
        return Err("ui node `min_value` cannot exceed `max_value`".to_owned());
    }

    let img_hash16 = match raw_opt_string(tbl, "img_hash16", 32)? {
        Some(hex_s) => {
            if hex_s.len() != 32 || !hex_s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("ui node `img_hash16` must be 32 valid hex characters".to_owned());
            }
            Some(hex_s.to_ascii_lowercase())
        }
        None => None,
    };

    let icon_val = tbl
        .raw_get::<Value>("icon")
        .map_err(|e| format!("failed to read `icon`: {e}"))?;
    let icon = parse_lua_icon_value(&icon_val, "icon")?;

    let active_icon_val = tbl
        .raw_get::<Value>("active_icon")
        .map_err(|e| format!("failed to read `active_icon`: {e}"))?;
    let active_icon = parse_lua_icon_value(&active_icon_val, "active_icon")?;

    let active_label = raw_opt_string(tbl, "active_label", MAX_LABEL_LEN)?;
    if let Some(ref lbl) = active_label
        && lbl.chars().any(char::is_control)
    {
        return Err("ui node `active_label` cannot contain control characters".to_owned());
    }
    let active_background = match raw_opt_rgb(tbl, "active_bg_rgb")? {
        Some(c) => Some(c),
        None => raw_opt_rgb(tbl, "active_bg")?,
    };
    let active_foreground = match raw_opt_rgb(tbl, "active_fg_rgb")? {
        Some(c) => Some(c),
        None => raw_opt_rgb(tbl, "active_fg")?,
    };

    let align_main = match raw_opt_string(tbl, "align_main", 32)? {
        Some(s) => Some(FlexAlignMain::parse_str(&s)?),
        None => None,
    };
    let align_cross = match raw_opt_string(tbl, "align_cross", 32)? {
        Some(s) => Some(FlexAlignCross::parse_str(&s)?),
        None => None,
    };
    let text_align = match raw_opt_string(tbl, "text_align", 32)? {
        Some(s) => Some(TextAlign::parse_str(&s)?),
        None => None,
    };
    let image_fit = match raw_opt_string(tbl, "image_fit", 32)? {
        Some(s) => Some(ImageFit::parse_str(&s)?),
        None => None,
    };
    let radius_px = raw_opt_u8(tbl, "radius_px", 0, MAX_UI_RADIUS_PX)?;
    let border_px = raw_opt_u8(tbl, "border_px", 0, MAX_UI_BORDER_PX)?;
    let border_rgb = raw_opt_rgb(tbl, "border_rgb")?;
    let pad_horiz_px = raw_opt_u8(tbl, "pad_x_px", 0, MAX_UI_PAD_X_PX)?;
    let pad_vert_px = raw_opt_u8(tbl, "pad_y_px", 0, MAX_UI_PAD_Y_PX)?;
    let square = raw_opt_bool(tbl, "square")?;
    let scroll_text = raw_opt_bool(tbl, "scroll_text")?;
    let max_lines = raw_opt_u8(tbl, "max_lines", 1, MAX_UI_LINES)?;
    let icon_pos = match raw_opt_string(tbl, "icon_pos", 16)? {
        Some(s) => Some(IconPos::parse_str(&s)?),
        None => None,
    };
    let bind = match raw_opt_string(tbl, "bind", MAX_LUA_BINDING_KEY_LEN + 8)? {
        Some(s) => Some(DataBinding::parse_str(&s)?),
        None => None,
    };

    let action_val = tbl
        .raw_get::<Value>("action")
        .map_err(|e| format!("failed to read `action`: {e}"))?;
    let action = match action_val {
        Value::Nil => None,
        Value::Table(act_tbl) => {
            if !matches!(kind, LuaNodeKind::Button | LuaNodeKind::Slider) {
                return Err("ui node `action` is only valid on button and slider nodes".to_owned());
            }
            if id.is_none() {
                return Err("ui node with `action` must also specify a non-empty `id`".to_owned());
            }
            let mut budget = MAX_ACTION_JSON_NODES;
            Some(lua_table_to_json(&act_tbl, 0, &mut budget)?)
        }
        other => {
            return Err(format!(
                "ui node `action` must be a table, got {}",
                other.type_name()
            ));
        }
    };

    Ok((
        LuaCompositeNode {
            kind,
            parent_idx: None,
            id,
            text,
            bg_rgb,
            fg_rgb,
            grow,
            w_px,
            h_px,
            gap_px,
            pad_px,
            font_size,
            vertical,
            value,
            min_value,
            max_value,
            img_hash16,
            icon,
            active_icon,
            active_label,
            active_bg_rgb: active_background,
            active_fg_rgb: active_foreground,
            align_main,
            align_cross,
            text_align,
            image_fit,
            radius_px,
            border_px,
            border_rgb,
            pad_x_px: pad_horiz_px,
            pad_y_px: pad_vert_px,
            square,
            scroll_text,
            max_lines,
            icon_pos,
            bind,
        },
        action,
    ))
}

const MAX_ACTION_JSON_DEPTH: usize = 8;
const MAX_ACTION_JSON_NODES: usize = 128;

fn parse_lua_default_actions_map(
    tbl: &Table,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let raw = tbl
        .raw_get::<Value>("default_actions")
        .map_err(|e| format!("failed to read `default_actions`: {e}"))?;
    let Value::Table(map_tbl) = raw else {
        if matches!(raw, Value::Nil) {
            return Ok(BTreeMap::new());
        }
        return Err(format!(
            "define_widget `default_actions` must be a table, got {}",
            raw.type_name()
        ));
    };
    reject_metatable(&map_tbl, "define_widget default_actions")?;

    let mut out = BTreeMap::new();
    for pair in map_tbl.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|e| format!("failed iterating `default_actions`: {e}"))?;
        if out.len() >= MAX_UI_NODES {
            return Err(format!(
                "define_widget `default_actions` count exceeds maximum ({MAX_UI_NODES})"
            ));
        }
        let Value::String(ks) = k else {
            return Err("define_widget `default_actions` keys must be strings".to_owned());
        };
        let k_bytes = ks.as_bytes();
        if k_bytes.is_empty() || k_bytes.len() > MAX_WIDGET_ID_LEN || k_bytes.contains(&0) {
            return Err("define_widget `default_actions` key invalid or out of bounds".to_owned());
        }
        let key_str = std::str::from_utf8(&k_bytes)
            .map_err(|_| "define_widget `default_actions` key must be valid UTF-8".to_owned())?
            .to_owned();
        let Value::Table(act_tbl) = v else {
            return Err(format!(
                "define_widget `default_actions.{key_str}` must be a table, got {}",
                v.type_name()
            ));
        };
        let mut budget = MAX_ACTION_JSON_NODES;
        let json_val = lua_table_to_json(&act_tbl, 0, &mut budget)?;
        out.insert(key_str, json_val);
    }
    Ok(out)
}

fn lua_value_to_json(
    val: &Value,
    depth: usize,
    budget: &mut usize,
) -> Result<serde_json::Value, String> {
    if *budget == 0 {
        return Err("action table exceeds maximum value budget".to_owned());
    }
    *budget -= 1;
    match val {
        Value::Nil => Ok(serde_json::Value::Null),
        Value::Boolean(b) => Ok(serde_json::Value::Bool(*b)),
        Value::Integer(i) => Ok(serde_json::Value::Number((*i).into())),
        Value::Number(n) => {
            if !n.is_finite() {
                return Err("action table cannot contain non-finite numbers".to_owned());
            }
            serde_json::Number::from_f64(*n)
                .map(serde_json::Value::Number)
                .ok_or_else(|| "invalid float in action table".to_owned())
        }
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.len() > 1024 {
                return Err("action string exceeds 1024 bytes".to_owned());
            }
            if bytes.contains(&0) {
                return Err("action string cannot contain NUL bytes".to_owned());
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| "action string must be valid UTF-8".to_owned())?;
            Ok(serde_json::Value::String(text.to_owned()))
        }
        Value::Table(tbl) => lua_table_to_json(tbl, depth + 1, budget),
        other => Err(format!(
            "unsupported Lua value type `{}` inside action table",
            other.type_name()
        )),
    }
}

fn lua_table_to_json(
    tbl: &Table,
    depth: usize,
    budget: &mut usize,
) -> Result<serde_json::Value, String> {
    if depth > MAX_ACTION_JSON_DEPTH {
        return Err("action table exceeds maximum nesting depth".to_owned());
    }
    reject_metatable(tbl, "action")?;

    let mut is_seq = true;
    let mut seq_items: Vec<(usize, Value)> = Vec::new();
    let mut map_items: Vec<(String, Value)> = Vec::new();

    for pair in tbl.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|e| format!("failed reading action table: {e}"))?;
        if seq_items.len() + map_items.len() >= 64 {
            return Err("action table exceeds 64 entries".to_owned());
        }
        match k {
            Value::Integer(i) if i >= 1 && is_seq => {
                if let Ok(idx) = usize::try_from(i) {
                    seq_items.push((idx, v));
                } else {
                    is_seq = false;
                }
            }
            Value::String(ks) => {
                is_seq = false;
                let bytes = ks.as_bytes();
                if bytes.is_empty() || bytes.len() > 128 || bytes.contains(&0) {
                    return Err("invalid key in action table".to_owned());
                }
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| "action key must be valid UTF-8".to_owned())?;
                map_items.push((text.to_owned(), v));
            }
            _ => {
                return Err("action table keys must be strings or sequential integers".to_owned());
            }
        }
    }

    if is_seq && !seq_items.is_empty() {
        seq_items.sort_by_key(|(idx, _)| *idx);
        let contiguous = seq_items
            .iter()
            .enumerate()
            .all(|(pos, (idx, _))| *idx == pos + 1);
        if contiguous {
            let mut arr = Vec::with_capacity(seq_items.len());
            for (_, v) in seq_items {
                arr.push(lua_value_to_json(&v, depth, budget)?);
            }
            return Ok(serde_json::Value::Array(arr));
        }
        return Err("action array keys must be contiguous 1..N".to_owned());
    }

    if !seq_items.is_empty() {
        return Err("action table cannot mix integer and string keys".to_owned());
    }

    if seq_items.is_empty() && map_items.is_empty() {
        return Ok(serde_json::Value::Array(Vec::new()));
    }

    let mut obj = serde_json::Map::with_capacity(map_items.len());
    for (k, v) in map_items {
        obj.insert(k, lua_value_to_json(&v, depth, budget)?);
    }
    Ok(serde_json::Value::Object(obj))
}

fn parse_lua_icon_value(val: &Value, field: &str) -> Result<Option<IconSpec>, String> {
    match val {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.contains(&0) {
                return Err(format!("`{field}` cannot contain embedded NUL bytes"));
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("`{field}` must be valid UTF-8"))?;
            let norm = normalize_icon_name(text).ok_or_else(|| {
                format!(
                    "`{field}` name `{text}` must be a valid Lucide icon name (1..=64 ASCII [a-z0-9-])"
                )
            })?;
            Ok(Some(IconSpec::new(norm)))
        }
        Value::Table(tbl) => {
            reject_metatable(tbl, &format!("ui node {field}"))?;
            let Some(raw_name) = raw_opt_string(tbl, "name", 128)? else {
                return Err(format!("`{field}` table must specify a `name` string"));
            };
            let norm = normalize_icon_name(&raw_name).ok_or_else(|| {
                format!(
                    "`{field}.name` `{raw_name}` must be a valid Lucide icon name (1..=64 ASCII [a-z0-9-])"
                )
            })?;

            let color_rgb = match raw_opt_rgb(tbl, "color_rgb")? {
                Some(c) => Some(c),
                None => raw_opt_rgb(tbl, "color")?,
            };
            let size_px = match raw_opt_u16(tbl, "size_px", MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX)? {
                Some(sz) => Some(sz),
                None => raw_opt_u16(tbl, "size", MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX)?,
            };
            let stroke_width_x10 = match raw_opt_u8(
                tbl,
                "stroke_width_x10",
                MIN_STROKE_WIDTH_X10,
                MAX_STROKE_WIDTH_X10,
            )? {
                Some(sw) => Some(sw),
                None => raw_opt_stroke_width_float(tbl, "stroke_width")?,
            };

            Ok(Some(IconSpec {
                name: norm.to_owned(),
                color_rgb,
                size_px,
                stroke_width_x10,
            }))
        }
        other => Err(format!(
            "`{field}` must be a string or table, got {}",
            other.type_name()
        )),
    }
}

fn raw_opt_stroke_width_float(tbl: &Table, key: &str) -> Result<Option<u8>, String> {
    let raw = tbl
        .raw_get::<Value>(key)
        .map_err(|e| format!("failed to read `{key}`: {e}"))?;
    match raw {
        Value::Nil => Ok(None),
        Value::Integer(i) => {
            let scaled = i
                .checked_mul(10)
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| format!("`{key}` ({i}) must be in 1.0..=3.0"))?;
            if !(MIN_STROKE_WIDTH_X10..=MAX_STROKE_WIDTH_X10).contains(&scaled) {
                return Err(format!("`{key}` ({i}) must be in 1.0..=3.0"));
            }
            Ok(Some(scaled))
        }
        Value::Number(f) => {
            if !f.is_finite() || !(1.0..=3.0).contains(&f) {
                return Err(format!(
                    "`{key}` ({f}) must be a finite number in 1.0..=3.0"
                ));
            }
            let scaled = (f * 10.0).round() as u8;
            Ok(Some(
                scaled.clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10),
            ))
        }
        other => Err(format!(
            "`{key}` must be a number in 1.0..=3.0, got {}",
            other.type_name()
        )),
    }
}

/// Validates and canonicalizes an optional `"icon"` field in a `ctx:ui():patch(...)` JSON object.
///
/// Accepts either string shorthand (`"play"` / `"lucide:play"`) or a table object supporting both
/// Lua-friendly (`color`, `size`, `stroke_width`) and canonical (`color_rgb`, `size_px`,
/// `stroke_width_x10`) keys.
pub(crate) fn normalize_patch_icon_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let Some(raw) = obj.get("icon") else {
        return Ok(());
    };
    if raw.is_null() {
        return Ok(());
    }

    let spec = parse_json_icon_value(raw)?;
    let canonical = serde_json::to_value(&spec)
        .map_err(|e| format!("failed to serialize normalized icon spec: {e}"))?;
    obj.insert("icon".to_owned(), canonical);
    Ok(())
}

fn parse_json_icon_value(val: &serde_json::Value) -> Result<IconSpec, String> {
    match val {
        serde_json::Value::String(s) => {
            let norm = normalize_icon_name(s).ok_or_else(|| {
                format!(
                    "`icon` name `{s}` must be a valid Lucide icon name (1..=64 ASCII [a-z0-9-])"
                )
            })?;
            Ok(IconSpec::new(norm))
        }
        serde_json::Value::Object(map) => {
            let raw_name = map
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "`icon` object must specify a `name` string".to_owned())?;
            let norm = normalize_icon_name(raw_name).ok_or_else(|| {
                format!(
                    "`icon.name` `{raw_name}` must be a valid Lucide icon name (1..=64 ASCII [a-z0-9-])"
                )
            })?;

            let color_rgb =
                parse_json_opt_rgb(map, "color_rgb")?.or(parse_json_opt_rgb(map, "color")?);
            let size_px =
                parse_json_opt_u16(map, "size_px", MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX)?.or(
                    parse_json_opt_u16(map, "size", MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX)?,
                );
            let stroke_width_x10 = match parse_json_opt_u8(
                map,
                "stroke_width_x10",
                MIN_STROKE_WIDTH_X10,
                MAX_STROKE_WIDTH_X10,
            )? {
                Some(sw) => Some(sw),
                None => parse_json_opt_stroke_width(map, "stroke_width")?,
            };

            Ok(IconSpec {
                name: norm.to_owned(),
                color_rgb,
                size_px,
                stroke_width_x10,
            })
        }
        _ => Err("`icon` must be a string or object".to_owned()),
    }
}

fn parse_json_opt_rgb(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<u32>, String> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| format!("`icon.{key}` must be an RGB integer"))?;
            if raw > u64::from(MAX_UI_RGB) {
                return Err(format!("`icon.{key}` ({raw:#x}) exceeds 0x00FFFFFF"));
            }
            Ok(Some(raw as u32))
        }
    }
}

fn parse_json_opt_u16(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    min: u16,
    max: u16,
) -> Result<Option<u16>, String> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| format!("`icon.{key}` must be an integer in {min}..={max}"))?;
            if !(min..=max).contains(&raw) {
                return Err(format!("`icon.{key}` ({raw}) must be in {min}..={max}"));
            }
            Ok(Some(raw))
        }
    }
}

fn parse_json_opt_u8(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    min: u8,
    max: u8,
) -> Result<Option<u8>, String> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| format!("`icon.{key}` must be an integer in {min}..={max}"))?;
            if !(min..=max).contains(&raw) {
                return Err(format!("`icon.{key}` ({raw}) must be in {min}..={max}"));
            }
            Ok(Some(raw))
        }
    }
}

fn parse_json_opt_stroke_width(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<u8>, String> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let f = v
                .as_f64()
                .ok_or_else(|| format!("`icon.{key}` must be a number in 1.0..=3.0"))?;
            if !f.is_finite() || !(1.0..=3.0).contains(&f) {
                return Err(format!("`icon.{key}` ({f}) must be in 1.0..=3.0"));
            }
            let scaled = (f * 10.0).round() as u8;
            Ok(Some(
                scaled.clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10),
            ))
        }
    }
}

fn raw_opt_string(tbl: &Table, key: &str, max_bytes: usize) -> Result<Option<String>, String> {
    match tbl
        .raw_get::<Value>(key)
        .map_err(|e| format!("failed to read `{key}`: {e}"))?
    {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.len() > max_bytes {
                return Err(format!(
                    "`{key}` length ({}) exceeds maximum ({max_bytes} bytes)",
                    bytes.len()
                ));
            }
            if bytes.contains(&0) {
                return Err(format!("`{key}` cannot contain embedded NUL bytes"));
            }
            let text =
                std::str::from_utf8(&bytes).map_err(|_| format!("`{key}` must be valid UTF-8"))?;
            Ok(Some(text.to_owned()))
        }
        other => Err(format!(
            "`{key}` must be a string, got {}",
            other.type_name()
        )),
    }
}

fn raw_opt_int(tbl: &Table, key: &str) -> Result<Option<i64>, String> {
    match tbl
        .raw_get::<Value>(key)
        .map_err(|e| format!("failed to read `{key}`: {e}"))?
    {
        Value::Nil => Ok(None),
        Value::Integer(i) => Ok(Some(i)),
        other => Err(format!(
            "`{key}` must be an integer, got {}",
            other.type_name()
        )),
    }
}

fn raw_opt_u8(tbl: &Table, key: &str, min: u8, max: u8) -> Result<Option<u8>, String> {
    let Some(i) = raw_opt_int(tbl, key)? else {
        return Ok(None);
    };
    let v = u8::try_from(i)
        .map_err(|_| format!("`{key}` ({i}) is outside valid range {min}..={max}"))?;
    if v < min || v > max {
        return Err(format!(
            "`{key}` ({v}) is outside valid range {min}..={max}"
        ));
    }
    Ok(Some(v))
}

fn raw_opt_u16(tbl: &Table, key: &str, min: u16, max: u16) -> Result<Option<u16>, String> {
    let Some(i) = raw_opt_int(tbl, key)? else {
        return Ok(None);
    };
    let v = u16::try_from(i)
        .map_err(|_| format!("`{key}` ({i}) is outside valid range {min}..={max}"))?;
    if v < min || v > max {
        return Err(format!(
            "`{key}` ({v}) is outside valid range {min}..={max}"
        ));
    }
    Ok(Some(v))
}

fn raw_opt_i32(tbl: &Table, key: &str) -> Result<Option<i32>, String> {
    let Some(i) = raw_opt_int(tbl, key)? else {
        return Ok(None);
    };
    let v = i32::try_from(i).map_err(|_| format!("`{key}` ({i}) is outside int32 range"))?;
    Ok(Some(v))
}

fn raw_opt_rgb(tbl: &Table, key: &str) -> Result<Option<u32>, String> {
    let Some(i) = raw_opt_int(tbl, key)? else {
        return Ok(None);
    };
    let v = u32::try_from(i).map_err(|_| format!("`{key}` must be in 0..=0x00FFFFFF"))?;
    if v > MAX_UI_RGB {
        return Err(format!("`{key}` ({v:#x}) exceeds 0x00FFFFFF"));
    }
    Ok(Some(v))
}

fn raw_opt_bool(tbl: &Table, key: &str) -> Result<Option<bool>, String> {
    match tbl
        .raw_get::<Value>(key)
        .map_err(|e| format!("failed to read `{key}`: {e}"))?
    {
        Value::Nil => Ok(None),
        Value::Boolean(b) => Ok(Some(b)),
        other => Err(format!(
            "`{key}` must be a boolean, got {}",
            other.type_name()
        )),
    }
}
