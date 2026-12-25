//! Meta-Widget Studio model, flat pre-order composite tree operations, preset catalog,
//! and native GPUI flexbox renderer shared between Deck Console and Meta-Widget Studio.

use std::collections::{BTreeMap, HashSet};

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Div, FontWeight, MouseButton, Point, ScrollHandle, Window, div, px,
    relative, rgb, rgba,
};
use thiserror::Error;

use crate::hub_client::{
    CompositeNode, CompositeNodeKind, IconSpec, MAX_COMPOSITE_DEPTH, MAX_COMPOSITE_NODES_PER_TAB,
    MAX_NODE_GAP_PX, MAX_NODE_GROW, MAX_NODE_H_PX, MAX_NODE_PAD_PX, MAX_NODE_W_PX,
    MAX_NODES_PER_COMPOSITE, MAX_RGB_COLOR, MAX_WIDGET_ID_LEN, MetaWidgetSource,
    MetaWidgetTemplate, SceneDocument, TabDef, WidgetDef, WidgetKind,
};
use crate::icons::{HubIconAssetSource, render_lucide_icon};

/// Protected built-in meta-widget template IDs (matching `crates/cyd-hub/src/meta_widgets.rs`).
pub const BUILTIN_TEMPLATE_IDS: [&str; 3] = ["media_player", "sys_monitor", "volume_strip"];

/// Maximum widgets allowed on a single tab (`protocol/schema.cddl`).
const MAX_WIDGETS_PER_TAB: usize = 24;

/// Expanded cell-span selector presets (`(col_span, row_span)`), including `2×3` media cards.
pub const SPAN_PRESETS: [(u8, u8); 10] = [
    (1, 1),
    (1, 2),
    (1, 3),
    (2, 1),
    (2, 2),
    (2, 3),
    (3, 1),
    (3, 2),
    (3, 3),
    (4, 2),
];

/// Floating drag-and-drop preview ghost rendered natively by GPUI during drag gestures.
pub struct DragGhost {
    pub badge: String,
    pub title: String,
    pub accent_rgb: u32,
}

impl Render for DragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgba(0x0e15_22ee))
            .border_1()
            .border_color(rgb(self.accent_rgb & MAX_RGB_COLOR))
            .flex()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(rgb(0x0a_10_1a))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(self.accent_rgb & MAX_RGB_COLOR))
                    .child(self.badge.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xee_f2_f7))
                    .whitespace_nowrap()
                    .child(self.title.clone()),
            )
    }
}

/// Typed drag payload for dragging a widget tile onto another cell on the Deck Canvas.
#[derive(Debug, Clone)]
pub struct DeckWidgetDrag {
    pub widget_id: String,
    pub label: String,
    pub col_span: u8,
    pub row_span: u8,
}

/// Typed drag payload for dragging a Meta-Widget template from the sidebar onto a Deck Canvas cell.
#[derive(Debug, Clone)]
pub struct TemplateToDeckDrag {
    pub template_id: String,
    pub name: String,
    pub col_span: u8,
    pub row_span: u8,
}

/// Typed drag payload for dragging a primitive from the Studio Palette onto the Tree or Canvas.
#[derive(Debug, Clone, Copy)]
pub struct PaletteKindDrag {
    pub kind: CompositeNodeKind,
}

/// Typed drag payload for reordering/reparenting an existing node inside the Studio Tree or Canvas.
#[derive(Debug, Clone)]
pub struct StudioNodeDrag {
    pub node_idx: usize,
    pub label: String,
    pub kind: CompositeNodeKind,
}

/// Drop insertion semantics for Studio tree & canvas drag-and-drop.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeDropMode {
    /// Drop inside a container node (`Row`/`Col`) as its last child (falls back to sibling `After` if leaf).
    Into,
    /// Insert immediately before `target_idx` under `target_idx`'s parent container.
    Before,
    /// Insert immediately after `target_idx` under `target_idx`'s parent container.
    After,
}

/// Supported font size presets matching `crates/cyd-hub/src/scene.rs`.
pub const FONT_SIZE_PRESETS: [u8; 5] = [14, 16, 20, 24, 32];

/// Quick flex-grow weight presets (`0..=4`).
pub const GROW_PRESETS: [u8; 5] = [0, 1, 2, 3, 4];

/// Quick `gap_px` / `pad_px` presets.
pub const SPACING_PRESETS: [u16; 6] = [0, 4, 6, 8, 10, 12];

/// Quick explicit pixel dimension presets (`None` = auto).
pub const SIZE_PX_PRESETS: [Option<u16>; 6] =
    [None, Some(8), Some(10), Some(36), Some(44), Some(96)];

/// Curated dark-studio background RGB swatches.
pub const STUDIO_BG_SWATCHES: [(&str, u32); 8] = [
    ("Void", 0x000F_172A),
    ("Slate", 0x001E_293B),
    ("Cobalt", 0x0025_63EB),
    ("Cyan", 0x0008_91B2),
    ("Emerald", 0x0005_9669),
    ("Amber", 0x00B4_5309),
    ("Crimson", 0x0099_1B1B),
    ("Violet", 0x007C_3AED),
];

/// Curated dark-studio foreground RGB swatches.
pub const STUDIO_FG_SWATCHES: [(&str, u32); 6] = [
    ("Snow", 0x00F8_FAFC),
    ("Muted", 0x0094_A3B8),
    ("Sky", 0x0038_BDF8),
    ("Green", 0x0022_C55E),
    ("Amber", 0x00F5_9E0B),
    ("Purple", 0x00A8_55F7),
];

/// Curated template name & slug presets for quick Studio naming.
pub const TEMPLATE_NAME_PRESETS: [(&str, &str); 5] = [
    ("Custom Deck Card", "custom_deck_card"),
    ("Audio Strip", "audio_strip"),
    ("Media Bar", "media_bar"),
    ("System HUD", "system_hud"),
    ("Macro Pad", "macro_pad"),
];

/// Curated quick Hub action bindings matching `crates/cyd-hub/src/scene.rs::ButtonAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionPreset {
    VolumeStepUp,
    VolumeStepDown,
    VolumeSliderMaster,
    VolumeMuteToggle,
    MediaPrev,
    MediaPlayPause,
    MediaNext,
    CycleTarget,
    ReleaseAll,
    Clear,
}

impl ActionPreset {
    /// All action presets in inspector display order.
    pub const ALL: [Self; 10] = [
        Self::VolumeStepUp,
        Self::VolumeStepDown,
        Self::VolumeSliderMaster,
        Self::VolumeMuteToggle,
        Self::MediaPrev,
        Self::MediaPlayPause,
        Self::MediaNext,
        Self::CycleTarget,
        Self::ReleaseAll,
        Self::Clear,
    ];

    /// Short pill label shown in the Studio Primitive Inspector.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::VolumeStepUp => "Vol +50",
            Self::VolumeStepDown => "Vol -50",
            Self::VolumeSliderMaster => "Vol Slider",
            Self::VolumeMuteToggle => "Mute Toggle",
            Self::MediaPrev => "Media Prev",
            Self::MediaPlayPause => "Play/Pause",
            Self::MediaNext => "Media Next",
            Self::CycleTarget => "Cycle Target",
            Self::ReleaseAll => "Release All",
            Self::Clear => "Clear",
        }
    }

    /// JSON payload matching `cyd-hub`'s `ButtonAction` serde format verbatim (`None` for `Clear`).
    #[must_use]
    pub fn to_action_json(self) -> Option<serde_json::Value> {
        match self {
            Self::VolumeStepUp => Some(serde_json::json!({
                "action": "agent",
                "type": "volume_step",
                "data": { "target": "master", "delta": 50 }
            })),
            Self::VolumeStepDown => Some(serde_json::json!({
                "action": "agent",
                "type": "volume_step",
                "data": { "target": "master", "delta": -50 }
            })),
            Self::VolumeSliderMaster => Some(serde_json::json!({
                "action": "volume_slider",
                "target": "master"
            })),
            Self::VolumeMuteToggle => Some(serde_json::json!({
                "action": "agent",
                "type": "media",
                "data": "mute_toggle"
            })),
            Self::MediaPrev => Some(serde_json::json!({
                "action": "agent",
                "type": "media",
                "data": "previous"
            })),
            Self::MediaPlayPause => Some(serde_json::json!({
                "action": "agent",
                "type": "media",
                "data": "play_pause"
            })),
            Self::MediaNext => Some(serde_json::json!({
                "action": "agent",
                "type": "media",
                "data": "next"
            })),
            Self::CycleTarget => Some(serde_json::json!({
                "action": "cycle_target"
            })),
            Self::ReleaseAll => Some(serde_json::json!({
                "action": "agent",
                "type": "release_all"
            })),
            Self::Clear => None,
        }
    }
}

/// Label + optional ID quick templates tailored to each [`CompositeNodeKind`].
#[must_use]
pub fn label_id_presets_for_kind(
    kind: CompositeNodeKind,
) -> &'static [(&'static str, &'static str)] {
    match kind {
        CompositeNodeKind::Button => &[
            ("Play / Pause", "btn_play_pause"),
            ("<<", "btn_prev"),
            (">>", "btn_next"),
            ("MUTE", "btn_mute"),
            ("+", "btn_vol_up"),
            ("-", "btn_vol_down"),
            ("Target", "btn_cycle_target"),
            ("Release", "btn_release_all"),
        ],
        CompositeNodeKind::Label => &[
            ("MASTER", "vol_title"),
            ("50%", "vol_pct"),
            ("CPU", "lbl_cpu"),
            ("RAM", "lbl_ram"),
            ("00:00", "clock_time"),
            ("Now Playing", "media_title"),
            ("Artist", "media_artist"),
        ],
        CompositeNodeKind::Slider => &[
            ("Master", "slider_master"),
            ("App Vol", "slider_app"),
            ("Aux", "slider_aux"),
        ],
        CompositeNodeKind::Bar => &[
            ("CPU", "bar_cpu"),
            ("RAM", "bar_ram"),
            ("Progress", "media_prog"),
        ],
        CompositeNodeKind::Image => &[("Album Art", "media_art"), ("Icon", "node_icon")],
        CompositeNodeKind::Row | CompositeNodeKind::Col | CompositeNodeKind::Spacer => &[],
    }
}

/// Explicit error type for Studio tree editing and deck instantiation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StudioTreeError {
    #[error("maximum composite node limit ({MAX_NODES_PER_COMPOSITE}) reached")]
    MaxNodesReached,
    #[error("maximum composite nesting depth ({MAX_COMPOSITE_DEPTH}) exceeded")]
    MaxDepthExceeded,
    #[error("root node must be a Row or Col container to accept child nodes")]
    RootNotContainer,
    #[error("cannot delete the root container node")]
    CannotDeleteRoot,
    #[error("cannot move or reparent the root container node")]
    CannotMoveRoot,
    #[error("cannot drop a container into itself or one of its own descendants")]
    CycleDetected,
    #[error("selected node index is out of bounds")]
    InvalidNodeIndex,
    #[error("active tab not found in scene")]
    ActiveTabNotFound,
    #[error("active tab has reached the {MAX_WIDGETS_PER_TAB}-widget limit")]
    TabWidgetLimitExceeded,
    #[error("active tab exceeds the {MAX_COMPOSITE_NODES_PER_TAB} total composite node budget")]
    TabCompositeNodeLimitExceeded,
    #[error("no open {col_span}×{row_span} grid slot available on active tab")]
    NoOpenGridSlot { col_span: u8, row_span: u8 },
    #[error("slot ({col},{row}) cannot fit {col_span}×{row_span} without overlap or clipping")]
    TargetSlotOccupied {
        col: u8,
        row: u8,
        col_span: u8,
        row_span: u8,
    },
}

/// Interactive state for the Meta-Widget Studio view.
pub struct StudioState {
    pub library: Vec<MetaWidgetTemplate>,
    pub selected_template_id: Option<String>,
    pub draft: MetaWidgetTemplate,
    pub selected_node_idx: usize,
    pub dirty: bool,
    pub initialized_from_hub: bool,
    pub next_custom_seq: usize,
    pub palette_scroll: ScrollHandle,
    pub library_scroll: ScrollHandle,
    pub node_tree_scroll: ScrollHandle,
    pub inspector_scroll: ScrollHandle,
    pub lua_scroll: ScrollHandle,
}

impl Default for StudioState {
    fn default() -> Self {
        Self::new()
    }
}

impl StudioState {
    /// Construct a fresh [`StudioState`] seeded with an editable starter custom template.
    #[must_use]
    pub fn new() -> Self {
        let mut seq = 1usize;
        let starter = new_custom_template(&[], &mut seq);
        Self {
            library: Vec::new(),
            selected_template_id: None,
            draft: starter,
            selected_node_idx: 0,
            dirty: false,
            initialized_from_hub: false,
            next_custom_seq: seq,
            palette_scroll: ScrollHandle::new(),
            library_scroll: ScrollHandle::new(),
            node_tree_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
            lua_scroll: ScrollHandle::new(),
        }
    }

    /// Update the Studio library from `GET /api/v1/meta-widgets`.
    pub fn sync_library(&mut self, templates: Vec<MetaWidgetTemplate>) {
        self.library = templates;
        if !self.initialized_from_hub && !self.dirty {
            if let Some(first) = self.library.first().cloned() {
                self.selected_template_id = Some(first.id.clone());
                self.draft = first;
                self.selected_node_idx = 0;
                self.initialized_from_hub = true;
            }
        } else if !self.dirty
            && let Some(ref sel_id) = self.selected_template_id
            && let Some(updated) = self.library.iter().find(|t| &t.id == sel_id).cloned()
        {
            self.draft = updated;
            self.clamp_selected_node();
        }
    }

    /// Select a template from the library into the active Studio draft.
    pub fn select_library_template(&mut self, id: &str) -> bool {
        let Some(found) = self.library.iter().find(|t| t.id == id).cloned() else {
            return false;
        };
        self.selected_template_id = Some(found.id.clone());
        self.draft = found;
        self.selected_node_idx = 0;
        self.dirty = false;
        self.initialized_from_hub = true;
        true
    }

    /// Start a brand-new custom user template.
    pub fn create_new_custom(&mut self) {
        let existing: Vec<String> = self.library.iter().map(|t| t.id.clone()).collect();
        let tpl = new_custom_template(&existing, &mut self.next_custom_seq);
        self.selected_template_id = None;
        self.draft = tpl;
        self.selected_node_idx = 0;
        self.dirty = true;
        self.initialized_from_hub = true;
    }

    /// Clone the current draft (or first built-in) into an editable User template.
    pub fn clone_current_as_user(&mut self) -> String {
        let existing: Vec<String> = self.library.iter().map(|t| t.id.clone()).collect();
        let cloned = clone_template_as_user(&self.draft, &existing, &mut self.next_custom_seq);
        let new_id = cloned.id.clone();
        self.selected_template_id = None;
        self.draft = cloned;
        self.clamp_selected_node();
        self.dirty = true;
        self.initialized_from_hub = true;
        new_id
    }

    /// Ensure the active draft is mutable (not a protected Built-in or Lua template).
    /// Returns `Some(new_id)` if the draft was automatically forked into a User copy.
    pub fn ensure_editable_user_draft(&mut self) -> Option<String> {
        if self.draft.source == MetaWidgetSource::User && !is_builtin_id(&self.draft.id) {
            return None;
        }
        Some(self.clone_current_as_user())
    }

    /// Returns `true` if the currently selected library template is a user template that can be deleted.
    #[must_use]
    pub fn can_delete_selected(&self) -> bool {
        let Some(ref sel_id) = self.selected_template_id else {
            return false;
        };
        self.library
            .iter()
            .any(|t| &t.id == sel_id && t.source == MetaWidgetSource::User && !is_builtin_id(&t.id))
    }

    /// Clamp `selected_node_idx` within valid bounds.
    pub fn clamp_selected_node(&mut self) {
        if self.draft.nodes.is_empty() {
            self.selected_node_idx = 0;
        } else if self.selected_node_idx >= self.draft.nodes.len() {
            self.selected_node_idx = self.draft.nodes.len() - 1;
        }
    }
}

/// Returns `true` if `id` is one of `cyd-hub`'s immutable built-in template identifiers.
#[must_use]
pub fn is_builtin_id(id: &str) -> bool {
    BUILTIN_TEMPLATE_IDS.contains(&id)
}

/// Build a fresh starter editable custom meta-widget template with a unique ID.
#[must_use]
pub fn new_custom_template(existing_ids: &[String], seq: &mut usize) -> MetaWidgetTemplate {
    let id = allocate_unique_template_id("custom_widget", existing_ids, seq);
    let nodes = vec![
        CompositeNode {
            gap_px: Some(8),
            pad_px: Some(10),
            ..CompositeNode::new(CompositeNodeKind::Col, None)
        },
        CompositeNode {
            id: Some("lbl_header".to_owned()),
            text: Some("Custom Deck".to_owned()),
            font_size: Some(20),
            fg_rgb: Some(0x00F8_FAFC),
            ..CompositeNode::new(CompositeNodeKind::Label, Some(0))
        },
        CompositeNode {
            gap_px: Some(6),
            grow: Some(1),
            ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
        },
        CompositeNode {
            id: Some("btn_a".to_owned()),
            text: Some("Action A".to_owned()),
            grow: Some(1),
            bg_rgb: Some(0x0025_63EB),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(16),
            ..CompositeNode::new(CompositeNodeKind::Button, Some(2))
        },
        CompositeNode {
            id: Some("btn_b".to_owned()),
            text: Some("Action B".to_owned()),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(16),
            ..CompositeNode::new(CompositeNodeKind::Button, Some(2))
        },
    ];

    MetaWidgetTemplate {
        id,
        name: "Custom Deck Card".to_owned(),
        description: "Editable composite flexbox meta-widget".to_owned(),
        default_col_span: 2,
        default_row_span: 1,
        bg_rgb: Some(0x000F_172A),
        fg_rgb: Some(0x00F8_FAFC),
        nodes,
        default_actions: BTreeMap::new(),
        source: MetaWidgetSource::User,
        lua_code: None,
    }
}

/// Clone any template into a fresh editable [`MetaWidgetSource::User`] template with a unique ID.
#[must_use]
pub fn clone_template_as_user(
    source: &MetaWidgetTemplate,
    existing_ids: &[String],
    seq: &mut usize,
) -> MetaWidgetTemplate {
    let base_slug = sanitize_slug(if source.id.is_empty() {
        "custom_widget"
    } else {
        source.id.as_str()
    });
    let base = format!("{base_slug}_copy");
    let id = allocate_unique_template_id(&base, existing_ids, seq);
    let mut cloned = source.clone();
    cloned.id = id;
    cloned.name = if source.name.ends_with(" Copy") {
        source.name.clone()
    } else {
        format!("{} Copy", source.name)
    };
    cloned.source = MetaWidgetSource::User;
    cloned.lua_code = None;
    cloned
}

/// Allocate a valid unique template ID (`<= 64` ASCII bytes, never colliding with built-ins or `existing_ids`).
#[must_use]
pub fn allocate_unique_template_id(base: &str, existing_ids: &[String], seq: &mut usize) -> String {
    let slug = sanitize_slug(base);
    let taken: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
    for _ in 0..10_000 {
        let candidate = if *seq <= 1 && !is_builtin_id(&slug) && !taken.contains(slug.as_str()) {
            *seq = seq.saturating_add(1);
            slug.clone()
        } else {
            let suffix = format!("_{}", *seq);
            *seq = seq.saturating_add(1);
            let max_prefix = MAX_WIDGET_ID_LEN.saturating_sub(suffix.len());
            let prefix: String = slug.chars().take(max_prefix).collect();
            format!("{prefix}{suffix}")
        };
        if !is_builtin_id(&candidate) && !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    format!("custom_{}", *seq)
}

fn sanitize_slug(raw: &str) -> String {
    let cleaned: String = raw
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                (b as char).to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "custom_widget".to_owned()
    } else {
        cleaned
    }
}

// --- Pure Flat Pre-Order Composite Tree Operations ---

/// Build child index lists for every node in a flat pre-order composite tree.
#[must_use]
pub fn compute_children_map(nodes: &[CompositeNode]) -> Vec<Vec<usize>> {
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate().skip(1) {
        if let Some(p) = node.parent_idx
            && p >= 0
            && let Ok(pu) = usize::try_from(p)
            && pu < idx
        {
            children[pu].push(idx);
        }
    }
    children
}

/// Compute nesting depth (`0` for root) for every node safely.
#[must_use]
pub fn compute_node_depths(nodes: &[CompositeNode]) -> Vec<usize> {
    let mut depths = vec![0usize; nodes.len()];
    for (idx, node) in nodes.iter().enumerate().skip(1) {
        if let Some(p) = node.parent_idx
            && p >= 0
            && let Ok(pu) = usize::try_from(p)
            && pu < idx
        {
            depths[idx] = depths[pu].saturating_add(1);
        }
    }
    depths
}

/// Flatten a node slice + ordered `children` adjacency lists back into strict canonical pre-order,
/// re-indexing every `parent_idx` accurately and returning `(new_nodes, old_to_new_index_map)`.
#[must_use]
pub fn rebuild_preorder(
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
) -> (Vec<CompositeNode>, Vec<Option<usize>>) {
    fn visit(
        old_idx: usize,
        new_parent: Option<i16>,
        nodes: &[CompositeNode],
        children: &[Vec<usize>],
        out: &mut Vec<CompositeNode>,
        old_to_new: &mut [Option<usize>],
    ) {
        if old_idx >= nodes.len() || old_to_new[old_idx].is_some() {
            return;
        }
        let new_idx = out.len();
        let mut cloned = nodes[old_idx].clone();
        cloned.parent_idx = new_parent;
        out.push(cloned);
        old_to_new[old_idx] = Some(new_idx);

        let child_parent = i16::try_from(new_idx).ok();
        for &child_old in &children[old_idx] {
            visit(child_old, child_parent, nodes, children, out, old_to_new);
        }
    }

    let mut out: Vec<CompositeNode> = Vec::with_capacity(nodes.len());
    let mut old_to_new: Vec<Option<usize>> = vec![None; nodes.len()];
    if nodes.is_empty() {
        return (out, old_to_new);
    }

    visit(0, None, nodes, children, &mut out, &mut old_to_new);
    (out, old_to_new)
}

/// Generate a unique sub-node ID not present in `nodes` (e.g. `btn_1`, `slider_2`).
#[must_use]
pub fn next_unique_node_id(nodes: &[CompositeNode], prefix: &str) -> String {
    let existing: HashSet<&str> = nodes.iter().filter_map(|n| n.id.as_deref()).collect();
    for n in 1..=999usize {
        let candidate = format!("{prefix}_{n}");
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
    format!("{prefix}_x")
}

/// Ensure node `idx` has a non-empty unique `id` (returning it), assigning one if absent.
pub fn ensure_node_id(nodes: &mut [CompositeNode], idx: usize) -> Option<String> {
    if idx >= nodes.len() {
        return None;
    }
    if let Some(ref existing) = nodes[idx].id
        && !existing.is_empty()
    {
        return Some(existing.clone());
    }
    let prefix = match nodes[idx].kind {
        CompositeNodeKind::Row => "row",
        CompositeNodeKind::Col => "col",
        CompositeNodeKind::Button => "btn",
        CompositeNodeKind::Slider => "slider",
        CompositeNodeKind::Label => "lbl",
        CompositeNodeKind::Image => "img",
        CompositeNodeKind::Bar => "bar",
        CompositeNodeKind::Spacer => "spacer",
    };
    let generated = next_unique_node_id(nodes, prefix);
    nodes[idx].id = Some(generated.clone());
    Some(generated)
}

/// Insert a new primitive of `kind` into the currently selected container (or its parent container
/// if a leaf is selected, falling back to root `0`). Preserves strict pre-order, max node limit
/// (`24`), and max depth (`4`). Returns the new index of the inserted node.
pub fn insert_node(
    nodes: &mut Vec<CompositeNode>,
    selected_idx: usize,
    kind: CompositeNodeKind,
) -> Result<usize, StudioTreeError> {
    if nodes.len() >= MAX_NODES_PER_COMPOSITE {
        return Err(StudioTreeError::MaxNodesReached);
    }

    if nodes.is_empty() {
        let root_kind = if kind.is_container() {
            kind
        } else {
            CompositeNodeKind::Col
        };
        let mut root = CompositeNode::new(root_kind, None);
        root.gap_px = Some(8);
        root.pad_px = Some(10);
        nodes.push(root);
        if kind.is_container() {
            return Ok(0);
        }
    }

    let parent_idx = resolve_insert_parent(nodes, selected_idx)?;
    let depths = compute_node_depths(nodes);
    if depths[parent_idx] + 1 > MAX_COMPOSITE_DEPTH {
        return Err(StudioTreeError::MaxDepthExceeded);
    }

    let new_node = default_node_for_kind(nodes, kind, i16::try_from(parent_idx).ok());
    let mut children = compute_children_map(nodes);
    let temp_idx = nodes.len();
    nodes.push(new_node);
    children.push(Vec::new());
    children[parent_idx].push(temp_idx);

    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(old_to_new[temp_idx].unwrap_or(nodes.len().saturating_sub(1)))
}

fn resolve_insert_parent(
    nodes: &[CompositeNode],
    selected_idx: usize,
) -> Result<usize, StudioTreeError> {
    if selected_idx < nodes.len() {
        if nodes[selected_idx].kind.is_container() {
            return Ok(selected_idx);
        }
        if let Some(p) = nodes[selected_idx].parent_idx
            && p >= 0
            && let Ok(pu) = usize::try_from(p)
            && pu < nodes.len()
            && nodes[pu].kind.is_container()
        {
            return Ok(pu);
        }
    }
    if nodes.first().is_some_and(|n| n.kind.is_container()) {
        Ok(0)
    } else {
        Err(StudioTreeError::RootNotContainer)
    }
}

fn default_node_for_kind(
    existing_nodes: &[CompositeNode],
    kind: CompositeNodeKind,
    parent_idx: Option<i16>,
) -> CompositeNode {
    let mut node = CompositeNode::new(kind, parent_idx);
    match kind {
        CompositeNodeKind::Row | CompositeNodeKind::Col => {
            node.gap_px = Some(6);
            node.grow = Some(1);
        }
        CompositeNodeKind::Button => {
            node.id = Some(next_unique_node_id(existing_nodes, "btn"));
            node.text = Some("Action".to_owned());
            node.grow = Some(1);
            node.bg_rgb = Some(0x001E_293B);
            node.fg_rgb = Some(0x00F8_FAFC);
            node.font_size = Some(16);
        }
        CompositeNodeKind::Slider => {
            node.id = Some(next_unique_node_id(existing_nodes, "slider"));
            node.grow = Some(1);
            node.bg_rgb = Some(0x001E_293B);
            node.fg_rgb = Some(0x0038_BDF8);
            node.value = Some(500);
            node.min_value = Some(0);
            node.max_value = Some(1000);
        }
        CompositeNodeKind::Label => {
            node.id = Some(next_unique_node_id(existing_nodes, "lbl"));
            node.text = Some("Label".to_owned());
            node.font_size = Some(16);
            node.fg_rgb = Some(0x00F8_FAFC);
        }
        CompositeNodeKind::Image => {
            node.id = Some(next_unique_node_id(existing_nodes, "img"));
            node.w_px = Some(64);
            node.h_px = Some(64);
            node.bg_rgb = Some(0x001E_293B);
        }
        CompositeNodeKind::Bar => {
            node.id = Some(next_unique_node_id(existing_nodes, "bar"));
            node.h_px = Some(10);
            node.bg_rgb = Some(0x001E_293B);
            node.fg_rgb = Some(0x0038_BDF8);
            node.value = Some(500);
            node.min_value = Some(0);
            node.max_value = Some(1000);
        }
        CompositeNodeKind::Spacer => {
            node.grow = Some(1);
        }
    }
    node
}

/// Move node `idx` (along with its entire subtree if it is a container) up or down among its
/// siblings, re-indexing every `parent_idx` in canonical pre-order.
/// Returns `Some(new_idx)` if the move occurred, or `None` if already at the boundary or root.
pub fn move_node_sibling(
    nodes: &mut Vec<CompositeNode>,
    idx: usize,
    move_down: bool,
) -> Option<usize> {
    if idx == 0 || idx >= nodes.len() {
        return None;
    }
    let parent_idx = nodes[idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < idx)?;

    let mut children = compute_children_map(nodes);
    let siblings = &mut children[parent_idx];
    let pos = siblings.iter().position(|&c| c == idx)?;

    if move_down {
        if pos + 1 >= siblings.len() {
            return None;
        }
        siblings.swap(pos, pos + 1);
    } else {
        if pos == 0 {
            return None;
        }
        siblings.swap(pos - 1, pos);
    }

    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    old_to_new[idx]
}

/// Delete node `idx` and its entire descendant subtree, cleanly re-indexing every remaining
/// `parent_idx` and removing any `default_actions` referencing deleted sub-node IDs.
/// Returns a valid replacement selected node index.
pub fn delete_node_subtree(
    nodes: &mut Vec<CompositeNode>,
    actions: &mut BTreeMap<String, serde_json::Value>,
    idx: usize,
) -> Result<usize, StudioTreeError> {
    if idx >= nodes.len() {
        return Err(StudioTreeError::InvalidNodeIndex);
    }
    if idx == 0 {
        return Err(StudioTreeError::CannotDeleteRoot);
    }

    let parent_idx = nodes[idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < idx)
        .unwrap_or(0);

    let mut children = compute_children_map(nodes);
    let mut removed = HashSet::new();
    collect_subtree(idx, &children, &mut removed);

    for &rem_idx in &removed {
        if let Some(ref nid) = nodes[rem_idx].id {
            actions.remove(nid);
        }
    }

    children[parent_idx].retain(|&c| c != idx);

    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(old_to_new[parent_idx].unwrap_or(0))
}

/// Returns `true` if `candidate` equals `ancestor` or descends from `ancestor` in `nodes`.
#[must_use]
pub fn is_descendant(nodes: &[CompositeNode], ancestor: usize, candidate: usize) -> bool {
    if ancestor >= nodes.len() || candidate >= nodes.len() {
        return false;
    }
    let mut cur = candidate;
    let mut steps = 0usize;
    while steps <= nodes.len() {
        if cur == ancestor {
            return true;
        }
        let Some(p) = nodes[cur].parent_idx else {
            return false;
        };
        let Ok(pu) = usize::try_from(p) else {
            return false;
        };
        if pu >= cur || pu >= nodes.len() {
            return false;
        }
        cur = pu;
        steps += 1;
    }
    false
}

/// Maximum relative depth of the subtree rooted at `root_idx` (`0` for a leaf node).
#[must_use]
pub fn subtree_max_rel_depth(nodes: &[CompositeNode], root_idx: usize) -> usize {
    fn max_depth(idx: usize, children: &[Vec<usize>]) -> usize {
        children[idx]
            .iter()
            .map(|&c| 1 + max_depth(c, children))
            .max()
            .unwrap_or(0)
    }
    if root_idx >= nodes.len() {
        return 0;
    }
    let children = compute_children_map(nodes);
    max_depth(root_idx, &children)
}

/// Drag-reorder or drag-reparent node `src_idx` (and its entire subtree) relative to `target_idx`.
///
/// Enforces:
/// - Root (`0`) cannot be dragged.
/// - Cycle prevention: cannot drop a node onto itself or any of its own descendants.
/// - Strict depth bound: `dest_parent_depth + 1 + subtree_max_rel_depth(src_idx) <= MAX_COMPOSITE_DEPTH (4)`.
/// - Canonical pre-order re-indexing of all `parent_idx` references.
pub fn reparent_or_reorder_node(
    nodes: &mut Vec<CompositeNode>,
    src_idx: usize,
    target_idx: usize,
    mode: TreeDropMode,
) -> Result<usize, StudioTreeError> {
    if src_idx >= nodes.len() || target_idx >= nodes.len() {
        return Err(StudioTreeError::InvalidNodeIndex);
    }
    if src_idx == 0 {
        return Err(StudioTreeError::CannotMoveRoot);
    }
    if is_descendant(nodes, src_idx, target_idx) {
        return Err(StudioTreeError::CycleDetected);
    }

    let (dest_parent, insert_pos_hint) = resolve_drop_destination(nodes, target_idx, mode)?;
    if is_descendant(nodes, src_idx, dest_parent) {
        return Err(StudioTreeError::CycleDetected);
    }

    let depths = compute_node_depths(nodes);
    let sub_depth = subtree_max_rel_depth(nodes, src_idx);
    if depths[dest_parent] + 1 + sub_depth > MAX_COMPOSITE_DEPTH {
        return Err(StudioTreeError::MaxDepthExceeded);
    }

    let old_parent = nodes[src_idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < src_idx)
        .unwrap_or(0);

    let mut children = compute_children_map(nodes);
    children[old_parent].retain(|&c| c != src_idx);

    let dest_children = &mut children[dest_parent];
    match insert_pos_hint {
        DropPositionHint::Append => dest_children.push(src_idx),
        DropPositionHint::Before(anchor) => {
            if let Some(pos) = dest_children.iter().position(|&c| c == anchor) {
                dest_children.insert(pos, src_idx);
            } else {
                dest_children.push(src_idx);
            }
        }
        DropPositionHint::After(anchor) => {
            if let Some(pos) = dest_children.iter().position(|&c| c == anchor) {
                dest_children.insert(pos + 1, src_idx);
            } else {
                dest_children.push(src_idx);
            }
        }
    }

    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(old_to_new[src_idx].unwrap_or(0))
}

/// Insert a brand-new primitive of `kind` at `target_idx` using `mode` (used when dragging from
/// the Studio Palette directly onto a Node Tree row or Studio Canvas node).
pub fn insert_node_at(
    nodes: &mut Vec<CompositeNode>,
    target_idx: usize,
    kind: CompositeNodeKind,
    mode: TreeDropMode,
) -> Result<usize, StudioTreeError> {
    if nodes.len() >= MAX_NODES_PER_COMPOSITE {
        return Err(StudioTreeError::MaxNodesReached);
    }
    if nodes.is_empty() {
        return insert_node(nodes, 0, kind);
    }
    let clamped_target = target_idx.min(nodes.len() - 1);
    let (dest_parent, insert_pos_hint) = resolve_drop_destination(nodes, clamped_target, mode)?;
    let depths = compute_node_depths(nodes);
    if depths[dest_parent] + 1 > MAX_COMPOSITE_DEPTH {
        return Err(StudioTreeError::MaxDepthExceeded);
    }

    let new_node = default_node_for_kind(nodes, kind, i16::try_from(dest_parent).ok());
    let mut children = compute_children_map(nodes);
    let temp_idx = nodes.len();
    nodes.push(new_node);
    children.push(Vec::new());

    let dest_children = &mut children[dest_parent];
    match insert_pos_hint {
        DropPositionHint::Append => dest_children.push(temp_idx),
        DropPositionHint::Before(anchor) => {
            if let Some(pos) = dest_children.iter().position(|&c| c == anchor) {
                dest_children.insert(pos, temp_idx);
            } else {
                dest_children.push(temp_idx);
            }
        }
        DropPositionHint::After(anchor) => {
            if let Some(pos) = dest_children.iter().position(|&c| c == anchor) {
                dest_children.insert(pos + 1, temp_idx);
            } else {
                dest_children.push(temp_idx);
            }
        }
    }

    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(old_to_new[temp_idx].unwrap_or(nodes.len().saturating_sub(1)))
}

#[derive(Debug, Clone, Copy)]
enum DropPositionHint {
    Append,
    Before(usize),
    After(usize),
}

fn resolve_drop_destination(
    nodes: &[CompositeNode],
    target_idx: usize,
    mode: TreeDropMode,
) -> Result<(usize, DropPositionHint), StudioTreeError> {
    if target_idx == 0 {
        if nodes.first().is_some_and(|n| n.kind.is_container()) {
            return Ok((0, DropPositionHint::Append));
        }
        return Err(StudioTreeError::RootNotContainer);
    }

    let target_parent = nodes[target_idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < target_idx && nodes[p].kind.is_container())
        .unwrap_or(0);

    match mode {
        TreeDropMode::Into => {
            if nodes[target_idx].kind.is_container() {
                Ok((target_idx, DropPositionHint::Append))
            } else {
                Ok((target_parent, DropPositionHint::After(target_idx)))
            }
        }
        TreeDropMode::Before => Ok((target_parent, DropPositionHint::Before(target_idx))),
        TreeDropMode::After => Ok((target_parent, DropPositionHint::After(target_idx))),
    }
}

fn collect_subtree(idx: usize, children: &[Vec<usize>], out: &mut HashSet<usize>) {
    if !out.insert(idx) {
        return;
    }
    if let Some(kids) = children.get(idx) {
        for &c in kids {
            collect_subtree(c, children, out);
        }
    }
}

/// Step a `Slider` or `Bar` node's value by `delta_pct` percent using overflow-safe `i64`/`i128` math.
pub fn step_node_value(node: &mut CompositeNode, delta_pct: i32) -> bool {
    if !matches!(
        node.kind,
        CompositeNodeKind::Slider | CompositeNodeKind::Bar
    ) || delta_pct == 0
    {
        return false;
    }
    let min_i32 = node.min_value.unwrap_or(0);
    let max_i32 = node.max_value.unwrap_or(1000);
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
    let current = i64::from(node.value.unwrap_or(min_i32)).clamp(min_v, max_v);
    let next = current.saturating_add(step).clamp(min_v, max_v);
    if next == current && node.value == Some(next as i32) {
        return false;
    }
    node.value = Some(next as i32);
    true
}

/// Compute normalized `0.0..=1.0` fill ratio for a composite `Slider` or `Bar` node safely.
#[must_use]
pub fn compute_node_value_ratio(node: &CompositeNode) -> f32 {
    let min_i32 = node.min_value.unwrap_or(0);
    let max_i32 = node.max_value.unwrap_or(1000);
    let min_v = i64::from(min_i32);
    let max_v = i64::from(max_i32);
    let span = max_v - min_v;
    if span <= 0 {
        return 0.0;
    }
    let val = i64::from(node.value.unwrap_or(min_i32)).clamp(min_v, max_v);
    (((val - min_v) as f64) / (span as f64)).clamp(0.0, 1.0) as f32
}

/// Clamp node spacing / grow / dimension fields cleanly within `cyd-hub` bounds.
pub fn set_node_grow(node: &mut CompositeNode, grow: Option<u8>) {
    node.grow = grow.map(|g| g.min(MAX_NODE_GROW));
}

/// Clamp `gap_px` within `0..=64`.
pub fn set_node_gap(node: &mut CompositeNode, gap: Option<u16>) {
    node.gap_px = gap.map(|g| g.min(MAX_NODE_GAP_PX));
}

/// Clamp `pad_px` within `0..=64`.
pub fn set_node_pad(node: &mut CompositeNode, pad: Option<u16>) {
    node.pad_px = pad.map(|p| p.min(MAX_NODE_PAD_PX));
}

/// Clamp `w_px` within `0..=1024`.
pub fn set_node_w_px(node: &mut CompositeNode, w: Option<u16>) {
    node.w_px = w.map(|v| v.min(MAX_NODE_W_PX));
}

/// Clamp `h_px` within `0..=600`.
pub fn set_node_h_px(node: &mut CompositeNode, h: Option<u16>) {
    node.h_px = h.map(|v| v.min(MAX_NODE_H_PX));
}

/// Step `w_px` by `delta` (`0..=1024`; stepping to `0` clears back to `None` / auto).
pub fn step_node_w_px(node: &mut CompositeNode, delta: i16) {
    let cur = i32::from(node.w_px.unwrap_or(0));
    let next = (cur + i32::from(delta)).clamp(0, i32::from(MAX_NODE_W_PX)) as u16;
    node.w_px = if next == 0 { None } else { Some(next) };
}

/// Step `h_px` by `delta` (`0..=600`; stepping to `0` clears back to `None` / auto).
pub fn step_node_h_px(node: &mut CompositeNode, delta: i16) {
    let cur = i32::from(node.h_px.unwrap_or(0));
    let next = (cur + i32::from(delta)).clamp(0, i32::from(MAX_NODE_H_PX)) as u16;
    node.h_px = if next == 0 { None } else { Some(next) };
}

/// Step `gap_px` by `delta` (`0..=64`).
pub fn step_node_gap_px(node: &mut CompositeNode, delta: i16) {
    let cur = i32::from(node.gap_px.unwrap_or(0));
    let next = (cur + i32::from(delta)).clamp(0, i32::from(MAX_NODE_GAP_PX)) as u16;
    node.gap_px = Some(next);
}

/// Step `pad_px` by `delta` (`0..=64`).
pub fn step_node_pad_px(node: &mut CompositeNode, delta: i16) {
    let cur = i32::from(node.pad_px.unwrap_or(0));
    let next = (cur + i32::from(delta)).clamp(0, i32::from(MAX_NODE_PAD_PX)) as u16;
    node.pad_px = Some(next);
}

/// Check if a rectangle `(col, row, col_span, row_span)` fits inside `tab` without overlapping
/// any widget other than `ignore_widget_id`.
#[must_use]
pub fn is_grid_rect_open(
    tab: &TabDef,
    ignore_widget_id: Option<&str>,
    col: u8,
    row: u8,
    col_span: u8,
    row_span: u8,
) -> bool {
    let cols = usize::from(tab.cols.max(1));
    let rows = usize::from(tab.rows.max(1));
    let c0 = usize::from(col);
    let r0 = usize::from(row);
    let cs = usize::from(col_span.max(1));
    let rs = usize::from(row_span.max(1));
    if c0 + cs > cols || r0 + rs > rows {
        return false;
    }
    let c1 = c0 + cs;
    let r1 = r0 + rs;
    for w in &tab.widgets {
        if ignore_widget_id == Some(w.id.as_str()) {
            continue;
        }
        let wc0 = usize::from(w.col);
        let wr0 = usize::from(w.row);
        let wc1 = wc0 + usize::from(w.col_span.max(1));
        let wr1 = wr0 + usize::from(w.row_span.max(1));
        if c0 < wc1 && c1 > wc0 && r0 < wr1 && r1 > wr0 {
            return false;
        }
    }
    true
}

/// Instantiate a [`MetaWidgetTemplate`] onto the active tab of `scene`:
/// - Finds the first open non-overlapping `(col, row)` cell slot for `(default_col_span, default_row_span)`.
/// - Enforces tab widget limit (`24`) and tab total composite node limit (`96`).
/// - Guarantees unique top-level widget ID AND unique composite sub-node IDs across the entire scene,
///   remapping `default_actions` seamlessly into `scene.actions`!
/// - Returns the newly created top-level `widget_id`.
pub fn instantiate_meta_widget_into_scene(
    scene: &mut SceneDocument,
    tab_id: &str,
    tpl: &MetaWidgetTemplate,
) -> Result<String, StudioTreeError> {
    instantiate_meta_widget_impl(scene, tab_id, tpl, None)
}

/// Instantiate a [`MetaWidgetTemplate`] at an explicit `(col, row)` cell on `tab_id` (used when
/// dragging a Meta-Widget from the sidebar directly onto a Deck Canvas cell).
pub fn instantiate_meta_widget_at(
    scene: &mut SceneDocument,
    tab_id: &str,
    tpl: &MetaWidgetTemplate,
    col: u8,
    row: u8,
) -> Result<String, StudioTreeError> {
    instantiate_meta_widget_impl(scene, tab_id, tpl, Some((col, row)))
}

fn instantiate_meta_widget_impl(
    scene: &mut SceneDocument,
    tab_id: &str,
    tpl: &MetaWidgetTemplate,
    explicit_slot: Option<(u8, u8)>,
) -> Result<String, StudioTreeError> {
    let tab_pos = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or(StudioTreeError::ActiveTabNotFound)?;

    let (cols, rows, widget_count, existing_comp_nodes) = {
        let tab = &scene.tabs[tab_pos];
        let comp_nodes: usize = tab.widgets.iter().map(|w| w.nodes.len()).sum();
        (tab.cols, tab.rows, tab.widgets.len(), comp_nodes)
    };

    if widget_count >= MAX_WIDGETS_PER_TAB {
        return Err(StudioTreeError::TabWidgetLimitExceeded);
    }
    if existing_comp_nodes.saturating_add(tpl.nodes.len()) > MAX_COMPOSITE_NODES_PER_TAB {
        return Err(StudioTreeError::TabCompositeNodeLimitExceeded);
    }

    let col_span = tpl.default_col_span.clamp(1, cols.max(1));
    let row_span = tpl.default_row_span.clamp(1, rows.max(1));

    let (place_col, place_row) = if let Some((c, r)) = explicit_slot {
        let clamped_c = c.min(cols.saturating_sub(col_span));
        let clamped_r = r.min(rows.saturating_sub(row_span));
        if is_grid_rect_open(&scene.tabs[tab_pos], None, c, r, col_span, row_span) {
            (c, r)
        } else if is_grid_rect_open(
            &scene.tabs[tab_pos],
            None,
            clamped_c,
            clamped_r,
            col_span,
            row_span,
        ) {
            (clamped_c, clamped_r)
        } else {
            return Err(StudioTreeError::TargetSlotOccupied {
                col: c,
                row: r,
                col_span,
                row_span,
            });
        }
    } else {
        find_open_grid_slot(&scene.tabs[tab_pos], col_span, row_span)
            .ok_or(StudioTreeError::NoOpenGridSlot { col_span, row_span })?
    };

    // Collect every existing widget & sub-node ID across the entire scene.
    let mut used_ids: HashSet<String> = HashSet::new();
    for tab in &scene.tabs {
        for w in &tab.widgets {
            used_ids.insert(w.id.clone());
            for n in &w.nodes {
                if let Some(ref nid) = n.id {
                    used_ids.insert(nid.clone());
                }
            }
        }
    }

    let widget_base = format!("mw_{}", sanitize_slug(&tpl.id));
    let widget_id = allocate_unique_scene_id(&widget_base, &mut used_ids);

    // Clone nodes, disambiguating any sub-node IDs that collide with existing scene IDs.
    let mut id_remap: BTreeMap<String, String> = BTreeMap::new();
    let mut inst_nodes = tpl.nodes.clone();
    for node in &mut inst_nodes {
        if let Some(orig_id) = node.id.clone() {
            let unique_id = allocate_unique_scene_id(&orig_id, &mut used_ids);
            id_remap.insert(orig_id, unique_id.clone());
            node.id = Some(unique_id);
        }
    }

    // Wire default_actions into scene.actions with remapped sub-node IDs.
    for (action_key, action_val) in &tpl.default_actions {
        let mapped_key = id_remap
            .get(action_key)
            .cloned()
            .unwrap_or_else(|| action_key.clone());
        scene.actions.insert(mapped_key, action_val.clone());
    }

    let widget = WidgetDef {
        id: widget_id.clone(),
        kind: WidgetKind::Composite,
        label: tpl.name.clone(),
        sublabel: None,
        row: place_row,
        col: place_col,
        row_span,
        col_span,
        bg_rgb: tpl.bg_rgb,
        fg_rgb: tpl.fg_rgb,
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
        nodes: inst_nodes,
        template_id: Some(tpl.id.clone()),
    };

    scene.tabs[tab_pos].widgets.push(widget);
    Ok(widget_id)
}

fn find_open_grid_slot(
    tab: &crate::hub_client::TabDef,
    col_span: u8,
    row_span: u8,
) -> Option<(u8, u8)> {
    let cols = usize::from(tab.cols.max(1));
    let rows = usize::from(tab.rows.max(1));
    let cs = usize::from(col_span.max(1));
    let rs = usize::from(row_span.max(1));
    if cs > cols || rs > rows {
        return None;
    }

    let mut occupied = vec![false; cols * rows];
    for w in &tab.widgets {
        let c0 = usize::from(w.col);
        let r0 = usize::from(w.row);
        let c1 = (c0 + usize::from(w.col_span.max(1))).min(cols);
        let r1 = (r0 + usize::from(w.row_span.max(1))).min(rows);
        for r in r0..r1 {
            for c in c0..c1 {
                occupied[r * cols + c] = true;
            }
        }
    }

    for r in 0..=(rows - rs) {
        for c in 0..=(cols - cs) {
            let mut free = true;
            'check: for dr in 0..rs {
                for dc in 0..cs {
                    if occupied[(r + dr) * cols + (c + dc)] {
                        free = false;
                        break 'check;
                    }
                }
            }
            if free {
                return Some((c as u8, r as u8));
            }
        }
    }
    None
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

fn allocate_unique_scene_id(preferred: &str, used_ids: &mut HashSet<String>) -> String {
    let base = truncate_utf8_bytes(preferred, MAX_WIDGET_ID_LEN);
    if !base.is_empty() && !used_ids.contains(base) {
        let owned = base.to_owned();
        used_ids.insert(owned.clone());
        return owned;
    }
    let clean = if base.is_empty() {
        "node".to_owned()
    } else {
        base.to_owned()
    };
    for n in 2..=9999usize {
        let suffix = format!("_{n}");
        let max_prefix = MAX_WIDGET_ID_LEN.saturating_sub(suffix.len());
        let prefix = truncate_utf8_bytes(&clean, max_prefix);
        let candidate = format!("{prefix}{suffix}");
        if !used_ids.contains(&candidate) {
            used_ids.insert(candidate.clone());
            return candidate;
        }
    }
    clean
}

// --- Native GPUI Recursive Composite Flexbox Renderer ---

const COMPOSITE_BORDER: u32 = 0x2a_3a_54;
const COMPOSITE_ACCENT: u32 = 0x38_bd_f8;
const COMPOSITE_TEXT_MUTED: u32 = 0x94_a3_b8;
const COMPOSITE_BG_TRACK: u32 = 0x1e_29_3b;
const COMPOSITE_BG_SUBTLE: u32 = 0x0a_10_1a;

/// Render a composite node tree natively in GPUI flexbox (non-interactive, used inside Deck Preview).
#[must_use]
pub fn render_composite_tree_readonly(
    nodes: &[CompositeNode],
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
) -> Div {
    if nodes.is_empty() {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(rgb(COMPOSITE_TEXT_MUTED))
            .child("Empty composite");
    }
    let children = compute_children_map(nodes);
    div()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(render_node_readonly(
            nodes,
            &children,
            0,
            scale,
            default_fg,
            preview_active,
            asset_source,
        ))
}

#[allow(clippy::too_many_lines)]
fn render_node_readonly(
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
    idx: usize,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
) -> Div {
    let node = &nodes[idx];
    let mut el = apply_node_layout_styles(div(), node, idx == 0, scale);
    let eff_bg = effective_node_bg(node, preview_active);

    match node.kind {
        CompositeNodeKind::Row => {
            el = el.flex().flex_row().items_stretch();
            if let Some(bg) = eff_bg {
                el = el.bg(rgb(bg & MAX_RGB_COLOR)).rounded_md();
            }
            for &kid in &children[idx] {
                el = el.child(render_node_readonly(
                    nodes,
                    children,
                    kid,
                    scale,
                    default_fg,
                    preview_active,
                    asset_source,
                ));
            }
        }
        CompositeNodeKind::Col => {
            el = el.flex().flex_col().items_stretch();
            if let Some(bg) = eff_bg {
                el = el.bg(rgb(bg & MAX_RGB_COLOR)).rounded_md();
            }
            for &kid in &children[idx] {
                el = el.child(render_node_readonly(
                    nodes,
                    children,
                    kid,
                    scale,
                    default_fg,
                    preview_active,
                    asset_source,
                ));
            }
        }
        CompositeNodeKind::Button => {
            el = decorate_button_node(el, node, scale, default_fg, preview_active, asset_source);
        }
        CompositeNodeKind::Slider => {
            el = decorate_slider_node(el, node, scale, preview_active);
        }
        CompositeNodeKind::Label => {
            el = decorate_label_node(el, node, scale, default_fg, preview_active, asset_source);
        }
        CompositeNodeKind::Image => {
            el = decorate_image_node(el, node, scale, default_fg, preview_active, asset_source);
        }
        CompositeNodeKind::Bar => {
            el = decorate_bar_node(el, node, scale, preview_active);
        }
        CompositeNodeKind::Spacer => {
            el = el.min_w(px(2.0)).min_h(px(2.0));
        }
    }

    el
}

/// Callback bundle for Studio Canvas interactive click + drag-and-drop operations.
pub struct StudioCanvasCallbacks<V: 'static> {
    pub select: fn(usize, &mut V, &mut Context<V>),
    pub drop_palette: fn(usize, CompositeNodeKind, &mut V, &mut Context<V>),
    pub drop_node: fn(usize, usize, &mut V, &mut Context<V>),
}

impl<V: 'static> Copy for StudioCanvasCallbacks<V> {}
impl<V: 'static> Clone for StudioCanvasCallbacks<V> {
    fn clone(&self) -> Self {
        *self
    }
}

/// Render a composite node tree natively in GPUI flexbox with click-to-select highlights AND
/// drag-and-drop reorder/reparent/palette-insert on EVERY sub-node (used by the Studio Live Preview).
#[allow(clippy::too_many_arguments)]
pub fn render_composite_tree_interactive<V: 'static>(
    nodes: &[CompositeNode],
    scale: f32,
    default_fg: u32,
    selected_idx: usize,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
    callbacks: StudioCanvasCallbacks<V>,
    cx: &mut Context<V>,
) -> AnyElement {
    if nodes.is_empty() {
        return div()
            .id("studio-preview-empty-drop")
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(rgb(COMPOSITE_TEXT_MUTED))
            .drag_over::<PaletteKindDrag>(|s, _, _, _| {
                s.border_2()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f820))
            })
            .on_drop(cx.listener(move |view, payload: &PaletteKindDrag, _, cx| {
                (callbacks.drop_palette)(0, payload.kind, view, cx);
            }))
            .child("Empty composite — drag or click primitives from Palette")
            .into_any_element();
    }
    let children = compute_children_map(nodes);
    div()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(render_node_interactive(
            nodes,
            &children,
            0,
            scale,
            default_fg,
            selected_idx,
            preview_active,
            asset_source,
            callbacks,
            cx,
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_node_interactive<V: 'static>(
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
    idx: usize,
    scale: f32,
    default_fg: u32,
    selected_idx: usize,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
    callbacks: StudioCanvasCallbacks<V>,
    cx: &mut Context<V>,
) -> AnyElement {
    let node = &nodes[idx];
    let is_selected = idx == selected_idx;
    let eff_bg = effective_node_bg(node, preview_active);

    let mut base = apply_node_layout_styles(div(), node, idx == 0, scale).cursor_pointer();

    match node.kind {
        CompositeNodeKind::Row => {
            base = base.flex().flex_row().items_stretch();
            if let Some(bg) = eff_bg {
                base = base.bg(rgb(bg & MAX_RGB_COLOR)).rounded_md();
            }
            if is_selected {
                base = base
                    .rounded_md()
                    .border_2()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f816));
            }
            for &kid in &children[idx] {
                base = base.child(render_node_interactive(
                    nodes,
                    children,
                    kid,
                    scale,
                    default_fg,
                    selected_idx,
                    preview_active,
                    asset_source,
                    callbacks,
                    cx,
                ));
            }
        }
        CompositeNodeKind::Col => {
            base = base.flex().flex_col().items_stretch();
            if let Some(bg) = eff_bg {
                base = base.bg(rgb(bg & MAX_RGB_COLOR)).rounded_md();
            }
            if is_selected {
                base = base
                    .rounded_md()
                    .border_2()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f816));
            }
            for &kid in &children[idx] {
                base = base.child(render_node_interactive(
                    nodes,
                    children,
                    kid,
                    scale,
                    default_fg,
                    selected_idx,
                    preview_active,
                    asset_source,
                    callbacks,
                    cx,
                ));
            }
        }
        CompositeNodeKind::Button => {
            base =
                decorate_button_node(base, node, scale, default_fg, preview_active, asset_source);
            if is_selected {
                base = base.border_2().border_color(rgb(COMPOSITE_ACCENT));
            }
        }
        CompositeNodeKind::Slider => {
            base = decorate_slider_node(base, node, scale, preview_active);
            if is_selected {
                base = base
                    .rounded_md()
                    .border_2()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f818));
            }
        }
        CompositeNodeKind::Label => {
            base = decorate_label_node(base, node, scale, default_fg, preview_active, asset_source);
            if is_selected {
                base = base
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f820));
            }
        }
        CompositeNodeKind::Image => {
            base = decorate_image_node(base, node, scale, default_fg, preview_active, asset_source);
            if is_selected {
                base = base.border_2().border_color(rgb(COMPOSITE_ACCENT));
            }
        }
        CompositeNodeKind::Bar => {
            base = decorate_bar_node(base, node, scale, preview_active);
            if is_selected {
                base = base.border_1().border_color(rgb(COMPOSITE_ACCENT));
            }
        }
        CompositeNodeKind::Spacer => {
            base = base.min_w(px(6.0)).min_h(px(6.0)).rounded_sm();
            if is_selected {
                base = base
                    .border_1()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f81e));
            } else {
                base = base.border_1().border_color(rgba(0x3246_6644));
            }
        }
    }

    let mut interactive = base
        .id(("studio-preview-node", idx))
        .on_click(cx.listener(move |view, _, _, cx| {
            cx.stop_propagation();
            (callbacks.select)(idx, view, cx);
        }))
        .drag_over::<PaletteKindDrag>(|s, _, _, _| {
            s.border_2()
                .border_color(rgb(0x22_c5_5e))
                .bg(rgba(0x22c5_5e24))
        })
        .drag_over::<StudioNodeDrag>(move |s, payload, _, _| {
            if payload.node_idx == idx {
                s
            } else {
                s.border_2()
                    .border_color(rgb(COMPOSITE_ACCENT))
                    .bg(rgba(0x38bd_f824))
            }
        })
        .on_drop(cx.listener(move |view, payload: &PaletteKindDrag, _, cx| {
            cx.stop_propagation();
            (callbacks.drop_palette)(idx, payload.kind, view, cx);
        }))
        .on_drop(cx.listener(move |view, payload: &StudioNodeDrag, _, cx| {
            cx.stop_propagation();
            if payload.node_idx != idx {
                (callbacks.drop_node)(payload.node_idx, idx, view, cx);
            }
        }));

    if idx > 0 {
        let drag_label = node
            .text
            .clone()
            .or_else(|| node.id.clone())
            .unwrap_or_else(|| node.kind.display_name().to_owned());
        let drag_kind = node.kind;
        interactive = interactive.on_drag(
            StudioNodeDrag {
                node_idx: idx,
                label: drag_label,
                kind: drag_kind,
            },
            |payload, _, _, cx| {
                cx.new(|_| DragGhost {
                    badge: payload.kind.short_tag().to_owned(),
                    title: format!("#{} {}", payload.node_idx, payload.label),
                    accent_rgb: COMPOSITE_ACCENT,
                })
            },
        );
    }

    interactive.into_any_element()
}

fn effective_node_bg(node: &CompositeNode, preview_active: bool) -> Option<u32> {
    if preview_active {
        node.active_bg_rgb.or(node.bg_rgb)
    } else {
        node.bg_rgb
    }
}

fn effective_node_fg(node: &CompositeNode, preview_active: bool) -> Option<u32> {
    if preview_active {
        node.active_fg_rgb.or(node.fg_rgb)
    } else {
        node.fg_rgb
    }
}

fn effective_node_icon(node: &CompositeNode, preview_active: bool) -> Option<&IconSpec> {
    if preview_active {
        node.active_icon.as_ref().or(node.icon.as_ref())
    } else {
        node.icon.as_ref()
    }
}

fn effective_node_text(node: &CompositeNode, preview_active: bool) -> Option<String> {
    if preview_active {
        node.active_label.clone().or_else(|| node.text.clone())
    } else {
        node.text.clone()
    }
}

fn apply_node_layout_styles(mut el: Div, node: &CompositeNode, is_root: bool, scale: f32) -> Div {
    let scale = scale.clamp(0.25, 2.0);
    el = el.overflow_hidden().min_w(px(0.0)).min_h(px(0.0));

    if is_root {
        el = el.size_full();
    } else if let Some(g) = node.grow
        && g > 0
    {
        el = el.flex_grow(f32::from(g)).flex_basis(px(0.0));
    } else if node.w_px.is_some() || node.h_px.is_some() {
        el = el.flex_shrink_0();
    }

    if let Some(w) = node.w_px
        && w > 0
    {
        el = el.w(px((f32::from(w) * scale).max(6.0)));
    }
    if let Some(h) = node.h_px
        && h > 0
    {
        el = el.h(px((f32::from(h) * scale).max(5.0)));
    }
    if let Some(gap) = node.gap_px {
        el = el.gap(px((f32::from(gap) * scale).max(1.0)));
    }
    if let Some(pad) = node.pad_px {
        el = el.p(px((f32::from(pad) * scale).max(1.0)));
    }
    el
}

fn scaled_font_px(font_size: Option<u8>, scale: f32) -> f32 {
    let raw = match font_size.unwrap_or(16) {
        0 => 16.0,
        fs => f32::from(fs),
    };
    (raw * scale).clamp(8.5, 28.0)
}

fn decorate_button_node(
    el: Div,
    node: &CompositeNode,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
) -> Div {
    let bg = effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fg = effective_node_fg(node, preview_active).unwrap_or(default_fg) & MAX_RGB_COLOR;
    let icon_spec = effective_node_icon(node, preview_active);
    let label = effective_node_text(node, preview_active)
        .or_else(|| {
            if icon_spec.is_some() {
                None
            } else {
                node.id.clone()
            }
        })
        .unwrap_or_default();
    let fs = scaled_font_px(node.font_size, scale);

    let mut styled = el
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(COMPOSITE_BORDER))
        .text_size(px(fs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(fg))
        .whitespace_nowrap();

    if let Some(spec) = icon_spec {
        styled = styled.child(render_lucide_icon(spec, 20.0, scale, fg, asset_source));
    }
    if !label.is_empty() {
        styled = styled.child(label);
    } else if icon_spec.is_none() {
        styled = styled.child("Btn");
    }
    styled
}

fn decorate_label_node(
    el: Div,
    node: &CompositeNode,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
) -> Div {
    let fg = effective_node_fg(node, preview_active).unwrap_or(default_fg) & MAX_RGB_COLOR;
    let icon_spec = effective_node_icon(node, preview_active);
    let text = effective_node_text(node, preview_active)
        .or_else(|| node.id.clone())
        .unwrap_or_else(|| "Label".to_owned());
    let fs = scaled_font_px(node.font_size, scale);

    let mut styled = el
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(fs))
        .font_weight(if node.font_size.unwrap_or(16) >= 20 {
            FontWeight::BOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(rgb(fg))
        .whitespace_nowrap();

    if let Some(spec) = icon_spec {
        styled = styled.child(render_lucide_icon(spec, 18.0, scale, fg, asset_source));
    }
    styled = styled.child(text);

    if let Some(bg) = effective_node_bg(node, preview_active) {
        styled = styled.bg(rgb(bg & MAX_RGB_COLOR)).rounded_sm().px_1();
    }
    styled
}

fn decorate_slider_node(el: Div, node: &CompositeNode, scale: f32, preview_active: bool) -> Div {
    let track_bg =
        effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fill_fg =
        effective_node_fg(node, preview_active).unwrap_or(COMPOSITE_ACCENT) & MAX_RGB_COLOR;
    let ratio = compute_node_value_ratio(node).clamp(0.05, 1.0);
    let is_vertical = node.vertical.unwrap_or(false);

    if is_vertical {
        el.flex()
            .items_center()
            .justify_center()
            .py_0p5()
            .min_h(px(24.0))
            .child(
                div()
                    .w(px((18.0 * scale).clamp(10.0, 22.0)))
                    .h_full()
                    .min_h(px(20.0))
                    .rounded_full()
                    .bg(rgb(track_bg))
                    .border_1()
                    .border_color(rgb(COMPOSITE_BORDER))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .child(div().w_full().h(relative(ratio)).bg(rgb(fill_fg))),
            )
    } else {
        el.flex().items_center().w_full().min_h(px(12.0)).child(
            div()
                .w_full()
                .h(px((10.0 * scale).clamp(6.0, 14.0)))
                .rounded_full()
                .bg(rgb(track_bg))
                .border_1()
                .border_color(rgb(COMPOSITE_BORDER))
                .overflow_hidden()
                .flex()
                .flex_row()
                .child(div().h_full().w(relative(ratio)).bg(rgb(fill_fg))),
        )
    }
}

fn decorate_bar_node(el: Div, node: &CompositeNode, scale: f32, preview_active: bool) -> Div {
    let track_bg =
        effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fill_fg =
        effective_node_fg(node, preview_active).unwrap_or(COMPOSITE_ACCENT) & MAX_RGB_COLOR;
    let ratio = compute_node_value_ratio(node).clamp(0.03, 1.0);
    let h_px = (f32::from(node.h_px.unwrap_or(8)) * scale).clamp(5.0, 16.0);

    el.w_full()
        .h(px(h_px))
        .rounded_full()
        .bg(rgb(track_bg))
        .overflow_hidden()
        .flex()
        .flex_row()
        .child(div().h_full().w(relative(ratio)).bg(rgb(fill_fg)))
}

fn decorate_image_node(
    el: Div,
    node: &CompositeNode,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    asset_source: &HubIconAssetSource,
) -> Div {
    let bg = effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fg = effective_node_fg(node, preview_active).unwrap_or(default_fg) & MAX_RGB_COLOR;
    let icon_spec = effective_node_icon(node, preview_active);

    let base = el
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_0p5()
        .rounded_md()
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(COMPOSITE_BORDER))
        .min_w(px((32.0 * scale).max(20.0)))
        .min_h(px((32.0 * scale).max(20.0)));

    if let Some(spec) = icon_spec {
        return base.child(render_lucide_icon(spec, 32.0, scale, fg, asset_source));
    }

    let badge = node
        .id
        .as_deref()
        .map_or("IMG".to_owned(), |id| id.chars().take(10).collect());

    base.child(
        div()
            .px_1()
            .rounded_sm()
            .bg(rgb(COMPOSITE_BG_SUBTLE))
            .text_size(px((10.0 * scale).clamp(8.0, 11.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(COMPOSITE_ACCENT))
            .child("IMG"),
    )
    .child(
        div()
            .text_size(px((9.5 * scale).clamp(7.5, 10.0)))
            .text_color(rgb(COMPOSITE_TEXT_MUTED))
            .whitespace_nowrap()
            .child(badge),
    )
}

// --- Interactive Draggable Scrollbar Rail ---

/// Minimum draggable scrollbar thumb height in logical pixels.
pub const SCROLLBAR_MIN_THUMB_PX: f32 = 22.0;

/// Active drag state captured when the user grabs a scrollbar thumb or clicks its track.
#[derive(Clone)]
pub struct ScrollbarDragState {
    pub rail_id: &'static str,
    pub handle: ScrollHandle,
    pub track_origin_y: f32,
    pub track_h: f32,
    pub grab_offset_px: f32,
    pub thumb_h_px: f32,
}

/// Pure geometry math computing `(thumb_top_px, thumb_h_px)` within a vertical scrollbar track.
#[must_use]
pub fn compute_scrollbar_thumb_px(
    view_h: f32,
    max_y: f32,
    scrolled_y: f32,
    track_h: f32,
    min_thumb_px: f32,
) -> (f32, f32) {
    let track_h = track_h.max(1.0);
    let view_h = view_h.max(1.0);
    let max_y = max_y.max(0.0);
    if max_y <= 0.5 {
        return (0.0, track_h);
    }
    let total_h = view_h + max_y;
    let min_t = min_thumb_px.min(track_h).max(8.0_f32.min(track_h));
    let thumb_h = ((view_h / total_h) * track_h).clamp(min_t, track_h);
    let travel = (track_h - thumb_h).max(0.0);
    let progress = (scrolled_y.clamp(0.0, max_y) / max_y).clamp(0.0, 1.0);
    (progress * travel, thumb_h)
}

/// Pure drag math converting a window-space `pointer_y` into a clamped negative `ScrollHandle`
/// `offset.y` in `[-max_y, 0.0]`.
#[must_use]
pub fn compute_scroll_offset_from_drag(
    pointer_y: f32,
    track_origin_y: f32,
    track_h: f32,
    grab_offset_px: f32,
    thumb_h_px: f32,
    max_y: f32,
) -> f32 {
    let max_y = max_y.max(0.0);
    if max_y <= 0.5 {
        return 0.0;
    }
    let travel = (track_h - thumb_h_px).max(1.0);
    let desired_top = (pointer_y - track_origin_y - grab_offset_px).clamp(0.0, travel);
    let progress = (desired_top / travel).clamp(0.0, 1.0);
    -(progress * max_y)
}

/// Compute `(thumb_top_ratio, thumb_height_ratio)` from a GPUI [`ScrollHandle`].
#[must_use]
pub fn compute_scrollbar_metrics(handle: &ScrollHandle) -> (f32, f32) {
    let max_y = f32::from(handle.max_offset().y).max(0.0);
    let view_h = f32::from(handle.bounds().size.height).max(1.0);
    let scrolled = (-f32::from(handle.offset().y)).clamp(0.0, max_y);
    let (top_px, thumb_px) =
        compute_scrollbar_thumb_px(view_h, max_y, scrolled, view_h, SCROLLBAR_MIN_THUMB_PX);
    (
        (top_px / view_h).clamp(0.0, 1.0),
        (thumb_px / view_h).clamp(0.0, 1.0),
    )
}

/// Render an interactive dark-studio vertical scrollbar rail paired with
/// `.overflow_y_scroll().track_scroll(&handle)`:
/// - Proportional thumb height and exact thumb offset from `ScrollHandle`.
/// - Mouse-down + drag on the thumb for 1:1 direct scrolling.
/// - Click-to-jump anywhere on the rail track (immediately scrolling and starting drag).
pub fn render_draggable_scrollbar_rail<V: 'static>(
    id_prefix: &'static str,
    handle: ScrollHandle,
    is_dragging: bool,
    on_start_drag: fn(ScrollbarDragState, &mut V, &mut Context<V>),
    cx: &mut Context<V>,
) -> gpui::Stateful<Div> {
    let max_y = f32::from(handle.max_offset().y).max(0.0);
    let is_scrollable = max_y > 0.5;
    let (top_ratio, height_ratio) = compute_scrollbar_metrics(&handle);
    let track_handle = handle;

    div()
        .id((id_prefix, 0usize))
        .w(px(10.0))
        .h_full()
        .flex_shrink_0()
        .rounded_full()
        .bg(rgb(0x0a_10_1a))
        .border_1()
        .border_color(if is_dragging {
            rgb(0x38_bd_f8)
        } else {
            rgb(0x22_30_47)
        })
        .relative()
        .overflow_hidden()
        .when(is_scrollable, gpui::Styled::cursor_pointer)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |view, ev: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let cur_max_y = f32::from(track_handle.max_offset().y).max(0.0);
                if cur_max_y <= 0.5 {
                    return;
                }
                let bounds = track_handle.bounds();
                let track_origin_y = f32::from(bounds.origin.y);
                let track_h = f32::from(bounds.size.height).max(24.0);
                let scrolled = (-f32::from(track_handle.offset().y)).clamp(0.0, cur_max_y);
                let (thumb_top_px, thumb_h_px) = compute_scrollbar_thumb_px(
                    track_h,
                    cur_max_y,
                    scrolled,
                    track_h,
                    SCROLLBAR_MIN_THUMB_PX,
                );
                let click_y = f32::from(ev.position.y);
                let click_rel = click_y - track_origin_y;
                let on_thumb = click_rel >= thumb_top_px && click_rel <= thumb_top_px + thumb_h_px;
                let grab_offset_px = if on_thumb {
                    click_rel - thumb_top_px
                } else {
                    let center_grab = thumb_h_px * 0.5;
                    let next_y = compute_scroll_offset_from_drag(
                        click_y,
                        track_origin_y,
                        track_h,
                        center_grab,
                        thumb_h_px,
                        cur_max_y,
                    );
                    let cur_x = track_handle.offset().x;
                    track_handle.set_offset(Point {
                        x: cur_x,
                        y: px(next_y),
                    });
                    center_grab
                };
                on_start_drag(
                    ScrollbarDragState {
                        rail_id: id_prefix,
                        handle: track_handle.clone(),
                        track_origin_y,
                        track_h,
                        grab_offset_px,
                        thumb_h_px,
                    },
                    view,
                    cx,
                );
            }),
        )
        .child(
            div()
                .absolute()
                .left(px(1.0))
                .right(px(1.0))
                .top(relative(top_ratio))
                .h(relative(height_ratio))
                .min_h(px(SCROLLBAR_MIN_THUMB_PX))
                .rounded_full()
                .bg(if is_dragging {
                    rgb(0x7d_d3_fc)
                } else if is_scrollable {
                    rgb(0x38_bd_f8)
                } else {
                    rgb(0x1e_29_3b)
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_client::{TabDef, TabScope};

    fn assert_strict_preorder(nodes: &[CompositeNode]) {
        assert_ne!(nodes.len(), 0);
        assert!(matches!(nodes[0].parent_idx, None | Some(-1)));
        let depths = compute_node_depths(nodes);
        for (idx, n) in nodes.iter().enumerate().skip(1) {
            let p = n.parent_idx.expect("non-root must have parent_idx");
            assert!(p >= 0, "parent_idx must be >= 0 at {idx}");
            let pu = usize::try_from(p).expect("u");
            assert!(pu < idx, "parent_idx {pu} must precede {idx}");
            assert!(
                nodes[pu].kind.is_container(),
                "parent {pu} of {idx} must be Row or Col"
            );
            assert!(depths[idx] <= MAX_COMPOSITE_DEPTH);
        }
    }

    #[test]
    fn insert_node_targets_selected_container_or_leaf_parent_and_enforces_limits() {
        let mut nodes = vec![CompositeNode::new(CompositeNodeKind::Col, None)];

        // Insert Row into root Col
        let row_idx = insert_node(&mut nodes, 0, CompositeNodeKind::Row).expect("insert row");
        assert_eq!(row_idx, 1);
        assert_eq!(nodes[1].parent_idx, Some(0));

        // Insert Button into selected Row
        let btn1 = insert_node(&mut nodes, row_idx, CompositeNodeKind::Button).expect("btn 1");
        assert_eq!(btn1, 2);
        assert_eq!(nodes[2].parent_idx, Some(1));

        // With leaf Button selected, inserting Label goes into Button's parent Row!
        let lbl1 = insert_node(&mut nodes, btn1, CompositeNodeKind::Label).expect("lbl 1");
        assert_eq!(lbl1, 3);
        assert_eq!(nodes[3].parent_idx, Some(1));
        assert_strict_preorder(&nodes);

        // Enforce MAX_COMPOSITE_DEPTH (4)
        let mut deep_nodes = vec![CompositeNode::new(CompositeNodeKind::Col, None)];
        let d1 = insert_node(&mut deep_nodes, 0, CompositeNodeKind::Row).expect("depth 1");
        let d2 = insert_node(&mut deep_nodes, d1, CompositeNodeKind::Col).expect("depth 2");
        let d3 = insert_node(&mut deep_nodes, d2, CompositeNodeKind::Row).expect("depth 3");
        let d4 = insert_node(&mut deep_nodes, d3, CompositeNodeKind::Col).expect("depth 4");
        assert_eq!(
            insert_node(&mut deep_nodes, d4, CompositeNodeKind::Button),
            Err(StudioTreeError::MaxDepthExceeded)
        );

        // Enforce MAX_NODES_PER_COMPOSITE (24)
        while nodes.len() < MAX_NODES_PER_COMPOSITE {
            insert_node(&mut nodes, 0, CompositeNodeKind::Spacer).expect("fill up to 24");
        }
        assert_eq!(nodes.len(), MAX_NODES_PER_COMPOSITE);
        assert_eq!(
            insert_node(&mut nodes, 0, CompositeNodeKind::Button),
            Err(StudioTreeError::MaxNodesReached)
        );
        assert_strict_preorder(&nodes);
    }

    #[test]
    fn move_node_sibling_moves_entire_subtree_and_reindexes_parents() {
        let mut nodes = vec![
            CompositeNode::new(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("row_top".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
            },
            CompositeNode {
                id: Some("btn_inside_top".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(1))
            },
            CompositeNode {
                id: Some("lbl_bottom".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Label, Some(0))
            },
        ];

        // Move row_top (with its child btn_inside_top) DOWN past lbl_bottom
        let new_idx = move_node_sibling(&mut nodes, 1, true).expect("move row_top down");
        assert_strict_preorder(&nodes);
        assert_eq!(nodes[1].id.as_deref(), Some("lbl_bottom"));
        assert_eq!(nodes[1].parent_idx, Some(0));
        assert_eq!(new_idx, 2);
        assert_eq!(nodes[2].id.as_deref(), Some("row_top"));
        assert_eq!(nodes[2].parent_idx, Some(0));
        assert_eq!(nodes[3].id.as_deref(), Some("btn_inside_top"));
        assert_eq!(nodes[3].parent_idx, Some(2));

        // Moving back UP restores original layout
        let restored = move_node_sibling(&mut nodes, new_idx, false).expect("move row_top up");
        assert_eq!(restored, 1);
        assert_eq!(nodes[1].id.as_deref(), Some("row_top"));
        assert_eq!(nodes[2].id.as_deref(), Some("btn_inside_top"));
        assert_eq!(nodes[2].parent_idx, Some(1));
        assert_eq!(nodes[3].id.as_deref(), Some("lbl_bottom"));
        assert_eq!(nodes[3].parent_idx, Some(0));

        // Root and boundary moves return None
        assert_eq!(move_node_sibling(&mut nodes, 0, true), None);
        assert_eq!(move_node_sibling(&mut nodes, 1, false), None);
        assert_eq!(move_node_sibling(&mut nodes, 3, true), None);
    }

    #[test]
    fn delete_node_subtree_removes_descendants_prunes_actions_and_reindexes() {
        let mut nodes = vec![
            CompositeNode::new(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("row_a".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
            },
            CompositeNode {
                id: Some("btn_drop".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(1))
            },
            CompositeNode {
                id: Some("row_b".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
            },
            CompositeNode {
                id: Some("btn_keep".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(3))
            },
        ];
        let mut actions = BTreeMap::new();
        actions.insert(
            "btn_drop".to_owned(),
            ActionPreset::MediaPlayPause.to_action_json().expect("json"),
        );
        actions.insert(
            "btn_keep".to_owned(),
            ActionPreset::CycleTarget.to_action_json().expect("json"),
        );

        // Root cannot be deleted
        assert_eq!(
            delete_node_subtree(&mut nodes, &mut actions, 0),
            Err(StudioTreeError::CannotDeleteRoot)
        );

        // Deleting row_a removes row_a + btn_drop and re-indexes row_b (1) and btn_keep (parent 1)
        let next_sel = delete_node_subtree(&mut nodes, &mut actions, 1).expect("delete row_a");
        assert_eq!(next_sel, 0);
        assert_strict_preorder(&nodes);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[1].id.as_deref(), Some("row_b"));
        assert_eq!(nodes[1].parent_idx, Some(0));
        assert_eq!(nodes[2].id.as_deref(), Some("btn_keep"));
        assert_eq!(nodes[2].parent_idx, Some(1));
        assert!(!actions.contains_key("btn_drop"));
        assert!(actions.contains_key("btn_keep"));
    }

    #[test]
    fn instantiate_meta_widget_places_in_open_slots_and_disambiguates_duplicate_ids() {
        let mut scene = SceneDocument {
            revision: 1,
            name: "Test".to_owned(),
            screen_w: 1024,
            screen_h: 600,
            long_press_ms: 500,
            active_tab: "main".to_owned(),
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                cols: 4,
                rows: 2,
                widgets: Vec::new(),
            }],
            actions: BTreeMap::new(),
        };

        let mut actions = BTreeMap::new();
        actions.insert(
            "btn_play".to_owned(),
            ActionPreset::MediaPlayPause.to_action_json().expect("json"),
        );
        let tpl = MetaWidgetTemplate {
            id: "mini_media".to_owned(),
            name: "Mini Media".to_owned(),
            description: String::new(),
            default_col_span: 2,
            default_row_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00F8_FAFC),
            nodes: vec![
                CompositeNode::new(CompositeNodeKind::Row, None),
                CompositeNode {
                    id: Some("btn_play".to_owned()),
                    text: Some("Play".to_owned()),
                    ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
                },
            ],
            default_actions: actions,
            source: MetaWidgetSource::User,
            lua_code: None,
        };

        // First placement at (0, 0) keeps canonical sub-node ID `btn_play`
        let wid1 = instantiate_meta_widget_into_scene(&mut scene, "main", &tpl).expect("place 1");
        assert_eq!(wid1, "mw_mini_media");
        assert_eq!(scene.tabs[0].widgets[0].col, 0);
        assert_eq!(scene.tabs[0].widgets[0].row, 0);
        assert_eq!(
            scene.tabs[0].widgets[0].nodes[1].id.as_deref(),
            Some("btn_play")
        );
        assert!(scene.actions.contains_key("btn_play"));

        // Second placement at (2, 0) disambiguates `btn_play` -> `btn_play_2` and remaps action!
        let wid2 = instantiate_meta_widget_into_scene(&mut scene, "main", &tpl).expect("place 2");
        assert_eq!(wid2, "mw_mini_media_2");
        assert_eq!(scene.tabs[0].widgets[1].col, 2);
        assert_eq!(scene.tabs[0].widgets[1].row, 0);
        assert_eq!(
            scene.tabs[0].widgets[1].nodes[1].id.as_deref(),
            Some("btn_play_2")
        );
        assert!(scene.actions.contains_key("btn_play_2"));

        // Fill remaining 2 slots on row 1, then 5th fails cleanly with NoOpenGridSlot
        instantiate_meta_widget_into_scene(&mut scene, "main", &tpl).expect("place 3");
        instantiate_meta_widget_into_scene(&mut scene, "main", &tpl).expect("place 4");
        assert_eq!(
            instantiate_meta_widget_into_scene(&mut scene, "main", &tpl),
            Err(StudioTreeError::NoOpenGridSlot {
                col_span: 2,
                row_span: 1
            })
        );
    }

    #[test]
    fn clone_builtin_generates_unique_non_builtin_user_id() {
        let mut seq = 1usize;
        let builtin = MetaWidgetTemplate {
            id: "media_player".to_owned(),
            name: "Media Player".to_owned(),
            description: String::new(),
            default_col_span: 2,
            default_row_span: 2,
            bg_rgb: None,
            fg_rgb: None,
            nodes: vec![CompositeNode::new(CompositeNodeKind::Col, None)],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::Builtin,
            lua_code: None,
        };
        let existing = vec!["media_player".to_owned(), "media_player_copy".to_owned()];
        let cloned = clone_template_as_user(&builtin, &existing, &mut seq);
        assert_eq!(cloned.source, MetaWidgetSource::User);
        assert!(!is_builtin_id(&cloned.id));
        assert!(!existing.contains(&cloned.id));
    }

    #[test]
    fn compute_node_value_ratio_handles_full_i32_bounds_without_overflow() {
        let mut node = CompositeNode::new(CompositeNodeKind::Slider, Some(0));
        node.min_value = Some(i32::MIN);
        node.max_value = Some(i32::MAX);
        node.value = Some(0);
        let r = compute_node_value_ratio(&node);
        assert!((r - 0.5).abs() < 1e-4);
        assert!(step_node_value(&mut node, 10));
        assert!(node.value.expect("val") > 0);
    }

    #[test]
    fn allocate_unique_scene_id_truncates_multibyte_utf8_within_64_bytes() {
        let mut used = HashSet::new();
        // 20 four-byte emoji = 80 bytes (> MAX_WIDGET_ID_LEN = 64)
        let long_utf8 = "🎛".repeat(20);
        let first = allocate_unique_scene_id(&long_utf8, &mut used);
        assert!(first.len() <= MAX_WIDGET_ID_LEN);
        assert_eq!(first.len(), 64);

        let second = allocate_unique_scene_id(&long_utf8, &mut used);
        assert!(second.len() <= MAX_WIDGET_ID_LEN);
        assert!(second.ends_with("_2"));
        assert_ne!(first, second);

        // Ensure multi-digit suffix also respects 64-byte bound cleanly
        for n in 3..=12usize {
            let next = allocate_unique_scene_id(&long_utf8, &mut used);
            assert!(
                next.len() <= MAX_WIDGET_ID_LEN,
                "id #{n} exceeded 64 bytes: {}",
                next.len()
            );
        }
    }

    #[test]
    fn reparent_and_reorder_enforces_cycle_and_max_depth_guards() {
        let mut nodes = vec![
            CompositeNode::new(CompositeNodeKind::Col, None), // 0: root
            CompositeNode {
                id: Some("row_a".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
            }, // 1
            CompositeNode {
                id: Some("btn_1".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(1))
            }, // 2
            CompositeNode {
                id: Some("col_b".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Col, Some(0))
            }, // 3
            CompositeNode {
                id: Some("lbl_1".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Label, Some(3))
            }, // 4
        ];

        // Cannot drag root
        assert_eq!(
            reparent_or_reorder_node(&mut nodes, 0, 3, TreeDropMode::Into),
            Err(StudioTreeError::CannotMoveRoot)
        );

        // Cannot drop container onto itself or its own descendant (cycle guard!)
        assert_eq!(
            reparent_or_reorder_node(&mut nodes, 1, 1, TreeDropMode::Into),
            Err(StudioTreeError::CycleDetected)
        );
        assert_eq!(
            reparent_or_reorder_node(&mut nodes, 1, 2, TreeDropMode::Into),
            Err(StudioTreeError::CycleDetected)
        );

        // Reparent btn_1 (2) INTO col_b (3)
        let moved_idx =
            reparent_or_reorder_node(&mut nodes, 2, 3, TreeDropMode::Into).expect("reparent btn_1");
        assert_strict_preorder(&nodes);
        assert_eq!(nodes[moved_idx].id.as_deref(), Some("btn_1"));
        let col_b_idx = nodes
            .iter()
            .position(|n| n.id.as_deref() == Some("col_b"))
            .expect("col_b");
        assert_eq!(nodes[moved_idx].parent_idx, i16::try_from(col_b_idx).ok());

        // Reorder btn_1 BEFORE lbl_1 inside col_b
        let lbl_idx = nodes
            .iter()
            .position(|n| n.id.as_deref() == Some("lbl_1"))
            .expect("lbl_1");
        let before_idx =
            reparent_or_reorder_node(&mut nodes, moved_idx, lbl_idx, TreeDropMode::Before)
                .expect("reorder before");
        assert_strict_preorder(&nodes);
        assert_eq!(nodes[before_idx].id.as_deref(), Some("btn_1"));
        assert!(
            before_idx
                < nodes
                    .iter()
                    .position(|n| n.id.as_deref() == Some("lbl_1"))
                    .expect("lbl_1")
        );

        // Reorder btn_1 AFTER lbl_1 inside col_b
        let lbl_idx2 = nodes
            .iter()
            .position(|n| n.id.as_deref() == Some("lbl_1"))
            .expect("lbl_1");
        let after_idx =
            reparent_or_reorder_node(&mut nodes, before_idx, lbl_idx2, TreeDropMode::After)
                .expect("reorder after");
        assert_strict_preorder(&nodes);
        assert_eq!(nodes[after_idx].id.as_deref(), Some("btn_1"));
        assert!(
            after_idx
                > nodes
                    .iter()
                    .position(|n| n.id.as_deref() == Some("lbl_1"))
                    .expect("lbl_1")
        );

        // Depth guard: dragging a subtree of rel-depth 1 into a depth-4 container exceeds MAX_COMPOSITE_DEPTH (4)
        let mut deep = vec![
            CompositeNode::new(CompositeNodeKind::Col, None), // 0 (d=0)
            CompositeNode::new(CompositeNodeKind::Row, Some(0)), // 1 (d=1)
            CompositeNode::new(CompositeNodeKind::Col, Some(1)), // 2 (d=2)
            CompositeNode::new(CompositeNodeKind::Row, Some(2)), // 3 (d=3)
            CompositeNode::new(CompositeNodeKind::Col, Some(3)), // 4 (d=4)
            CompositeNode::new(CompositeNodeKind::Row, Some(0)), // 5 (d=1, subtree rel depth 1)
            CompositeNode::new(CompositeNodeKind::Button, Some(5)), // 6 (d=2)
        ];
        // Dropping subtree (5 -> 6) into depth-3 container (3) would put button at depth 5 -> rejected!
        assert_eq!(
            reparent_or_reorder_node(&mut deep, 5, 3, TreeDropMode::Into),
            Err(StudioTreeError::MaxDepthExceeded)
        );
        // Dropping leaf (6) into depth-3 container (3) lands at depth 4 -> allowed!
        let ok_leaf =
            reparent_or_reorder_node(&mut deep, 6, 3, TreeDropMode::Into).expect("depth 4 ok");
        assert_strict_preorder(&deep);
        assert_eq!(compute_node_depths(&deep)[ok_leaf], MAX_COMPOSITE_DEPTH);
    }

    #[test]
    fn instantiate_meta_widget_at_places_exact_cell_and_rejects_overlap() {
        let mut scene = SceneDocument {
            revision: 1,
            name: "Deck".to_owned(),
            screen_w: 1024,
            screen_h: 600,
            long_press_ms: 500,
            active_tab: "main".to_owned(),
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                cols: 6,
                rows: 4,
                widgets: Vec::new(),
            }],
            actions: BTreeMap::new(),
        };

        let tpl = MetaWidgetTemplate {
            id: "media_tall".to_owned(),
            name: "Media 2x3".to_owned(),
            description: String::new(),
            default_col_span: 2,
            default_row_span: 3,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00F8_FAFC),
            nodes: vec![CompositeNode::new(CompositeNodeKind::Col, None)],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::User,
            lua_code: None,
        };

        let wid = instantiate_meta_widget_at(&mut scene, "main", &tpl, 2, 1).expect("place at 2,1");
        assert_eq!(wid, "mw_media_tall");
        assert_eq!(scene.tabs[0].widgets[0].col, 2);
        assert_eq!(scene.tabs[0].widgets[0].row, 1);
        assert_eq!(scene.tabs[0].widgets[0].col_span, 2);
        assert_eq!(scene.tabs[0].widgets[0].row_span, 3);

        // Overlapping drop at (3, 2) must fail cleanly
        assert!(matches!(
            instantiate_meta_widget_at(&mut scene, "main", &tpl, 3, 2),
            Err(StudioTreeError::TargetSlotOccupied { .. })
        ));
    }

    #[test]
    fn scrollbar_thumb_geometry_and_drag_offset_math_are_exact_and_clamped() {
        // Non-scrollable pane returns full track height and 0 offset
        let (top, h) = compute_scrollbar_thumb_px(300.0, 0.0, 0.0, 300.0, 22.0);
        assert!((top - 0.0).abs() < 1e-4);
        assert!((h - 300.0).abs() < 1e-4);
        assert!(
            (compute_scroll_offset_from_drag(150.0, 100.0, 300.0, 10.0, 300.0, 0.0) - 0.0).abs()
                < 1e-4
        );

        // View 200px, max_y 600px (total 800px) -> thumb = 25% of track (50px), travel = 150px
        let (top0, h0) = compute_scrollbar_thumb_px(200.0, 600.0, 0.0, 200.0, 22.0);
        assert!((top0 - 0.0).abs() < 1e-3);
        assert!((h0 - 50.0).abs() < 1e-3);

        let (top_mid, _) = compute_scrollbar_thumb_px(200.0, 600.0, 300.0, 200.0, 22.0);
        assert!((top_mid - 75.0).abs() < 1e-3);

        let (top_end, _) = compute_scrollbar_thumb_px(200.0, 600.0, 600.0, 200.0, 22.0);
        assert!((top_end - 150.0).abs() < 1e-3);

        // Extremely tall content clamps thumb to min_thumb_px (22.0)
        let (_, min_h) = compute_scrollbar_thumb_px(200.0, 20_000.0, 0.0, 200.0, 22.0);
        assert!((min_h - 22.0).abs() < 1e-3);

        // Dragging midpoint maps back to -300.0 exactly
        let off_mid = compute_scroll_offset_from_drag(175.0, 100.0, 200.0, 0.0, 50.0, 600.0);
        assert!((off_mid - (-300.0)).abs() < 1e-3);

        // Dragging past top/bottom clamps cleanly to [ -max_y, 0.0 ]
        let off_above = compute_scroll_offset_from_drag(0.0, 100.0, 200.0, 10.0, 50.0, 600.0);
        assert!((off_above - 0.0).abs() < 1e-3);
        let off_below = compute_scroll_offset_from_drag(999.0, 100.0, 200.0, 10.0, 50.0, 600.0);
        assert!((off_below - (-600.0)).abs() < 1e-3);
    }

    #[test]
    fn scrollbar_thumb_never_panics_below_8px_viewport() {
        for tiny in [0.0_f32, 0.5, 1.0, 4.0, 7.9, 8.0] {
            let (top, h) = compute_scrollbar_thumb_px(tiny, 500.0, 250.0, tiny, 22.0);
            assert!(top >= 0.0 && top.is_finite());
            assert!(h >= 1.0 && h <= tiny.max(1.0) + 1e-4);
            assert!(top + h <= tiny.max(1.0) + 1e-4);
        }
    }
}
