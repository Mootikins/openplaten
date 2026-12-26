//! Meta-Widget Studio model, flat pre-order composite tree operations, preset catalog,
//! and native GPUI flexbox renderer shared between Deck Console and Meta-Widget Studio.

use std::collections::{BTreeMap, HashSet};

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Div, FontWeight, MouseButton, Pixels, Point, ScrollHandle, Window, div,
    px, relative, rgb, rgba,
};
use thiserror::Error;

use crate::bindings::{
    resolve_live_binding_active, resolve_live_binding_permille, resolve_live_binding_text,
};
use crate::hub_client::{
    CompositeNode, CompositeNodeKind, DeviceSnapshot, IconSpec, LiveStateSnapshot,
    MAX_COMPOSITE_DEPTH, MAX_COMPOSITE_NODES_PER_TAB, MAX_NODE_GAP_PX, MAX_NODE_GROW,
    MAX_NODE_H_PX, MAX_NODE_PAD_PX, MAX_NODE_W_PX, MAX_NODES_PER_COMPOSITE, MAX_RGB_COLOR,
    MAX_WIDGET_ID_LEN, MetaWidgetSource, MetaWidgetTemplate, SceneDocument, TabDef, WidgetDef,
    WidgetKind, generate_lua_preview,
};
use crate::icons::{HubIconAssetSource, render_lucide_icon};

/// Protected built-in meta-widget template IDs (matching `crates/openplaten-hub/src/meta_widgets.rs`).
pub const BUILTIN_TEMPLATE_IDS: [&str; 3] = ["media_player", "sys_monitor", "volume_strip"];

/// Maximum default column span for a saved meta-widget template (`protocol/schema.cddl`).
pub const MAX_TEMPLATE_COL_SPAN: u8 = 16;

/// Maximum default row span for a saved meta-widget template (`protocol/schema.cddl`).
pub const MAX_TEMPLATE_ROW_SPAN: u8 = 12;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeDropMode {
    /// Drop inside a container node (`Row`/`Col`) as its last child (falls back to sibling `After` if leaf).
    Into,
    /// Insert immediately before `target_idx` under `target_idx`'s parent container.
    Before,
    /// Insert immediately after `target_idx` under `target_idx`'s parent container.
    After,
}

/// Supported font size presets matching `crates/openplaten-hub/src/scene.rs`.
pub const FONT_SIZE_PRESETS: [u8; 5] = [14, 16, 20, 24, 32];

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

/// Curated quick Hub action presets used by Studio unit tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionPreset {
    MediaPlayPause,
    CycleTarget,
}

#[cfg(test)]
impl ActionPreset {
    #[must_use]
    pub fn to_action_json(self) -> serde_json::Value {
        match self {
            Self::MediaPlayPause => serde_json::json!({
                "action": "agent",
                "type": "media",
                "data": "play_pause"
            }),
            Self::CycleTarget => serde_json::json!({
                "action": "cycle_target"
            }),
        }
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
#[allow(clippy::struct_excessive_bools)]
pub struct StudioState {
    pub library: Vec<MetaWidgetTemplate>,
    pub selected_template_id: Option<String>,
    pub draft: MetaWidgetTemplate,
    pub selected_node_idx: usize,
    pub dirty: bool,
    pub initialized_from_hub: bool,
    pub next_custom_seq: usize,
    /// When opened from a placed Deck composite widget, tracks its widget ID for sync-back.
    pub editing_instance_widget_id: Option<String>,
    /// Pending library template switch awaiting confirmation when `dirty == true`.
    pub pending_template_switch: Option<String>,
    /// Template ID that was just saved so the 1-click "Sync N Placed Instance(s)" CTA appears.
    pub last_saved_template_id: Option<String>,
    /// True once the user edits raw Lua text manually; suppresses automatic visual->Lua overwrites
    /// until "Reset from Visual" or switching templates.
    pub lua_user_edited: bool,
    /// Latest Lua evaluation error from `POST /api/v1/meta-widgets/eval-lua`, if any.
    pub lua_error: Option<String>,
    /// True while an async `eval-lua` request is in flight.
    pub lua_evaluating: bool,
    /// Monotonic counter used to debounce Lua evaluation and ignore stale responses.
    pub lua_eval_gen: u64,
    pub palette_scroll: ScrollHandle,
    pub library_scroll: ScrollHandle,
    pub node_tree_scroll: ScrollHandle,
    pub inspector_scroll: ScrollHandle,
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
        let mut init_seq = 1usize;
        let starter = new_custom_template(&[], &mut init_seq);
        Self {
            library: Vec::new(),
            selected_template_id: None,
            draft: starter,
            selected_node_idx: 0,
            dirty: false,
            initialized_from_hub: false,
            next_custom_seq: 1,
            editing_instance_widget_id: None,
            pending_template_switch: None,
            last_saved_template_id: None,
            lua_user_edited: false,
            lua_error: None,
            lua_evaluating: false,
            lua_eval_gen: 0,
            palette_scroll: ScrollHandle::new(),
            library_scroll: ScrollHandle::new(),
            node_tree_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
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
        self.pending_template_switch = None;
        self.editing_instance_widget_id = None;
        self.initialized_from_hub = true;
        self.lua_user_edited = false;
        self.lua_error = None;
        self.lua_evaluating = false;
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
        self.pending_template_switch = None;
        self.editing_instance_widget_id = None;
        self.initialized_from_hub = true;
        self.lua_user_edited = false;
        self.lua_error = None;
        self.lua_evaluating = false;
    }

    /// Duplicate the current draft into a fresh independent User template with a new unique ID.
    pub fn clone_current_as_user(&mut self) -> String {
        let existing: Vec<String> = self.library.iter().map(|t| t.id.clone()).collect();
        let cloned = clone_template_as_user(&self.draft, &existing, &mut self.next_custom_seq);
        let new_id = cloned.id.clone();
        self.selected_template_id = None;
        self.draft = cloned;
        self.clamp_selected_node();
        self.dirty = true;
        self.pending_template_switch = None;
        self.editing_instance_widget_id = None;
        self.initialized_from_hub = true;
        self.lua_user_edited = false;
        self.lua_error = None;
        self.lua_evaluating = false;
        new_id
    }

    /// Returns `true` if the currently selected library template is a customized starter
    /// that can be reset back to its factory default via `DELETE /api/v1/meta-widgets/{id}`.
    #[must_use]
    pub fn can_reset_selected_to_default(&self) -> bool {
        let Some(ref sel_id) = self.selected_template_id else {
            return false;
        };
        self.library.iter().any(|t| {
            &t.id == sel_id
                && t.source == MetaWidgetSource::User
                && (t.has_builtin_default || is_builtin_id(&t.id))
        })
    }

    /// Returns `true` if the currently selected library template is a non-starter user template
    /// that can be permanently deleted via `DELETE /api/v1/meta-widgets/{id}`.
    #[must_use]
    pub fn can_delete_selected(&self) -> bool {
        let Some(ref sel_id) = self.selected_template_id else {
            return false;
        };
        self.library.iter().any(|t| {
            &t.id == sel_id
                && t.source == MetaWidgetSource::User
                && !t.has_builtin_default
                && !is_builtin_id(&t.id)
        })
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

/// Returns `true` if `id` is one of `openplaten-hub`'s immutable built-in template identifiers.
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
        has_builtin_default: false,
        lua_code: None,
        revision: 0,
        extra: BTreeMap::new(),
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
    cloned.has_builtin_default = false;
    cloned.lua_code = None;
    cloned.revision = 0;
    cloned
}

/// Allocate a valid unique template ID (`<= 64` ASCII bytes, never colliding with built-ins or `existing_ids`).
///
/// Always tries the clean bare slug first (e.g., `media_player_copy`) before falling back to
/// numeric suffixes (`_2`, `_3`, ...), eliminating the off-by-one `_copy_2` bug.
#[must_use]
pub fn allocate_unique_template_id(base: &str, existing_ids: &[String], seq: &mut usize) -> String {
    let slug = sanitize_slug(base);
    let taken: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
    if !is_builtin_id(&slug) && !taken.contains(slug.as_str()) {
        *seq = (*seq).max(1);
        return slug;
    }
    let start = (*seq).max(2);
    for n in start..start.saturating_add(10_000) {
        let suffix = format!("_{n}");
        let max_prefix = MAX_WIDGET_ID_LEN.saturating_sub(suffix.len());
        let prefix: String = slug.chars().take(max_prefix).collect();
        let candidate = format!("{prefix}{suffix}");
        if !is_builtin_id(&candidate) && !taken.contains(candidate.as_str()) {
            *seq = n.saturating_add(1);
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

fn sanitize_template_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() {
            out.push((b as char).to_ascii_lowercase());
            prev_underscore = false;
        } else if !out.is_empty() && !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Convert any placed Deck [`WidgetDef`] (Button, Slider, Gauge, Clock, `MediaCard`, or Composite)
/// into a reusable [`MetaWidgetTemplate`] ready to persist via `PUT /api/v1/meta-widgets/{id}`
/// and open cleanly in Widget Studio.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn widget_to_meta_widget_template(
    widget: &WidgetDef,
    actions: &BTreeMap<String, serde_json::Value>,
    existing_ids: &[String],
) -> MetaWidgetTemplate {
    let slug_from_label = sanitize_template_id(widget.label.trim());
    let base_slug = if slug_from_label.is_empty() {
        let slug_from_id = sanitize_template_id(widget.id.trim());
        if slug_from_id.is_empty() {
            "saved_widget".to_owned()
        } else {
            slug_from_id
        }
    } else {
        slug_from_label
    };

    let taken: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
    let id = if !is_builtin_id(&base_slug) && !taken.contains(base_slug.as_str()) {
        base_slug
    } else {
        let mut chosen = None;
        for n in 2..10_000usize {
            let suffix = format!("_{n}");
            let max_prefix = 48usize.saturating_sub(suffix.len());
            let prefix = base_slug[..base_slug.len().min(max_prefix)].trim_end_matches('_');
            let prefix = if prefix.is_empty() { "w" } else { prefix };
            let candidate = format!("{prefix}{suffix}");
            if !is_builtin_id(&candidate) && !taken.contains(candidate.as_str()) {
                chosen = Some(candidate);
                break;
            }
        }
        chosen.unwrap_or_else(|| "saved_widget".to_owned())
    };

    let clean_text = |raw: &str| -> String {
        let mut s: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
        while s.len() > 128 {
            s.pop();
        }
        s
    };
    let label_name = clean_text(&widget.label);
    let name = if label_name.is_empty() {
        let id_name = clean_text(&widget.id);
        if id_name.is_empty() {
            "Saved Widget".to_owned()
        } else {
            id_name
        }
    } else {
        label_name
    };

    let bg_rgb = widget.bg_rgb.map(|c| c & MAX_RGB_COLOR);
    let fg_rgb = widget.fg_rgb.map(|c| c & MAX_RGB_COLOR);

    let (nodes, default_actions) = if widget.kind == WidgetKind::Composite {
        let nodes = if widget.nodes.is_empty() {
            vec![CompositeNode {
                pad_px: Some(0),
                gap_px: Some(0),
                ..CompositeNode::new(CompositeNodeKind::Col, None)
            }]
        } else {
            widget.nodes.clone()
        };
        let mut default_actions = BTreeMap::new();
        for node in &nodes {
            if let Some(ref node_id) = node.id
                && !node_id.is_empty()
                && let Some(action) = actions.get(node_id)
            {
                default_actions.insert(node_id.clone(), action.clone());
            }
        }
        (nodes, default_actions)
    } else {
        let child_kind = match widget.kind {
            WidgetKind::Button => CompositeNodeKind::Button,
            WidgetKind::Slider => CompositeNodeKind::Slider,
            WidgetKind::Gauge => CompositeNodeKind::Bar,
            WidgetKind::Clock | WidgetKind::MediaCard => CompositeNodeKind::Label,
            WidgetKind::Composite => unreachable!(),
        };
        let child_id = if widget.id.trim().is_empty() {
            "widget_1".to_owned()
        } else {
            widget.id.clone()
        };
        let root = CompositeNode {
            pad_px: Some(0),
            gap_px: Some(0),
            ..CompositeNode::new(CompositeNodeKind::Col, None)
        };
        let child = CompositeNode {
            id: Some(child_id.clone()),
            text: (!widget.label.is_empty()).then(|| widget.label.clone()),
            active_label: widget.active_label.clone(),
            bg_rgb,
            fg_rgb,
            active_bg_rgb: widget.active_bg_rgb.map(|c| c & MAX_RGB_COLOR),
            active_fg_rgb: widget.active_fg_rgb.map(|c| c & MAX_RGB_COLOR),
            border_px: widget.border_px,
            border_rgb: widget.border_rgb.map(|c| c & MAX_RGB_COLOR),
            radius_px: widget.radius_px,
            icon: widget.icon.clone(),
            active_icon: widget.active_icon.clone(),
            bind: widget.bind.clone(),
            min_value: widget.min_value,
            max_value: widget.max_value,
            value: widget.value,
            grow: Some(1),
            ..CompositeNode::new(child_kind, Some(0))
        };
        let mut default_actions = BTreeMap::new();
        if let Some(action) = actions.get(&widget.id) {
            default_actions.insert(child_id, action.clone());
        }
        (vec![root, child], default_actions)
    };

    let mut tpl = MetaWidgetTemplate {
        id,
        name,
        description: format!("Saved from Deck ({})", widget.kind.display_name()),
        default_col_span: widget.col_span.clamp(1, MAX_TEMPLATE_COL_SPAN),
        default_row_span: widget.row_span.clamp(1, MAX_TEMPLATE_ROW_SPAN),
        bg_rgb,
        fg_rgb,
        nodes,
        default_actions,
        source: MetaWidgetSource::User,
        has_builtin_default: false,
        lua_code: None,
        revision: 0,
        extra: BTreeMap::new(),
    };
    tpl.lua_code = Some(generate_lua_preview(&tpl));
    tpl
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

/// Return the ancestor index chain from root (`0`) down to `idx` inclusive (for the Studio Breadcrumb Bar).
#[must_use]
pub fn node_ancestor_path(nodes: &[CompositeNode], idx: usize) -> Vec<usize> {
    if nodes.is_empty() || idx >= nodes.len() {
        return Vec::new();
    }
    let mut path = Vec::new();
    let mut cur = idx;
    let mut guard = 0usize;
    while guard <= nodes.len() {
        path.push(cur);
        let Some(p) = nodes[cur].parent_idx else {
            break;
        };
        let Ok(pu) = usize::try_from(p) else {
            break;
        };
        if pu >= cur || pu >= nodes.len() {
            break;
        }
        cur = pu;
        guard += 1;
    }
    path.reverse();
    path
}

/// Wrap node `idx` inside a new `Row` or `Col` container (even wrapping root `0` cleanly!).
/// Enforces `MAX_NODES_PER_COMPOSITE` and `MAX_COMPOSITE_DEPTH`. Returns the new wrapper index.
pub fn wrap_node_in_container(
    nodes: &mut Vec<CompositeNode>,
    idx: usize,
    wrapper_kind: CompositeNodeKind,
) -> Result<usize, StudioTreeError> {
    if !wrapper_kind.is_container() {
        return Err(StudioTreeError::RootNotContainer);
    }
    if idx >= nodes.len() {
        return Err(StudioTreeError::InvalidNodeIndex);
    }
    if nodes.len() >= MAX_NODES_PER_COMPOSITE {
        return Err(StudioTreeError::MaxNodesReached);
    }
    let depths = compute_node_depths(nodes);
    let sub_depth = subtree_max_rel_depth(nodes, idx);
    if depths[idx] + 1 + sub_depth > MAX_COMPOSITE_DEPTH {
        return Err(StudioTreeError::MaxDepthExceeded);
    }

    let mut wrapper = CompositeNode::new(wrapper_kind, nodes[idx].parent_idx);
    wrapper.gap_px = Some(6);
    if idx == 0 {
        fn visit_from(
            old_idx: usize,
            new_parent: Option<i16>,
            nodes: &[CompositeNode],
            children: &[Vec<usize>],
            out: &mut Vec<CompositeNode>,
            visited: &mut [bool],
        ) {
            if old_idx >= nodes.len() || visited[old_idx] {
                return;
            }
            visited[old_idx] = true;
            let new_idx = out.len();
            let mut cloned = nodes[old_idx].clone();
            cloned.parent_idx = new_parent;
            out.push(cloned);
            let child_parent = i16::try_from(new_idx).ok();
            for &kid in &children[old_idx] {
                visit_from(kid, child_parent, nodes, children, out, visited);
            }
        }
        wrapper.pad_px = nodes[0].pad_px.take();
        let mut children = compute_children_map(nodes);
        let wrap_old = nodes.len();
        nodes.push(wrapper);
        children.push(vec![0]);

        let mut out = Vec::with_capacity(nodes.len());
        let mut visited = vec![false; nodes.len()];
        visit_from(wrap_old, None, nodes, &children, &mut out, &mut visited);
        *nodes = out;
        return Ok(0);
    }

    wrapper.grow = nodes[idx].grow;
    let parent_idx = nodes[idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < idx)
        .unwrap_or(0);
    let mut children = compute_children_map(nodes);
    let wrap_old = nodes.len();
    nodes.push(wrapper);
    children.push(vec![idx]);
    if let Some(slot) = children[parent_idx].iter_mut().find(|c| **c == idx) {
        *slot = wrap_old;
    } else {
        children[parent_idx].push(wrap_old);
    }
    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(old_to_new[wrap_old].unwrap_or(0))
}

/// Flip a `Row` container to `Col` or `Col` to `Row`. Returns `true` if flipped.
pub fn flip_container_direction(nodes: &mut [CompositeNode], idx: usize) -> bool {
    let Some(node) = nodes.get_mut(idx) else {
        return false;
    };
    match node.kind {
        CompositeNodeKind::Row => {
            node.kind = CompositeNodeKind::Col;
            true
        }
        CompositeNodeKind::Col => {
            node.kind = CompositeNodeKind::Row;
            true
        }
        _ => false,
    }
}

/// Unwrap a non-root container node by splicing its direct children into its parent container
/// in place. Returns the index of the first promoted child (or the parent if empty).
pub fn unwrap_container_node(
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
    if !nodes[idx].kind.is_container() {
        return Err(StudioTreeError::RootNotContainer);
    }
    let parent_idx = nodes[idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < idx)
        .unwrap_or(0);

    if let Some(ref cid) = nodes[idx].id {
        actions.remove(cid);
    }

    let mut children = compute_children_map(nodes);
    let promoted = std::mem::take(&mut children[idx]);
    let first_promoted = promoted.first().copied();
    if let Some(pos) = children[parent_idx].iter().position(|&c| c == idx) {
        children[parent_idx].splice(pos..=pos, promoted);
    }
    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(first_promoted
        .and_then(|o| old_to_new[o])
        .or_else(|| old_to_new[parent_idx])
        .unwrap_or(0))
}

/// Duplicate a non-root node (and its entire subtree) right after itself in its parent container,
/// assigning unique sub-node IDs and cloning any bound `default_actions`.
pub fn duplicate_node_subtree(
    nodes: &mut Vec<CompositeNode>,
    actions: &mut BTreeMap<String, serde_json::Value>,
    idx: usize,
) -> Result<usize, StudioTreeError> {
    fn collect_ordered(idx: usize, children: &[Vec<usize>], out: &mut Vec<usize>) {
        out.push(idx);
        for &kid in &children[idx] {
            collect_ordered(kid, children, out);
        }
    }

    if idx >= nodes.len() {
        return Err(StudioTreeError::InvalidNodeIndex);
    }
    if idx == 0 {
        return Err(StudioTreeError::CannotMoveRoot);
    }
    let mut children = compute_children_map(nodes);
    let mut subtree_indices = Vec::new();
    collect_ordered(idx, &children, &mut subtree_indices);

    if nodes.len() + subtree_indices.len() > MAX_NODES_PER_COMPOSITE {
        return Err(StudioTreeError::MaxNodesReached);
    }

    let parent_idx = nodes[idx]
        .parent_idx
        .and_then(|p| usize::try_from(p).ok())
        .filter(|&p| p < idx)
        .unwrap_or(0);

    let mut used_ids: HashSet<String> = nodes.iter().filter_map(|n| n.id.clone()).collect();
    let mut old_to_dup: BTreeMap<usize, usize> = BTreeMap::new();

    for &orig in &subtree_indices {
        let mut cloned = nodes[orig].clone();
        if let Some(ref orig_id) = cloned.id {
            let new_id = allocate_unique_scene_id(orig_id, &mut used_ids);
            if let Some(act) = actions.get(orig_id).cloned() {
                actions.insert(new_id.clone(), act);
            }
            cloned.id = Some(new_id);
        }
        let dup_idx = nodes.len();
        nodes.push(cloned);
        children.push(Vec::new());
        old_to_dup.insert(orig, dup_idx);
    }

    for &orig in &subtree_indices {
        let dup_idx = old_to_dup[&orig];
        let orig_kids = children[orig].clone();
        for kid in orig_kids {
            if let Some(&dup_kid) = old_to_dup.get(&kid) {
                children[dup_idx].push(dup_kid);
            }
        }
    }

    let dup_root = old_to_dup[&idx];
    if let Some(pos) = children[parent_idx].iter().position(|&c| c == idx) {
        children[parent_idx].insert(pos + 1, dup_root);
    } else {
        children[parent_idx].push(dup_root);
    }

    let (rebuilt, old_to_new) = rebuild_preorder(nodes, &children);
    *nodes = rebuilt;
    Ok(old_to_new[dup_root].unwrap_or(0))
}

/// Exact LVGL hardware pixel constants (`firmware/openplaten`: 48px chrome, 12px pad, 10px gap).
pub const HW_CHROME_H_PX: f32 = 48.0;
pub const HW_GRID_PAD_PX: f32 = 12.0;
pub const HW_GRID_GAP_PX: f32 = 10.0;

/// Compute the real hardware card pixel dimensions `(width_px, height_px)` on the target panel
/// (`screen_w × screen_h`) for a `(col_span, row_span)` widget inside a `(cols, rows)` tab grid.
#[must_use]
pub fn compute_real_card_pixels(
    screen_w: u16,
    screen_h: u16,
    cols: u8,
    rows: u8,
    col_span: u8,
    row_span: u8,
) -> (u16, u16) {
    let sw = f32::from(screen_w.max(160));
    let sh = f32::from(screen_h.max(120));
    let c = f32::from(cols.max(1));
    let r = f32::from(rows.max(1));
    let cs = f32::from(col_span.clamp(1, cols.max(1)));
    let rs = f32::from(row_span.clamp(1, rows.max(1)));

    let grid_w = (sw - HW_GRID_PAD_PX * 2.0).max(16.0);
    let grid_h = (sh - HW_CHROME_H_PX - HW_GRID_PAD_PX * 2.0).max(16.0);
    let cell_w = ((grid_w - HW_GRID_GAP_PX * (c - 1.0)) / c).max(8.0);
    let cell_h = ((grid_h - HW_GRID_GAP_PX * (r - 1.0)) / r).max(8.0);

    let card_w = (cell_w * cs + HW_GRID_GAP_PX * (cs - 1.0)).round().max(8.0);
    let card_h = (cell_h * rs + HW_GRID_GAP_PX * (rs - 1.0)).round().max(8.0);
    (card_w as u16, card_h as u16)
}

/// Detect whether fixed `w_px`/`h_px` + padding/gap budgets in `nodes` exceed `(card_w_px, card_h_px)`.
/// Returns a concise human-readable warning string if overflow is detected.
#[must_use]
pub fn detect_card_overflow(
    nodes: &[CompositeNode],
    card_width_px: u16,
    card_height_px: u16,
) -> Option<String> {
    fn min_size(nodes: &[CompositeNode], children: &[Vec<usize>], idx: usize) -> (u32, u32) {
        let n = &nodes[idx];
        let pad_x = u32::from(n.pad_x_px.map(u16::from).or(n.pad_px).unwrap_or(0)) * 2;
        let pad_y = u32::from(n.pad_y_px.map(u16::from).or(n.pad_px).unwrap_or(0)) * 2;
        let gap = u32::from(n.gap_px.unwrap_or(0));
        let explicit_w = u32::from(n.w_px.unwrap_or(0));
        let explicit_h = u32::from(n.h_px.unwrap_or(0));

        match n.kind {
            CompositeNodeKind::Row => {
                let mut sum_w = 0u32;
                let mut max_h = 0u32;
                for (i, &kid) in children[idx].iter().enumerate() {
                    let (kw, kh) = min_size(nodes, children, kid);
                    sum_w = sum_w.saturating_add(kw);
                    if i > 0 {
                        sum_w = sum_w.saturating_add(gap);
                    }
                    max_h = max_h.max(kh);
                }
                (
                    explicit_w.max(sum_w.saturating_add(pad_x)),
                    explicit_h.max(max_h.saturating_add(pad_y)),
                )
            }
            CompositeNodeKind::Col => {
                let mut max_w = 0u32;
                let mut sum_h = 0u32;
                for (i, &kid) in children[idx].iter().enumerate() {
                    let (kw, kh) = min_size(nodes, children, kid);
                    max_w = max_w.max(kw);
                    sum_h = sum_h.saturating_add(kh);
                    if i > 0 {
                        sum_h = sum_h.saturating_add(gap);
                    }
                }
                (
                    explicit_w.max(max_w.saturating_add(pad_x)),
                    explicit_h.max(sum_h.saturating_add(pad_y)),
                )
            }
            _ => {
                let sq_w = if n.square == Some(true) {
                    explicit_w.max(explicit_h)
                } else {
                    explicit_w
                };
                let sq_h = if n.square == Some(true) {
                    explicit_w.max(explicit_h)
                } else {
                    explicit_h
                };
                (sq_w, sq_h)
            }
        }
    }

    if nodes.is_empty() {
        return None;
    }
    let children = compute_children_map(nodes);

    let (req_w, req_h) = min_size(nodes, &children, 0);
    let over_w = req_w > u32::from(card_width_px);
    let over_h = req_h > u32::from(card_height_px);
    match (over_w, over_h) {
        (true, true) => Some(format!(
            "Fixed size {req_w}×{req_h}px exceeds {card_width_px}×{card_height_px}px card"
        )),
        (true, false) => Some(format!(
            "Fixed width {req_w}px exceeds {card_width_px}px card width"
        )),
        (false, true) => Some(format!(
            "Fixed height {req_h}px exceeds {card_height_px}px card height"
        )),
        (false, false) => None,
    }
}

/// Inspect interactive `Button` / `Slider` nodes and report warnings for missing `id` or missing action.
#[must_use]
pub fn find_node_action_warnings(
    nodes: &[CompositeNode],
    actions: &BTreeMap<String, serde_json::Value>,
) -> Vec<(usize, &'static str)> {
    let mut warnings = Vec::new();
    for (idx, n) in nodes.iter().enumerate() {
        if matches!(
            n.kind,
            CompositeNodeKind::Button | CompositeNodeKind::Slider
        ) {
            match n.id.as_deref() {
                None | Some("") => warnings.push((idx, "Missing ID")),
                Some(id) if !actions.contains_key(id) && n.bind.is_none() => {
                    warnings.push((idx, "No action"));
                }
                _ => {}
            }
        }
    }
    warnings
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

/// Clamp node spacing / grow / dimension fields cleanly within `openplaten-hub` bounds.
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

#[allow(clippy::too_many_lines)]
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

    // Wire default_actions ONLY for sub-node IDs present in this template (skip orphaned/unmapped keys).
    for (action_key, action_val) in &tpl.default_actions {
        if let Some(mapped_key) = id_remap.get(action_key) {
            scene.actions.insert(mapped_key.clone(), action_val.clone());
        }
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
        bind: None,
        radius_px: None,
        border_px: None,
        border_rgb: None,
        nodes: inst_nodes,
        template_id: Some(tpl.id.clone()),
        template_revision: Some(tpl.revision),
        template_node_ids: id_remap,
        extra: BTreeMap::new(),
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

/// Pre-computed LVGL-faithful hardware pixel slot size `(w, h)` for a composite node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeSlotSize {
    pub w: f32,
    pub h: f32,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy)]
struct ParentCtx<'a> {
    parent_is_row: bool,
    parent_align_cross: Option<&'a str>,
    parent_has_w: bool,
    parent_has_h: bool,
    has_growing_child: bool,
}

fn compute_container_has_growing_child(
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
) -> Vec<bool> {
    children
        .iter()
        .map(|kids| kids.iter().any(|&k| nodes[k].grow.unwrap_or(0) > 0))
        .collect()
}

fn node_resolved_pads(node: &CompositeNode) -> (f32, f32) {
    match node.kind {
        CompositeNodeKind::Button => {
            let def_x = node.pad_px.filter(|&p| p > 0).map_or(10.0, f32::from);
            let def_y = node.pad_px.filter(|&p| p > 0).map_or(6.0, f32::from);
            (
                node.pad_x_px.map_or(def_x, f32::from),
                node.pad_y_px.map_or(def_y, f32::from),
            )
        }
        CompositeNodeKind::Label if node.bg_rgb.is_some() => {
            let def_x = node.pad_px.filter(|&p| p > 0).map_or(6.0, f32::from);
            let def_y = node.pad_px.filter(|&p| p > 0).map_or(2.0, f32::from);
            (
                node.pad_x_px.map_or(def_x, f32::from),
                node.pad_y_px.map_or(def_y, f32::from),
            )
        }
        _ => {
            let base = node.pad_px.map_or(0.0, f32::from);
            (
                node.pad_x_px.map_or(base, f32::from),
                node.pad_y_px.map_or(base, f32::from),
            )
        }
    }
}

fn node_resolved_border(node: &CompositeNode) -> f32 {
    match node.kind {
        CompositeNodeKind::Button => node.border_px.map_or(1.0, f32::from),
        _ => {
            if let Some(b) = node.border_px {
                f32::from(b)
            } else if node.border_rgb.is_some() {
                1.0
            } else {
                0.0
            }
        }
    }
}

fn should_stretch_cross(node: &CompositeNode, pctx: ParentCtx<'_>) -> bool {
    let base_stretch = matches!(pctx.parent_align_cross, None | Some("center" | "stretch"));
    let is_square = node.square == Some(true);
    match node.kind {
        CompositeNodeKind::Row | CompositeNodeKind::Col => {
            let cross_needs_grow = pctx.has_growing_child
                && ((pctx.parent_is_row && node.kind == CompositeNodeKind::Col)
                    || (!pctx.parent_is_row && node.kind == CompositeNodeKind::Row));
            base_stretch || cross_needs_grow || is_square
        }
        CompositeNodeKind::Button => base_stretch || is_square,
        CompositeNodeKind::Label => !pctx.parent_is_row,
        CompositeNodeKind::Bar | CompositeNodeKind::Slider => {
            if node.vertical.unwrap_or(false) {
                pctx.parent_is_row
            } else {
                !pctx.parent_is_row
            }
        }
        CompositeNodeKind::Image => {
            let has_box = node.bg_rgb.is_some() || node.image_fit.as_deref() == Some("cover");
            if has_box {
                base_stretch || is_square || node.grow.unwrap_or(0) > 0
            } else {
                node.grow.unwrap_or(0) > 0
                    || is_square
                    || pctx.parent_align_cross == Some("stretch")
            }
        }
        CompositeNodeKind::Spacer => false,
    }
}

#[allow(clippy::too_many_lines)]
fn estimate_node_fixed_dims(
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
    idx: usize,
    parent_is_row: bool,
) -> (f32, f32) {
    let n = &nodes[idx];
    let (pad_x, pad_y) = node_resolved_pads(n);
    let border = node_resolved_border(n);

    match n.kind {
        CompositeNodeKind::Row | CompositeNodeKind::Col => {
            let is_row = n.kind == CompositeNodeKind::Row;
            let gap = f32::from(n.gap_px.unwrap_or(0));
            let mut sum_w = 0.0_f32;
            let mut max_w = 0.0_f32;
            let mut sum_h = 0.0_f32;
            let mut max_h = 0.0_f32;

            for (i, &kid) in children[idx].iter().enumerate() {
                let (kw, kh) = estimate_node_fixed_dims(nodes, children, kid, is_row);
                if is_row {
                    if i > 0 {
                        sum_w += gap;
                    }
                    sum_w += kw;
                    max_h = max_h.max(kh);
                } else {
                    max_w = max_w.max(kw);
                    if i > 0 {
                        sum_h += gap;
                    }
                    sum_h += kh;
                }
            }

            let content_w = (if is_row { sum_w } else { max_w }) + 2.0 * pad_x + 2.0 * border;
            let content_h = (if is_row { max_h } else { sum_h }) + 2.0 * pad_y + 2.0 * border;
            (
                n.w_px.filter(|&v| v > 0).map_or(content_w, f32::from),
                n.h_px.filter(|&v| v > 0).map_or(content_h, f32::from),
            )
        }
        CompositeNodeKind::Label => {
            let fs = f32::from(n.font_size.filter(|&s| s > 0).unwrap_or(16));
            let lines = if n.max_lines == Some(2) { 2.0 } else { 1.0 };
            let est_h = (fs * 1.25 * lines) + 2.0 * pad_y + 2.0 * border + 4.0;
            let chars = n.text.as_deref().map_or(0, |s| s.chars().count()) as f32;
            let est_w = (chars * fs * 0.6) + 2.0 * pad_x + 2.0 * border;
            (
                n.w_px.filter(|&v| v > 0).map_or(est_w, f32::from),
                n.h_px.filter(|&v| v > 0).map_or(est_h, f32::from),
            )
        }
        CompositeNodeKind::Button => {
            let fs = f32::from(n.font_size.filter(|&s| s > 0).unwrap_or(16));
            let chars = n.text.as_deref().map_or(0, |s| s.chars().count()) as f32;
            let icon_sz = n
                .icon
                .as_ref()
                .map_or(0.0, |ic| f32::from(ic.size_px.unwrap_or(20)));
            let gap = if chars > 0.0 && icon_sz > 0.0 {
                f32::from(n.gap_px.unwrap_or(6))
            } else {
                0.0
            };
            let est_w = (chars * fs * 0.6) + icon_sz + gap + 2.0 * pad_x + 2.0 * border;
            let est_h = if !parent_is_row && n.grow.unwrap_or(0) == 0 && n.h_px.unwrap_or(0) == 0 {
                38.0
            } else {
                (fs * 1.25).max(icon_sz) + 2.0 * pad_y + 2.0 * border
            };
            (
                n.w_px.filter(|&v| v > 0).map_or(est_w, f32::from),
                n.h_px.filter(|&v| v > 0).map_or(est_h, f32::from),
            )
        }
        CompositeNodeKind::Bar => {
            if n.vertical.unwrap_or(false) {
                (
                    f32::from(n.w_px.filter(|&v| v > 0).unwrap_or(14)),
                    f32::from(n.h_px.filter(|&v| v > 0).unwrap_or(80)),
                )
            } else {
                (
                    f32::from(n.w_px.filter(|&v| v > 0).unwrap_or(120)),
                    f32::from(n.h_px.filter(|&v| v > 0).unwrap_or(14)),
                )
            }
        }
        CompositeNodeKind::Slider => {
            if n.vertical.unwrap_or(false) {
                (
                    f32::from(n.w_px.filter(|&v| v > 0).unwrap_or(18)) + 12.0,
                    f32::from(n.h_px.filter(|&v| v > 0).unwrap_or(120)).max(44.0),
                )
            } else {
                (
                    f32::from(n.w_px.filter(|&v| v > 0).unwrap_or(140)).max(44.0),
                    f32::from(n.h_px.filter(|&v| v > 0).unwrap_or(16)) + 12.0,
                )
            }
        }
        CompositeNodeKind::Image => {
            let fallback = n
                .icon
                .as_ref()
                .map_or(24.0, |ic| f32::from(ic.size_px.unwrap_or(24)));
            if n.square == Some(true) {
                let side = n
                    .w_px
                    .filter(|&v| v > 0)
                    .or_else(|| n.h_px.filter(|&v| v > 0))
                    .map_or(fallback, f32::from);
                (side, side)
            } else {
                (
                    n.w_px.filter(|&v| v > 0).map_or(fallback, f32::from),
                    n.h_px.filter(|&v| v > 0).map_or(fallback, f32::from),
                )
            }
        }
        CompositeNodeKind::Spacer => (
            f32::from(n.w_px.unwrap_or(0)),
            f32::from(n.h_px.unwrap_or(0)),
        ),
    }
}

/// Pre-compute LVGL-faithful hardware pixel slot sizes `(w, h)` for every node in `nodes`
/// given the card's real hardware dimensions `(card_width_px, card_height_px)`.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn compute_composite_slot_sizes(
    nodes: &[CompositeNode],
    card_width_px: f32,
    card_height_px: f32,
) -> Vec<NodeSlotSize> {
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn solve_container(
        nodes: &[CompositeNode],
        children: &[Vec<usize>],
        has_growing_child: &[bool],
        idx: usize,
        avail_w: f32,
        avail_h: f32,
        has_w: bool,
        has_h: bool,
        out: &mut [NodeSlotSize],
    ) {
        let node = &nodes[idx];
        if !node.kind.is_container() {
            return;
        }
        let (pad_x, pad_y) = node_resolved_pads(node);
        let border = node_resolved_border(node);
        let inner_w = (avail_w - 2.0 * pad_x - 2.0 * border).max(0.0);
        let inner_h = (avail_h - 2.0 * pad_y - 2.0 * border).max(0.0);
        let is_row = node.kind == CompositeNodeKind::Row;
        let kids = &children[idx];
        let gap = f32::from(node.gap_px.unwrap_or(0));
        let total_gaps = if kids.len() > 1 {
            gap * (kids.len() - 1) as f32
        } else {
            0.0
        };

        let mut total_grow = 0u32;
        let mut fixed_sum = 0.0_f32;
        for &kid in kids {
            let g = nodes[kid].grow.unwrap_or(0);
            if g > 0 {
                total_grow += u32::from(g);
            } else {
                let (ew, eh) = estimate_node_fixed_dims(nodes, children, kid, is_row);
                fixed_sum += if is_row { ew } else { eh };
            }
        }

        let avail_main = if is_row { inner_w } else { inner_h };
        let avail_cross = if is_row { inner_h } else { inner_w };
        let remaining = (avail_main - total_gaps - fixed_sum).max(0.0);

        for &kid in kids {
            let kn = &nodes[kid];
            let g = kn.grow.unwrap_or(0);
            let (est_w, est_h) = estimate_node_fixed_dims(nodes, children, kid, is_row);
            let kid_main = if g > 0 && total_grow > 0 {
                remaining * (f32::from(g) / total_grow as f32)
            } else if is_row {
                est_w
            } else {
                est_h
            };

            let pctx = ParentCtx {
                parent_is_row: is_row,
                parent_align_cross: node.align_cross.as_deref(),
                parent_has_w: has_w,
                parent_has_h: has_h,
                has_growing_child: has_growing_child[kid],
            };
            let stretch_cross = should_stretch_cross(kn, pctx);

            let (kid_w, kid_h, kid_has_w, kid_has_h) = if is_row {
                let kh_explicit = kn.h_px.unwrap_or(0) > 0
                    || (kn.square == Some(true) && kn.w_px.unwrap_or(0) > 0)
                    || (matches!(kn.kind, CompositeNodeKind::Bar | CompositeNodeKind::Slider)
                        && !kn.vertical.unwrap_or(false));
                let (kh, height_definite) = if kh_explicit {
                    (est_h, true)
                } else if stretch_cross && has_h {
                    (avail_cross, true)
                } else {
                    (est_h, false)
                };
                let width_definite = if g > 0 {
                    has_w
                } else {
                    kn.w_px.unwrap_or(0) > 0
                };
                (kid_main, kh, width_definite, height_definite)
            } else {
                let kw_explicit = kn.w_px.unwrap_or(0) > 0
                    || (kn.square == Some(true) && kn.h_px.unwrap_or(0) > 0)
                    || (matches!(kn.kind, CompositeNodeKind::Bar | CompositeNodeKind::Slider)
                        && kn.vertical.unwrap_or(false));
                let (kw, width_definite) = if kw_explicit {
                    (est_w, true)
                } else if stretch_cross && has_w {
                    (avail_cross, true)
                } else {
                    (est_w, false)
                };
                let height_definite = if g > 0 {
                    has_h
                } else {
                    kn.h_px.unwrap_or(0) > 0
                };
                (kw, kid_main, width_definite, height_definite)
            };

            if kn.square == Some(true) && kn.w_px.unwrap_or(0) == 0 && kn.h_px.unwrap_or(0) == 0 {
                let side = kid_w.min(kid_h).max(16.0);
                out[kid] = NodeSlotSize { w: side, h: side };
                solve_container(
                    nodes,
                    children,
                    has_growing_child,
                    kid,
                    side,
                    side,
                    true,
                    true,
                    out,
                );
            } else {
                out[kid] = NodeSlotSize { w: kid_w, h: kid_h };
                solve_container(
                    nodes,
                    children,
                    has_growing_child,
                    kid,
                    kid_w,
                    kid_h,
                    kid_has_w,
                    kid_has_h,
                    out,
                );
            }
        }
    }

    if nodes.is_empty() {
        return Vec::new();
    }
    let children = compute_children_map(nodes);
    let has_growing_child = compute_container_has_growing_child(nodes, &children);
    let mut out = vec![NodeSlotSize { w: 0.0, h: 0.0 }; nodes.len()];

    let root = &nodes[0];
    let mut root_w = root
        .w_px
        .filter(|&v| v > 0)
        .map_or_else(|| card_width_px.max(0.0), f32::from);
    let mut root_h = root
        .h_px
        .filter(|&v| v > 0)
        .map_or_else(|| card_height_px.max(0.0), f32::from);
    if root.square == Some(true) && root.w_px.unwrap_or(0) == 0 && root.h_px.unwrap_or(0) == 0 {
        let side = root_w.min(root_h).max(16.0);
        root_w = side;
        root_h = side;
    }
    out[0] = NodeSlotSize {
        w: root_w,
        h: root_h,
    };
    solve_container(
        nodes,
        &children,
        &has_growing_child,
        0,
        root_w,
        root_h,
        true,
        true,
        &mut out,
    );
    out
}

fn child_container_has_axes(
    node: &CompositeNode,
    is_root: bool,
    parent_ctx: Option<ParentCtx<'_>>,
) -> (bool, bool) {
    if is_root {
        return (true, true);
    }
    let Some(pctx) = parent_ctx else {
        return (true, true);
    };
    let stretch_cross = should_stretch_cross(node, pctx);
    if pctx.parent_is_row {
        let has_w = if node.grow.unwrap_or(0) > 0 {
            pctx.parent_has_w
        } else {
            node.w_px.unwrap_or(0) > 0
        };
        let has_h = node.h_px.unwrap_or(0) > 0 || (stretch_cross && pctx.parent_has_h);
        (has_w, has_h)
    } else {
        let has_w = node.w_px.unwrap_or(0) > 0 || (stretch_cross && pctx.parent_has_w);
        let has_h = if node.grow.unwrap_or(0) > 0 {
            pctx.parent_has_h
        } else {
            node.h_px.unwrap_or(0) > 0
        };
        (has_w, has_h)
    }
}

fn build_square_image_slot_wrapper(
    node: &CompositeNode,
    is_root: bool,
    parent_ctx: Option<ParentCtx<'_>>,
) -> Div {
    let mut wrap = div()
        .overflow_hidden()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .flex()
        .items_center()
        .justify_center();
    if is_root {
        wrap = wrap.size_full();
    } else {
        if let Some(g) = node.grow
            && g > 0
        {
            wrap = wrap.flex_grow(f32::from(g)).flex_basis(px(0.0));
        }
        if let Some(pctx) = parent_ctx {
            if !pctx.parent_is_row && pctx.parent_has_w {
                wrap = wrap.w_full();
            } else if pctx.parent_is_row && pctx.parent_has_h {
                wrap = wrap.h_full();
            }
        }
    }
    wrap
}

/// Live preview context optionally threaded into composite tree rendering when Live Data is toggled on.
#[derive(Clone, Copy)]
pub struct LivePreviewContext<'a> {
    pub live: &'a LiveStateSnapshot,
    pub device: Option<&'a DeviceSnapshot>,
}

/// Render a composite node tree natively in GPUI flexbox (non-interactive, used inside Deck Preview).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn render_composite_tree_readonly(
    nodes: &[CompositeNode],
    card_width_px: f32,
    card_height_px: f32,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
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
    let has_growing_child = compute_container_has_growing_child(nodes, &children);
    let slots = compute_composite_slot_sizes(nodes, card_width_px, card_height_px);
    div()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(render_node_readonly(
            nodes,
            &children,
            &has_growing_child,
            &slots,
            0,
            None,
            scale,
            default_fg,
            preview_active,
            live_ctx,
            asset_source,
        ))
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_node_readonly(
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
    has_growing_child: &[bool],
    slots: &[NodeSlotSize],
    idx: usize,
    parent_ctx: Option<ParentCtx<'_>>,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
    asset_source: &HubIconAssetSource,
) -> Div {
    let node = &nodes[idx];
    let node_active = effective_node_is_active(node, preview_active, live_ctx);

    if node.kind == CompositeNodeKind::Image
        && node.square == Some(true)
        && node.w_px.unwrap_or(0) == 0
        && node.h_px.unwrap_or(0) == 0
    {
        let side = slots.get(idx).map_or(24.0, |s| s.w.min(s.h)).max(16.0);
        let side_px = (side * scale.clamp(0.25, 2.0)).max(12.0);
        let slot_wrap = build_square_image_slot_wrapper(node, idx == 0, parent_ctx);
        let img_box = decorate_image_node(
            div()
                .w(px(side_px))
                .h(px(side_px))
                .flex_shrink_0()
                .overflow_hidden(),
            node,
            scale,
            default_fg,
            node_active,
            live_ctx,
            asset_source,
            Some(side),
        );
        return slot_wrap.child(img_box);
    }

    let mut el = apply_node_layout_styles(div(), node, idx == 0, parent_ctx, scale);
    let eff_bg = effective_node_bg(node, node_active);

    match node.kind {
        CompositeNodeKind::Row => {
            el = apply_container_alignment(el.flex().flex_row(), node);
            if let Some(bg) = eff_bg {
                el = el.bg(rgb(bg & MAX_RGB_COLOR));
            }
            el = apply_node_border_and_radius(el, node, scale, eff_bg.is_some());
            let (self_has_w, self_has_h) = child_container_has_axes(node, idx == 0, parent_ctx);
            for &kid in &children[idx] {
                let kid_pctx = ParentCtx {
                    parent_is_row: true,
                    parent_align_cross: node.align_cross.as_deref(),
                    parent_has_w: self_has_w,
                    parent_has_h: self_has_h,
                    has_growing_child: has_growing_child[kid],
                };
                el = el.child(render_node_readonly(
                    nodes,
                    children,
                    has_growing_child,
                    slots,
                    kid,
                    Some(kid_pctx),
                    scale,
                    default_fg,
                    preview_active,
                    live_ctx,
                    asset_source,
                ));
            }
        }
        CompositeNodeKind::Col => {
            el = apply_container_alignment(el.flex().flex_col(), node);
            if let Some(bg) = eff_bg {
                el = el.bg(rgb(bg & MAX_RGB_COLOR));
            }
            el = apply_node_border_and_radius(el, node, scale, eff_bg.is_some());
            let (self_has_w, self_has_h) = child_container_has_axes(node, idx == 0, parent_ctx);
            for &kid in &children[idx] {
                let kid_pctx = ParentCtx {
                    parent_is_row: false,
                    parent_align_cross: node.align_cross.as_deref(),
                    parent_has_w: self_has_w,
                    parent_has_h: self_has_h,
                    has_growing_child: has_growing_child[kid],
                };
                el = el.child(render_node_readonly(
                    nodes,
                    children,
                    has_growing_child,
                    slots,
                    kid,
                    Some(kid_pctx),
                    scale,
                    default_fg,
                    preview_active,
                    live_ctx,
                    asset_source,
                ));
            }
        }
        CompositeNodeKind::Button => {
            el = decorate_button_node(
                el,
                node,
                scale,
                default_fg,
                node_active,
                live_ctx,
                asset_source,
            );
        }
        CompositeNodeKind::Slider => {
            el = decorate_slider_node(el, node, parent_ctx, scale, node_active, live_ctx);
        }
        CompositeNodeKind::Label => {
            el = decorate_label_node(
                el,
                node,
                scale,
                default_fg,
                node_active,
                live_ctx,
                asset_source,
            );
        }
        CompositeNodeKind::Image => {
            el = decorate_image_node(
                el,
                node,
                scale,
                default_fg,
                node_active,
                live_ctx,
                asset_source,
                None,
            );
        }
        CompositeNodeKind::Bar => {
            el = decorate_bar_node(el, node, parent_ctx, scale, node_active, live_ctx);
        }
        CompositeNodeKind::Spacer => {
            el = el.min_w(px(2.0)).min_h(px(2.0));
        }
    }

    el
}

/// Reset custom visual styling overrides on `node` back to clean defaults.
pub const fn reset_node_styling(node: &mut CompositeNode) {
    node.bg_rgb = None;
    node.fg_rgb = None;
    node.border_rgb = None;
    node.border_px = None;
    node.radius_px = None;
    node.active_bg_rgb = None;
    node.active_fg_rgb = None;
    node.pad_x_px = None;
    node.pad_y_px = None;
}

/// Callback bundle for Studio Canvas interactive click, right-click context menu, and drag-and-drop operations.
pub struct StudioCanvasCallbacks<V: 'static> {
    pub select: fn(usize, &mut V, &mut Context<V>),
    pub context_menu: fn(usize, Point<Pixels>, &mut V, &mut Context<V>),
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
    card_width_px: f32,
    card_height_px: f32,
    scale: f32,
    default_fg: u32,
    selected_idx: usize,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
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
    let has_growing_child = compute_container_has_growing_child(nodes, &children);
    let slots = compute_composite_slot_sizes(nodes, card_width_px, card_height_px);
    div()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(render_node_interactive(
            nodes,
            &children,
            &has_growing_child,
            &slots,
            0,
            None,
            scale,
            default_fg,
            selected_idx,
            preview_active,
            live_ctx,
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
    has_growing_child: &[bool],
    slots: &[NodeSlotSize],
    idx: usize,
    parent_ctx: Option<ParentCtx<'_>>,
    scale: f32,
    default_fg: u32,
    selected_idx: usize,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
    asset_source: &HubIconAssetSource,
    callbacks: StudioCanvasCallbacks<V>,
    cx: &mut Context<V>,
) -> AnyElement {
    let node = &nodes[idx];
    let is_selected = idx == selected_idx;
    let node_active = effective_node_is_active(node, preview_active, live_ctx);
    let eff_bg = effective_node_bg(node, node_active);

    let is_square_flex_image = node.kind == CompositeNodeKind::Image
        && node.square == Some(true)
        && node.w_px.unwrap_or(0) == 0
        && node.h_px.unwrap_or(0) == 0;

    let base = if is_square_flex_image {
        let side = slots.get(idx).map_or(24.0, |s| s.w.min(s.h)).max(16.0);
        let side_px = (side * scale.clamp(0.25, 2.0)).max(12.0);
        let mut img_box = decorate_image_node(
            div()
                .w(px(side_px))
                .h(px(side_px))
                .flex_shrink_0()
                .overflow_hidden(),
            node,
            scale,
            default_fg,
            node_active,
            live_ctx,
            asset_source,
            Some(side),
        );
        if is_selected {
            img_box = img_box.border_2().border_color(rgb(COMPOSITE_ACCENT));
        }
        build_square_image_slot_wrapper(node, idx == 0, parent_ctx)
            .cursor_pointer()
            .child(img_box)
    } else {
        let mut base =
            apply_node_layout_styles(div(), node, idx == 0, parent_ctx, scale).cursor_pointer();

        match node.kind {
            CompositeNodeKind::Row => {
                base = apply_container_alignment(base.flex().flex_row(), node);
                if let Some(bg) = eff_bg {
                    base = base.bg(rgb(bg & MAX_RGB_COLOR));
                }
                base = apply_node_border_and_radius(base, node, scale, eff_bg.is_some());
                if is_selected {
                    base = base
                        .border_2()
                        .border_color(rgb(COMPOSITE_ACCENT))
                        .bg(rgba(0x38bd_f816));
                }
                let (self_has_w, self_has_h) = child_container_has_axes(node, idx == 0, parent_ctx);
                for &kid in &children[idx] {
                    let kid_pctx = ParentCtx {
                        parent_is_row: true,
                        parent_align_cross: node.align_cross.as_deref(),
                        parent_has_w: self_has_w,
                        parent_has_h: self_has_h,
                        has_growing_child: has_growing_child[kid],
                    };
                    base = base.child(render_node_interactive(
                        nodes,
                        children,
                        has_growing_child,
                        slots,
                        kid,
                        Some(kid_pctx),
                        scale,
                        default_fg,
                        selected_idx,
                        preview_active,
                        live_ctx,
                        asset_source,
                        callbacks,
                        cx,
                    ));
                }
            }
            CompositeNodeKind::Col => {
                base = apply_container_alignment(base.flex().flex_col(), node);
                if let Some(bg) = eff_bg {
                    base = base.bg(rgb(bg & MAX_RGB_COLOR));
                }
                base = apply_node_border_and_radius(base, node, scale, eff_bg.is_some());
                if is_selected {
                    base = base
                        .border_2()
                        .border_color(rgb(COMPOSITE_ACCENT))
                        .bg(rgba(0x38bd_f816));
                }
                let (self_has_w, self_has_h) = child_container_has_axes(node, idx == 0, parent_ctx);
                for &kid in &children[idx] {
                    let kid_pctx = ParentCtx {
                        parent_is_row: false,
                        parent_align_cross: node.align_cross.as_deref(),
                        parent_has_w: self_has_w,
                        parent_has_h: self_has_h,
                        has_growing_child: has_growing_child[kid],
                    };
                    base = base.child(render_node_interactive(
                        nodes,
                        children,
                        has_growing_child,
                        slots,
                        kid,
                        Some(kid_pctx),
                        scale,
                        default_fg,
                        selected_idx,
                        preview_active,
                        live_ctx,
                        asset_source,
                        callbacks,
                        cx,
                    ));
                }
            }
            CompositeNodeKind::Button => {
                base = decorate_button_node(
                    base,
                    node,
                    scale,
                    default_fg,
                    node_active,
                    live_ctx,
                    asset_source,
                );
                if is_selected {
                    base = base.border_2().border_color(rgb(COMPOSITE_ACCENT));
                }
            }
            CompositeNodeKind::Slider => {
                base = decorate_slider_node(base, node, parent_ctx, scale, node_active, live_ctx);
                if is_selected {
                    base = base
                        .rounded_md()
                        .border_2()
                        .border_color(rgb(COMPOSITE_ACCENT))
                        .bg(rgba(0x38bd_f818));
                }
            }
            CompositeNodeKind::Label => {
                base = decorate_label_node(
                    base,
                    node,
                    scale,
                    default_fg,
                    node_active,
                    live_ctx,
                    asset_source,
                );
                if is_selected {
                    base = base
                        .rounded_sm()
                        .border_1()
                        .border_color(rgb(COMPOSITE_ACCENT))
                        .bg(rgba(0x38bd_f820));
                }
            }
            CompositeNodeKind::Image => {
                base = decorate_image_node(
                    base,
                    node,
                    scale,
                    default_fg,
                    node_active,
                    live_ctx,
                    asset_source,
                    None,
                );
                if is_selected {
                    base = base.border_2().border_color(rgb(COMPOSITE_ACCENT));
                }
            }
            CompositeNodeKind::Bar => {
                base = decorate_bar_node(base, node, parent_ctx, scale, node_active, live_ctx);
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
        base
    };

    let mut interactive = base
        .id(("studio-preview-node", idx))
        .on_click(cx.listener(move |view, _, _, cx| {
            cx.stop_propagation();
            (callbacks.select)(idx, view, cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |view, ev: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                (callbacks.context_menu)(idx, ev.position, view, cx);
            }),
        )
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

fn effective_node_is_active(
    node: &CompositeNode,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
) -> bool {
    if preview_active {
        return true;
    }
    if let (Some(ctx), Some(bind)) = (live_ctx, node.bind.as_deref())
        && let Some(is_act) = resolve_live_binding_active(bind, ctx.live)
    {
        return is_act;
    }
    false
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

fn effective_node_text(
    node: &CompositeNode,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
) -> Option<String> {
    if let (Some(ctx), Some(bind)) = (live_ctx, node.bind.as_deref())
        && let Some(resolved) = resolve_live_binding_text(bind, ctx.live, ctx.device)
    {
        return Some(resolved);
    }
    if preview_active {
        node.active_label.clone().or_else(|| node.text.clone())
    } else {
        node.text.clone()
    }
}

fn effective_node_ratio(node: &CompositeNode, live_ctx: Option<LivePreviewContext<'_>>) -> f32 {
    if let (Some(ctx), Some(bind)) = (live_ctx, node.bind.as_deref())
        && let Some(permille) = resolve_live_binding_permille(bind, ctx.live)
    {
        return (f32::from(permille.clamp(0, 1000) as u16) / 1000.0).clamp(0.0, 1.0);
    }
    compute_node_value_ratio(node)
}

/// Apply LVGL-matching container main-axis and cross-axis alignment!
/// Default LVGL `align_cross` is `center` (`items_center`), matching firmware LVGL flex behavior.
fn apply_container_alignment(mut el: Div, node: &CompositeNode) -> Div {
    el = match node.align_main.as_deref() {
        Some("center") => el.justify_center(),
        Some("end") => el.justify_end(),
        Some("space_between") => el.justify_between(),
        Some("space_around" | "space_evenly") => el.justify_around(),
        _ => el.justify_start(),
    };
    match node.align_cross.as_deref() {
        Some("start") => el.items_start(),
        Some("end") => el.items_end(),
        Some("stretch") => el.items_stretch(),
        _ => el.items_center(),
    }
}

fn apply_node_border_and_radius(
    mut el: Div,
    node: &CompositeNode,
    scale: f32,
    default_rounded: bool,
) -> Div {
    if let Some(r) = node.radius_px {
        el = el.rounded(px((f32::from(r) * scale).max(0.0)));
    } else if default_rounded {
        el = el.rounded_md();
    }
    if let Some(b) = node.border_px {
        if b > 0 {
            el = el.border(px((f32::from(b) * scale).max(1.0)));
            let bc = node.border_rgb.unwrap_or(COMPOSITE_BORDER) & MAX_RGB_COLOR;
            el = el.border_color(rgb(bc));
        }
    } else if let Some(bc) = node.border_rgb {
        el = el.border_1().border_color(rgb(bc & MAX_RGB_COLOR));
    }
    el
}

#[allow(clippy::too_many_lines)]
fn apply_node_layout_styles(
    mut el: Div,
    node: &CompositeNode,
    is_root: bool,
    parent_ctx: Option<ParentCtx<'_>>,
    scale: f32,
) -> Div {
    let scale = scale.clamp(0.25, 2.0);
    el = el.overflow_hidden().min_w(px(0.0)).min_h(px(0.0));

    let grow = node.grow.unwrap_or(0);
    if is_root {
        el = el.size_full();
    } else if grow > 0 {
        el = el.flex_grow(f32::from(grow)).flex_basis(px(0.0));
    } else if node.w_px.is_some() || node.h_px.is_some() {
        el = el.flex_shrink_0();
    }

    let (eff_w, eff_h) = if node.square == Some(true) {
        let side = node.w_px.or(node.h_px);
        (side, side)
    } else {
        (node.w_px, node.h_px)
    };

    // Slider & Bar manage their own cross-axis thickness and stretch inside their decorators.
    if !matches!(
        node.kind,
        CompositeNodeKind::Slider | CompositeNodeKind::Bar
    ) {
        if let Some(w) = eff_w
            && w > 0
        {
            el = el.w(px((f32::from(w) * scale).max(4.0)));
        }
        if let Some(h) = eff_h
            && h > 0
        {
            el = el.h(px((f32::from(h) * scale).max(4.0)));
        }
    }

    // Apply LVGL-faithful cross-axis stretching and non-growing defaults.
    if let Some(pctx) = parent_ctx {
        let stretch_cross = should_stretch_cross(node, pctx);
        match node.kind {
            CompositeNodeKind::Row | CompositeNodeKind::Col | CompositeNodeKind::Image => {
                if !pctx.parent_is_row {
                    if eff_w.unwrap_or(0) == 0 && stretch_cross && pctx.parent_has_w {
                        el = el.w_full();
                    }
                } else if eff_h.unwrap_or(0) == 0 && stretch_cross && pctx.parent_has_h {
                    el = el.h_full();
                }
            }
            CompositeNodeKind::Button => {
                if !pctx.parent_is_row {
                    if eff_w.unwrap_or(0) == 0 && stretch_cross && pctx.parent_has_w {
                        el = el.w_full();
                    }
                    if grow == 0 && eff_h.unwrap_or(0) == 0 {
                        el = el.h(px((38.0 * scale).max(16.0))).flex_shrink_0();
                    }
                } else if eff_h.unwrap_or(0) == 0 && stretch_cross && pctx.parent_has_h {
                    el = el.h_full();
                }
            }
            CompositeNodeKind::Label => {
                if !pctx.parent_is_row {
                    if eff_w.unwrap_or(0) == 0 && pctx.parent_has_w {
                        el = el.w_full();
                    }
                    if grow == 0 {
                        el = el.flex_shrink_0();
                    }
                }
            }
            CompositeNodeKind::Bar | CompositeNodeKind::Slider | CompositeNodeKind::Spacer => {}
        }
    }

    // Preserve exact 0px gap & 0px pad without clamping up to 1px!
    if let Some(gap) = node.gap_px {
        el = el.gap(px(if gap == 0 {
            0.0
        } else {
            (f32::from(gap) * scale).max(1.0)
        }));
    }
    if node.pad_x_px.is_some() || node.pad_y_px.is_some() {
        let pad_horiz = node.pad_x_px.map(u16::from).or(node.pad_px).unwrap_or(0);
        let pad_vert = node.pad_y_px.map(u16::from).or(node.pad_px).unwrap_or(0);
        el = el
            .px(px(if pad_horiz == 0 {
                0.0
            } else {
                (f32::from(pad_horiz) * scale).max(1.0)
            }))
            .py(px(if pad_vert == 0 {
                0.0
            } else {
                (f32::from(pad_vert) * scale).max(1.0)
            }));
    } else if let Some(pad) = node.pad_px {
        el = el.p(px(if pad == 0 {
            0.0
        } else {
            (f32::from(pad) * scale).max(1.0)
        }));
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
    live_ctx: Option<LivePreviewContext<'_>>,
    asset_source: &HubIconAssetSource,
) -> Div {
    let bg = effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fg = effective_node_fg(node, preview_active).unwrap_or(default_fg) & MAX_RGB_COLOR;
    let icon_spec = effective_node_icon(node, preview_active);
    let label = effective_node_text(node, preview_active, live_ctx)
        .or_else(|| {
            if icon_spec.is_some() {
                None
            } else {
                node.id.clone()
            }
        })
        .unwrap_or_default();
    let fs = scaled_font_px(node.font_size, scale);
    let icon_pos = node.icon_pos.as_deref().unwrap_or("left");
    let btn_gap = f32::from(node.gap_px.unwrap_or(6)) * scale;

    let mut styled = el
        .flex()
        .items_center()
        .justify_center()
        .gap(px(btn_gap))
        .bg(rgb(bg))
        .text_size(px(fs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(fg));

    if node.pad_px.is_none() && node.pad_x_px.is_none() && node.pad_y_px.is_none() {
        styled = styled
            .px(px((10.0 * scale).max(2.0)))
            .py(px((6.0 * scale).max(1.0)));
    }

    styled = match icon_pos {
        "top" | "bottom" => styled.flex_col(),
        _ => styled.flex_row(),
    };

    if node.max_lines.unwrap_or(1) <= 1 {
        styled = styled.whitespace_nowrap();
    }

    // Apply custom border/radius or clean default
    let border_w = node.border_px.unwrap_or(1);
    if border_w > 0 {
        let bc = node.border_rgb.unwrap_or(COMPOSITE_BORDER) & MAX_RGB_COLOR;
        styled = styled
            .border(px((f32::from(border_w) * scale).max(1.0)))
            .border_color(rgb(bc));
    }
    if let Some(r) = node.radius_px {
        styled = styled.rounded(px(f32::from(r) * scale));
    } else {
        styled = styled.rounded_md();
    }

    let icon_el = icon_spec.map(|spec| render_lucide_icon(spec, 20.0, scale, fg, asset_source));
    let text_content = if !label.is_empty() {
        Some(label)
    } else if icon_el.is_none() {
        Some("Btn".to_owned())
    } else {
        None
    };

    match icon_pos {
        "right" | "bottom" => {
            if let Some(t) = text_content {
                styled = styled.child(t);
            }
            if let Some(ic) = icon_el {
                styled = styled.child(ic);
            }
        }
        _ => {
            if let Some(ic) = icon_el {
                styled = styled.child(ic);
            }
            if let Some(t) = text_content {
                styled = styled.child(t);
            }
        }
    }
    styled
}

fn decorate_label_node(
    el: Div,
    node: &CompositeNode,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
    asset_source: &HubIconAssetSource,
) -> Div {
    let fg = effective_node_fg(node, preview_active).unwrap_or(default_fg) & MAX_RGB_COLOR;
    let icon_spec = effective_node_icon(node, preview_active);
    let text = effective_node_text(node, preview_active, live_ctx)
        .or_else(|| node.id.clone())
        .unwrap_or_else(|| "Label".to_owned());
    let fs = scaled_font_px(node.font_size, scale);
    let icon_pos = node.icon_pos.as_deref().unwrap_or("left");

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
        .text_color(rgb(fg));

    styled = match icon_pos {
        "top" | "bottom" => styled.flex_col(),
        _ => styled.flex_row(),
    };

    styled = match node.text_align.as_deref() {
        Some("center") => styled.justify_center().text_center(),
        Some("right") => styled.justify_end().text_right(),
        _ => styled.justify_start().text_left(),
    };

    if node.max_lines.unwrap_or(1) <= 1 {
        styled = styled.whitespace_nowrap();
    }

    let icon_el = icon_spec.map(|spec| render_lucide_icon(spec, 18.0, scale, fg, asset_source));
    match icon_pos {
        "right" | "bottom" => {
            styled = styled.child(text);
            if let Some(ic) = icon_el {
                styled = styled.child(ic);
            }
        }
        _ => {
            if let Some(ic) = icon_el {
                styled = styled.child(ic);
            }
            styled = styled.child(text);
        }
    }

    if let Some(bg) = effective_node_bg(node, preview_active) {
        styled = styled.bg(rgb(bg & MAX_RGB_COLOR));
        if node.pad_px.is_none() && node.pad_x_px.is_none() && node.pad_y_px.is_none() {
            styled = styled
                .px(px((6.0 * scale).max(2.0)))
                .py(px((2.0 * scale).max(1.0)));
        }
        styled = apply_node_border_and_radius(styled, node, scale, true);
    }
    styled
}

fn decorate_slider_node(
    mut el: Div,
    node: &CompositeNode,
    parent_ctx: Option<ParentCtx<'_>>,
    scale: f32,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
) -> Div {
    let track_bg =
        effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fill_fg =
        effective_node_fg(node, preview_active).unwrap_or(COMPOSITE_ACCENT) & MAX_RGB_COLOR;
    let ratio = effective_node_ratio(node, live_ctx).clamp(0.05, 1.0);
    let is_vertical = node.vertical.unwrap_or(false);
    let grow = node.grow.unwrap_or(0);
    let parent_is_row = parent_ctx.is_some_and(|p| p.parent_is_row);
    let parent_has_w = parent_ctx.is_none_or(|p| p.parent_has_w);
    let parent_has_h = parent_ctx.is_none_or(|p| p.parent_has_h);

    if is_vertical {
        let track_w = f32::from(node.w_px.filter(|&w| w > 0).unwrap_or(18));
        let wrap_w = ((track_w + 12.0) * scale).max(14.0);
        el = el.w(px(wrap_w));
        if parent_is_row && grow == 0 {
            el = el.flex_shrink_0();
        }
        if let Some(h) = node.h_px
            && h > 0
        {
            el = el.h(px((f32::from(h.max(44)) * scale).max(24.0)));
        } else if !parent_is_row && grow > 0 {
            // flex_grow already applied
        } else if parent_has_h {
            el = el.h_full();
        } else {
            el = el.h(px((120.0 * scale).max(24.0)));
        }
        el.flex()
            .items_center()
            .justify_center()
            .py(px((6.0 * scale).max(2.0)))
            .min_h(px(24.0))
            .child(
                div()
                    .w(px((track_w * scale).clamp(8.0, 32.0)))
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
        let track_h = f32::from(node.h_px.filter(|&h| h > 0).unwrap_or(16));
        let wrap_h = ((track_h + 12.0) * scale).max(14.0);
        el = el.h(px(wrap_h));
        if !parent_is_row && grow == 0 {
            el = el.flex_shrink_0();
        }
        if let Some(w) = node.w_px
            && w > 0
        {
            el = el.w(px((f32::from(w.max(44)) * scale).max(24.0)));
        } else if parent_is_row && grow > 0 {
            // flex_grow already applied
        } else if parent_has_w {
            el = el.w_full();
        } else {
            el = el.w(px((140.0 * scale).max(24.0)));
        }
        el.flex()
            .items_center()
            .px(px((6.0 * scale).max(2.0)))
            .min_h(px(12.0))
            .child(
                div()
                    .w_full()
                    .h(px((track_h * scale).clamp(6.0, 24.0)))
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

fn decorate_bar_node(
    mut el: Div,
    node: &CompositeNode,
    parent_ctx: Option<ParentCtx<'_>>,
    scale: f32,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
) -> Div {
    let track_bg =
        effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fill_fg =
        effective_node_fg(node, preview_active).unwrap_or(COMPOSITE_ACCENT) & MAX_RGB_COLOR;
    let ratio = effective_node_ratio(node, live_ctx).clamp(0.03, 1.0);
    let is_vertical = node.vertical.unwrap_or(false);
    let grow = node.grow.unwrap_or(0);
    let parent_is_row = parent_ctx.is_some_and(|p| p.parent_is_row);
    let parent_has_w = parent_ctx.is_none_or(|p| p.parent_has_w);
    let parent_has_h = parent_ctx.is_none_or(|p| p.parent_has_h);

    if is_vertical {
        let w_px = (f32::from(node.w_px.filter(|&w| w > 0).unwrap_or(14)) * scale).max(4.0);
        el = el.w(px(w_px));
        if parent_is_row && grow == 0 {
            el = el.flex_shrink_0();
        }
        if let Some(h) = node.h_px
            && h > 0
        {
            el = el.h(px((f32::from(h) * scale).max(8.0)));
        } else if !parent_is_row && grow > 0 {
            // flex_grow already applied
        } else if parent_has_h {
            el = el.h_full();
        } else {
            el = el.h(px((80.0 * scale).max(16.0)));
        }
        el.min_h(px(16.0))
            .rounded_full()
            .bg(rgb(track_bg))
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_end()
            .child(div().w_full().h(relative(ratio)).bg(rgb(fill_fg)))
    } else {
        let h_px = (f32::from(node.h_px.filter(|&h| h > 0).unwrap_or(14)) * scale).max(4.0);
        el = el.h(px(h_px));
        if !parent_is_row && grow == 0 {
            el = el.flex_shrink_0();
        }
        if let Some(w) = node.w_px
            && w > 0
        {
            el = el.w(px((f32::from(w) * scale).max(8.0)));
        } else if parent_is_row && grow > 0 {
            // flex_grow already applied
        } else if parent_has_w {
            el = el.w_full();
        } else {
            el = el.w(px((120.0 * scale).max(16.0)));
        }
        el.rounded_full()
            .bg(rgb(track_bg))
            .overflow_hidden()
            .flex()
            .flex_row()
            .child(div().h_full().w(relative(ratio)).bg(rgb(fill_fg)))
    }
}

#[allow(clippy::too_many_arguments)]
fn decorate_image_node(
    el: Div,
    node: &CompositeNode,
    scale: f32,
    default_fg: u32,
    preview_active: bool,
    live_ctx: Option<LivePreviewContext<'_>>,
    asset_source: &HubIconAssetSource,
    square_side_px: Option<f32>,
) -> Div {
    let bg = effective_node_bg(node, preview_active).unwrap_or(COMPOSITE_BG_TRACK) & MAX_RGB_COLOR;
    let fg = effective_node_fg(node, preview_active).unwrap_or(default_fg) & MAX_RGB_COLOR;
    let icon_spec = effective_node_icon(node, preview_active);

    // Accurate sizing: never force a 32px floor onto compact 16..24px icons or explicit smaller nodes!
    let mut base = el
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_0p5()
        .bg(rgb(bg));

    let border_w = node.border_px.unwrap_or(1);
    if border_w > 0 {
        let bc = node.border_rgb.unwrap_or(COMPOSITE_BORDER) & MAX_RGB_COLOR;
        base = base
            .border(px((f32::from(border_w) * scale).max(1.0)))
            .border_color(rgb(bc));
    }
    if let Some(r) = node.radius_px {
        base = base.rounded(px(f32::from(r) * scale));
    } else {
        base = base.rounded_md();
    }

    if let Some(spec) = icon_spec {
        let default_sz = node
            .w_px
            .or(node.h_px)
            .map(|v| f32::from(v.min(64)))
            .or_else(|| square_side_px.map(|s| (s * 0.45).clamp(24.0, 64.0)))
            .unwrap_or(24.0);
        return base.child(render_lucide_icon(
            spec,
            default_sz,
            scale,
            fg,
            asset_source,
        ));
    }

    if square_side_px.is_none()
        && node.w_px.is_none()
        && node.h_px.is_none()
        && node.grow.unwrap_or(0) == 0
    {
        base = base
            .min_w(px((24.0 * scale).max(14.0)))
            .min_h(px((24.0 * scale).max(14.0)));
    }

    let live_hint = live_ctx.and_then(|ctx| {
        node.bind
            .as_deref()
            .and_then(|b| resolve_live_binding_text(b, ctx.live, ctx.device))
    });

    let badge = live_hint
        .or_else(|| {
            node.id
                .as_deref()
                .map(|id| id.chars().take(10).collect::<String>())
        })
        .unwrap_or_else(|| "IMG".to_owned());

    base.child(
        div()
            .px_1()
            .rounded_sm()
            .bg(rgb(COMPOSITE_BG_SUBTLE))
            .text_size(px((10.0 * scale).clamp(8.0, 11.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(COMPOSITE_ACCENT))
            .child(
                node.image_fit
                    .as_deref()
                    .unwrap_or("IMG")
                    .to_ascii_uppercase(),
            ),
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

        // Enforce MAX_COMPOSITE_DEPTH (6)
        let mut deep_nodes = vec![CompositeNode::new(CompositeNodeKind::Col, None)];
        let d1 = insert_node(&mut deep_nodes, 0, CompositeNodeKind::Row).expect("depth 1");
        let d2 = insert_node(&mut deep_nodes, d1, CompositeNodeKind::Col).expect("depth 2");
        let d3 = insert_node(&mut deep_nodes, d2, CompositeNodeKind::Row).expect("depth 3");
        let d4 = insert_node(&mut deep_nodes, d3, CompositeNodeKind::Col).expect("depth 4");
        let d5 = insert_node(&mut deep_nodes, d4, CompositeNodeKind::Row).expect("depth 5");
        let d6 = insert_node(&mut deep_nodes, d5, CompositeNodeKind::Col).expect("depth 6");
        assert_eq!(
            insert_node(&mut deep_nodes, d6, CompositeNodeKind::Button),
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
            ActionPreset::MediaPlayPause.to_action_json(),
        );
        actions.insert(
            "btn_keep".to_owned(),
            ActionPreset::CycleTarget.to_action_json(),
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
            theme: None,
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                target_id: None,
                cols: 4,
                rows: 2,
                widgets: Vec::new(),
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
        };

        let mut actions = BTreeMap::new();
        actions.insert(
            "btn_play".to_owned(),
            ActionPreset::MediaPlayPause.to_action_json(),
        );
        // Orphaned action key must be skipped cleanly (not leaked into scene.actions)
        actions.insert(
            "ghost_unmapped_btn".to_owned(),
            ActionPreset::CycleTarget.to_action_json(),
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
            has_builtin_default: false,
            lua_code: None,
            revision: 3,
            extra: BTreeMap::new(),
        };

        // First placement at (0, 0) keeps canonical sub-node ID `btn_play`
        let wid1 = instantiate_meta_widget_into_scene(&mut scene, "main", &tpl).expect("place 1");
        assert_eq!(wid1, "mw_mini_media");
        assert_eq!(scene.tabs[0].widgets[0].col, 0);
        assert_eq!(scene.tabs[0].widgets[0].row, 0);
        assert_eq!(scene.tabs[0].widgets[0].template_revision, Some(3));
        assert_eq!(
            scene.tabs[0].widgets[0]
                .template_node_ids
                .get("btn_play")
                .map(String::as_str),
            Some("btn_play")
        );
        assert_eq!(
            scene.tabs[0].widgets[0].nodes[1].id.as_deref(),
            Some("btn_play")
        );
        assert!(scene.actions.contains_key("btn_play"));
        assert!(!scene.actions.contains_key("ghost_unmapped_btn"));

        // Second placement at (2, 0) disambiguates `btn_play` -> `btn_play_2` and remaps action!
        let wid2 = instantiate_meta_widget_into_scene(&mut scene, "main", &tpl).expect("place 2");
        assert_eq!(wid2, "mw_mini_media_2");
        assert_eq!(scene.tabs[0].widgets[1].col, 2);
        assert_eq!(scene.tabs[0].widgets[1].row, 0);
        assert_eq!(
            scene.tabs[0].widgets[1]
                .template_node_ids
                .get("btn_play")
                .map(String::as_str),
            Some("btn_play_2")
        );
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
            has_builtin_default: true,
            lua_code: None,
            revision: 1,
            extra: BTreeMap::new(),
        };
        let existing = vec!["media_player".to_owned(), "media_player_copy".to_owned()];
        let cloned = clone_template_as_user(&builtin, &existing, &mut seq);
        assert_eq!(cloned.source, MetaWidgetSource::User);
        assert!(!cloned.has_builtin_default);
        assert!(!is_builtin_id(&cloned.id));
        assert!(!existing.contains(&cloned.id));
    }

    #[test]
    fn studio_state_starter_reset_and_first_clone_semantics() {
        let mut st = StudioState::new();
        let starter = MetaWidgetTemplate {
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
            has_builtin_default: true,
            lua_code: None,
            revision: 1,
            extra: BTreeMap::new(),
        };
        let customized_starter = MetaWidgetTemplate {
            id: "sys_monitor".to_owned(),
            name: "My System Monitor".to_owned(),
            description: String::new(),
            default_col_span: 2,
            default_row_span: 2,
            bg_rgb: None,
            fg_rgb: None,
            nodes: vec![CompositeNode::new(CompositeNodeKind::Col, None)],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::User,
            has_builtin_default: true,
            lua_code: None,
            revision: 2,
            extra: BTreeMap::new(),
        };
        let custom_user = MetaWidgetTemplate {
            id: "my_custom".to_owned(),
            name: "My Custom".to_owned(),
            description: String::new(),
            default_col_span: 2,
            default_row_span: 1,
            bg_rgb: None,
            fg_rgb: None,
            nodes: vec![CompositeNode::new(CompositeNodeKind::Col, None)],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::User,
            has_builtin_default: false,
            lua_code: None,
            revision: 1,
            extra: BTreeMap::new(),
        };
        st.sync_library(vec![starter, customized_starter, custom_user]);

        // Unmodified starter: editable in place, neither resettable nor deletable
        assert!(st.select_library_template("media_player"));
        assert!(!st.can_reset_selected_to_default());
        assert!(!st.can_delete_selected());
        assert_eq!(st.draft.id, "media_player");

        // Customized starter: resettable to factory default, NOT permanently deletable
        assert!(st.select_library_template("sys_monitor"));
        assert!(st.can_reset_selected_to_default());
        assert!(!st.can_delete_selected());

        // Independent custom user template: deletable, NOT resettable
        assert!(st.select_library_template("my_custom"));
        assert!(!st.can_reset_selected_to_default());
        assert!(st.can_delete_selected());

        // Explicit duplicate of starter produces clean `_copy` suffix without `has_builtin_default`
        assert!(st.select_library_template("media_player"));
        let first_id = st.clone_current_as_user();
        assert_eq!(first_id, "media_player_copy");
        assert!(!st.draft.has_builtin_default);
    }

    #[test]
    fn context_menu_wrap_unwrap_and_reset_node_styling() {
        let mut nodes = vec![
            CompositeNode::new(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_1".to_owned()),
                text: Some("Play".to_owned()),
                bg_rgb: Some(0x0025_63EB),
                fg_rgb: Some(0x00F8_FAFC),
                border_px: Some(2),
                border_rgb: Some(0x0038_BDF8),
                radius_px: Some(12),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
        ];
        let mut actions = BTreeMap::new();

        // Reset styling clears visual overrides while preserving id and text
        reset_node_styling(&mut nodes[1]);
        assert_eq!(nodes[1].id.as_deref(), Some("btn_1"));
        assert_eq!(nodes[1].text.as_deref(), Some("Play"));
        assert_eq!(nodes[1].bg_rgb, None);
        assert_eq!(nodes[1].fg_rgb, None);
        assert_eq!(nodes[1].radius_px, None);
        assert_eq!(nodes[1].border_px, None);

        // Wrap btn_1 in Row, then unwrap it back into root Col
        let row_idx = wrap_node_in_container(&mut nodes, 1, CompositeNodeKind::Row).expect("wrap");
        assert_eq!(nodes[row_idx].kind, CompositeNodeKind::Row);
        assert_eq!(nodes.len(), 3);
        let promoted = unwrap_container_node(&mut nodes, &mut actions, row_idx).expect("unwrap");
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[promoted].id.as_deref(), Some("btn_1"));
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

        // Depth guard: dragging a subtree of rel-depth 1 into a depth-5 container exceeds MAX_COMPOSITE_DEPTH (6)
        let mut deep = vec![
            CompositeNode::new(CompositeNodeKind::Col, None), // 0 (d=0)
            CompositeNode::new(CompositeNodeKind::Row, Some(0)), // 1 (d=1)
            CompositeNode::new(CompositeNodeKind::Col, Some(1)), // 2 (d=2)
            CompositeNode::new(CompositeNodeKind::Row, Some(2)), // 3 (d=3)
            CompositeNode::new(CompositeNodeKind::Col, Some(3)), // 4 (d=4)
            CompositeNode::new(CompositeNodeKind::Row, Some(4)), // 5 (d=5)
            CompositeNode::new(CompositeNodeKind::Col, Some(5)), // 6 (d=6)
            CompositeNode::new(CompositeNodeKind::Row, Some(0)), // 7 (d=1, subtree rel depth 1)
            CompositeNode::new(CompositeNodeKind::Button, Some(7)), // 8 (d=2)
        ];
        // Dropping subtree (7 -> 8) into depth-5 container (5) would put button at depth 7 -> rejected!
        assert_eq!(
            reparent_or_reorder_node(&mut deep, 7, 5, TreeDropMode::Into),
            Err(StudioTreeError::MaxDepthExceeded)
        );
        // Dropping leaf (8) into depth-5 container (5) lands at depth 6 -> allowed!
        let ok_leaf =
            reparent_or_reorder_node(&mut deep, 8, 5, TreeDropMode::Into).expect("depth 6 ok");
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
            theme: None,
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                target_id: None,
                cols: 6,
                rows: 4,
                widgets: Vec::new(),
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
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
            has_builtin_default: false,
            lua_code: None,
            revision: 1,
            extra: BTreeMap::new(),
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

    #[test]
    fn wrap_flip_unwrap_duplicate_and_breadcrumbs_preserve_strict_preorder() {
        let mut nodes = vec![
            CompositeNode::new(CompositeNodeKind::Col, None),
            CompositeNode {
                id: Some("btn_a".to_owned()),
                text: Some("A".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
        ];
        let mut actions = BTreeMap::new();
        actions.insert(
            "btn_a".to_owned(),
            ActionPreset::MediaPlayPause.to_action_json(),
        );

        // Wrap btn_a (1) in a Row
        let wrap_idx =
            wrap_node_in_container(&mut nodes, 1, CompositeNodeKind::Row).expect("wrap in row");
        assert_eq!(wrap_idx, 1);
        assert_eq!(nodes[1].kind, CompositeNodeKind::Row);
        assert_eq!(nodes[2].id.as_deref(), Some("btn_a"));
        assert_eq!(nodes[2].parent_idx, Some(1));
        assert_strict_preorder(&nodes);

        // Breadcrumb path for btn_a is [0, 1, 2]
        assert_eq!(node_ancestor_path(&nodes, 2), vec![0, 1, 2]);

        // Flip Row -> Col
        assert!(flip_container_direction(&mut nodes, 1));
        assert_eq!(nodes[1].kind, CompositeNodeKind::Col);

        // Duplicate btn_a (2) -> creates btn_a_2 with cloned action!
        let dup_idx = duplicate_node_subtree(&mut nodes, &mut actions, 2).expect("duplicate btn_a");
        assert_eq!(dup_idx, 3);
        assert_eq!(nodes[3].id.as_deref(), Some("btn_a_2"));
        assert!(actions.contains_key("btn_a_2"));
        assert_strict_preorder(&nodes);

        // Unwrap Col (1) -> promotes btn_a and btn_a_2 directly under root (0)
        let promoted = unwrap_container_node(&mut nodes, &mut actions, 1).expect("unwrap col");
        assert_eq!(promoted, 1);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[1].id.as_deref(), Some("btn_a"));
        assert_eq!(nodes[1].parent_idx, Some(0));
        assert_eq!(nodes[2].id.as_deref(), Some("btn_a_2"));
        assert_eq!(nodes[2].parent_idx, Some(0));
        assert_strict_preorder(&nodes);
    }

    #[test]
    fn real_card_pixels_and_overflow_detection_match_lvgl_hardware_grid_math() {
        // 1024x600 panel, 9x5 grid, 4x5 span:
        // grid_w = 1024 - 24 = 1000; cell_w = (1000 - 80)/9 = 102.222 -> 4*102.222 + 30 = 438.89 -> 439
        // grid_h = 600 - 48 - 24 = 528; cell_h = (528 - 40)/5 = 97.6 -> 5*97.6 + 40 = 528
        let (cw, ch) = compute_real_card_pixels(1024, 600, 9, 5, 4, 5);
        assert!((438..=440).contains(&cw), "unexpected card_w: {cw}");
        assert!((525..=530).contains(&ch), "unexpected card_h: {ch}");

        // 1x1 card on 5x4 grid (~192x124 px)
        let (w1, h1) = compute_real_card_pixels(1024, 600, 5, 4, 1, 1);
        assert!((190..=194).contains(&w1), "unexpected 1x1 w: {w1}");
        assert!((122..=126).contains(&h1), "unexpected 1x1 h: {h1}");

        // Fixed children exceeding card width trigger overflow warning
        let nodes = vec![
            CompositeNode {
                pad_px: Some(10),
                gap_px: Some(10),
                ..CompositeNode::new(CompositeNodeKind::Row, None)
            },
            CompositeNode {
                w_px: Some(120),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
            CompositeNode {
                w_px: Some(120),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
        ];
        // Required width = 10*2 + 120 + 10 + 120 = 270 > 192
        let warning = detect_card_overflow(&nodes, w1, h1);
        assert!(warning.is_some(), "expected overflow warning");
        assert!(detect_card_overflow(&nodes, 300, 200).is_none());
    }

    #[test]
    fn find_node_action_warnings_flags_missing_id_and_unbound_interactive_nodes() {
        let nodes = vec![
            CompositeNode::new(CompositeNodeKind::Col, None),
            CompositeNode::new(CompositeNodeKind::Button, Some(0)), // missing ID
            CompositeNode {
                id: Some("btn_unbound".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
            CompositeNode {
                id: Some("btn_bound".to_owned()),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
        ];
        let mut actions = BTreeMap::new();
        actions.insert(
            "btn_bound".to_owned(),
            ActionPreset::CycleTarget.to_action_json(),
        );
        let warnings = find_node_action_warnings(&nodes, &actions);
        assert_eq!(warnings, vec![(1, "Missing ID"), (2, "No action")]);
    }

    #[test]
    fn slot_solver_media_player_3x4_on_8x4_matches_lvgl_square_art_and_controls_row() {
        // 3x4 card on 8x4 1024x600 grid -> ~369x528 hardware pixels
        let (card_w, card_h) = compute_real_card_pixels(1024, 600, 8, 4, 3, 4);
        assert!((368..=370).contains(&card_w), "card_w={card_w}");
        assert!((526..=530).contains(&card_h), "card_h={card_h}");

        let nodes = vec![
            // 0: root Col (pad 10, gap 8)
            CompositeNode {
                pad_px: Some(10),
                gap_px: Some(8),
                ..CompositeNode::new(CompositeNodeKind::Col, None)
            },
            // 1: media_art Image (grow: 1, square: true, no explicit w/h)
            CompositeNode {
                id: Some("media_art".to_owned()),
                grow: Some(1),
                square: Some(true),
                bg_rgb: Some(0x001E_293B),
                ..CompositeNode::new(CompositeNodeKind::Image, Some(0))
            },
            // 2: title Label
            CompositeNode {
                id: Some("media_title".to_owned()),
                text: Some("Track Title".to_owned()),
                font_size: Some(20),
                ..CompositeNode::new(CompositeNodeKind::Label, Some(0))
            },
            // 3: artist Label
            CompositeNode {
                id: Some("media_artist".to_owned()),
                text: Some("Artist Name".to_owned()),
                font_size: Some(14),
                ..CompositeNode::new(CompositeNodeKind::Label, Some(0))
            },
            // 4: progress Bar
            CompositeNode {
                id: Some("media_prog".to_owned()),
                h_px: Some(8),
                ..CompositeNode::new(CompositeNodeKind::Bar, Some(0))
            },
            // 5: playback controls Row (h_px: 56, gap: 8)
            CompositeNode {
                id: Some("row_controls".to_owned()),
                h_px: Some(56),
                gap_px: Some(8),
                ..CompositeNode::new(CompositeNodeKind::Row, Some(0))
            },
            // 6: prev Button (grow: 1)
            CompositeNode {
                id: Some("btn_prev".to_owned()),
                grow: Some(1),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(5))
            },
            // 7: play/pause Button (grow: 2)
            CompositeNode {
                id: Some("btn_play_pause".to_owned()),
                grow: Some(2),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(5))
            },
            // 8: next Button (grow: 1)
            CompositeNode {
                id: Some("btn_next".to_owned()),
                grow: Some(1),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(5))
            },
        ];

        let slots = compute_composite_slot_sizes(&nodes, f32::from(card_w), f32::from(card_h));
        let inner_w = f32::from(card_w) - 20.0;

        // Album art expands to fill flex slot and clamps to exact 1:1 square >= 150px
        let art = slots[1];
        assert!(
            (art.w - art.h).abs() < 1e-3,
            "media_art must be 1:1 square, got {}x{}",
            art.w,
            art.h
        );
        assert!(
            art.w >= 150.0,
            "media_art square side should be >= 150px, got {}",
            art.w
        );

        // Playback controls row spans full inner width and exact 56px height
        let row = slots[5];
        assert!(
            (row.w - inner_w).abs() < 1e-2,
            "controls row width {} should equal inner_w {}",
            row.w,
            inner_w
        );
        assert!((row.h - 56.0).abs() < 1e-2, "controls row height={}", row.h);

        // Each playback button stretches to full 56px height and splits width 1:2:1
        for &btn_idx in &[6usize, 7, 8] {
            assert!(
                (slots[btn_idx].h - 56.0).abs() < 1e-2,
                "button {btn_idx} height {} should be 56.0",
                slots[btn_idx].h
            );
        }
        assert!(
            (slots[7].w - slots[6].w * 2.0).abs() < 1e-2,
            "play button {} should be 2x prev button {}",
            slots[7].w,
            slots[6].w
        );
        assert!(
            (slots[6].w - slots[8].w).abs() < 1e-2,
            "prev {} and next {} should have equal width",
            slots[6].w,
            slots[8].w
        );
    }

    #[test]
    fn slot_solver_rex_composite_3x1_distributes_40_60_widths_and_full_height() {
        let (card_w, card_h) = compute_real_card_pixels(1024, 600, 8, 4, 3, 1);
        let nodes = vec![
            // 0: root Row (pad 10, gap 8)
            CompositeNode {
                pad_px: Some(10),
                gap_px: Some(8),
                ..CompositeNode::new(CompositeNodeKind::Row, None)
            },
            // 1: btn_rex_focus (grow: 2)
            CompositeNode {
                id: Some("btn_rex_focus".to_owned()),
                text: Some("Rex".to_owned()),
                grow: Some(2),
                ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
            },
            // 2: col_rex_info (grow: 3)
            CompositeNode {
                id: Some("col_rex_info".to_owned()),
                grow: Some(3),
                gap_px: Some(4),
                ..CompositeNode::new(CompositeNodeKind::Col, Some(0))
            },
            // 3: status title Label
            CompositeNode {
                id: Some("lbl_rex_title".to_owned()),
                text: Some("Session".to_owned()),
                font_size: Some(16),
                ..CompositeNode::new(CompositeNodeKind::Label, Some(2))
            },
            // 4: status detail Label
            CompositeNode {
                id: Some("lbl_rex_status".to_owned()),
                text: Some("Active".to_owned()),
                font_size: Some(14),
                ..CompositeNode::new(CompositeNodeKind::Label, Some(2))
            },
        ];

        let slots = compute_composite_slot_sizes(&nodes, f32::from(card_w), f32::from(card_h));
        let inner_h = f32::from(card_h) - 20.0;
        let btn = slots[1];
        let col = slots[2];
        let combined_w = btn.w + col.w;
        let btn_ratio = btn.w / combined_w;
        let col_ratio = col.w / combined_w;

        assert!(
            (btn_ratio - 0.40).abs() < 0.01,
            "btn_rex_focus width ratio should be ~40%, got {btn_ratio:.3}"
        );
        assert!(
            (col_ratio - 0.60).abs() < 0.01,
            "col_rex_info width ratio should be ~60%, got {col_ratio:.3}"
        );
        assert!(
            (btn.h - inner_h).abs() < 1e-2,
            "btn_rex_focus height {} should stretch to full inner_h {}",
            btn.h,
            inner_h
        );
        assert!(
            (col.h - inner_h).abs() < 1e-2,
            "col_rex_info height {} should stretch to full inner_h {}",
            col.h,
            inner_h
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn widget_to_meta_widget_template_converts_button_and_composite_with_unique_ids() {
        let pomo_btn = WidgetDef {
            id: "btn_focus_pomo".to_owned(),
            kind: WidgetKind::Button,
            label: "Focus 25m".to_owned(),
            sublabel: None,
            row: 0,
            col: 0,
            row_span: 1,
            col_span: 2,
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            min_value: None,
            max_value: None,
            value: None,
            long_press_ms: None,
            img_hash16: None,
            icon: Some(IconSpec::named("timer")),
            active_icon: Some(IconSpec::named("flame")),
            active_label: Some("Running".to_owned()),
            active_bg_rgb: Some(0x0099_1B1B),
            active_fg_rgb: Some(0x00FF_FFFF),
            bind: Some("lua:pomo_status".to_owned()),
            radius_px: Some(10),
            border_px: Some(2),
            border_rgb: Some(0x0038_BDF8),
            nodes: Vec::new(),
            template_id: None,
            template_revision: None,
            template_node_ids: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let mut actions = BTreeMap::new();
        actions.insert(
            "btn_focus_pomo".to_owned(),
            ActionPreset::CycleTarget.to_action_json(),
        );
        actions.insert(
            "btn_play".to_owned(),
            ActionPreset::MediaPlayPause.to_action_json(),
        );

        // 1. Pomodoro button conversion preserves visual styling, binding, icons, action & Lua code
        let tpl = widget_to_meta_widget_template(&pomo_btn, &actions, &[]);
        assert_eq!(tpl.id, "focus_25m");
        assert_eq!(tpl.name, "Focus 25m");
        assert_eq!(tpl.default_col_span, 2);
        assert_eq!(tpl.default_row_span, 1);
        assert_eq!(tpl.bg_rgb, Some(0x001E_293B));
        assert_eq!(tpl.fg_rgb, Some(0x00F8_FAFC));
        assert_eq!(tpl.nodes.len(), 2);
        assert_eq!(tpl.nodes[0].kind, CompositeNodeKind::Col);
        assert_eq!(tpl.nodes[0].pad_px, Some(0));
        assert_eq!(tpl.nodes[0].gap_px, Some(0));
        let child = &tpl.nodes[1];
        assert_eq!(child.kind, CompositeNodeKind::Button);
        assert_eq!(child.parent_idx, Some(0));
        assert_eq!(child.id.as_deref(), Some("btn_focus_pomo"));
        assert_eq!(child.text.as_deref(), Some("Focus 25m"));
        assert_eq!(child.active_label.as_deref(), Some("Running"));
        assert_eq!(child.active_bg_rgb, Some(0x0099_1B1B));
        assert_eq!(child.active_fg_rgb, Some(0x00FF_FFFF));
        assert_eq!(child.border_px, Some(2));
        assert_eq!(child.border_rgb, Some(0x0038_BDF8));
        assert_eq!(child.radius_px, Some(10));
        assert_eq!(child.icon.as_ref().map(|i| i.name.as_str()), Some("timer"));
        assert_eq!(
            child.active_icon.as_ref().map(|i| i.name.as_str()),
            Some("flame")
        );
        assert_eq!(child.bind.as_deref(), Some("lua:pomo_status"));
        assert_eq!(child.grow, Some(1));
        assert_eq!(
            tpl.default_actions.get("btn_focus_pomo"),
            Some(&ActionPreset::CycleTarget.to_action_json())
        );
        assert!(
            tpl.lua_code
                .as_deref()
                .is_some_and(|code| code.contains("deck:define_widget(\"focus_25m\""))
        );

        // 2. Duplicate ID collision disambiguation (_2, _3) & built-in ID avoidance
        let tpl_dup2 =
            widget_to_meta_widget_template(&pomo_btn, &actions, &["focus_25m".to_owned()]);
        assert_eq!(tpl_dup2.id, "focus_25m_2");
        let tpl_dup3 = widget_to_meta_widget_template(
            &pomo_btn,
            &actions,
            &["focus_25m".to_owned(), "focus_25m_2".to_owned()],
        );
        assert_eq!(tpl_dup3.id, "focus_25m_3");

        let mut builtin_collide = pomo_btn.clone();
        builtin_collide.label = "Media Player".to_owned();
        let tpl_builtin = widget_to_meta_widget_template(&builtin_collide, &actions, &[]);
        assert_eq!(tpl_builtin.id, "media_player_2");

        // 3. Composite widget clones nodes & copies matching sub-node actions
        let comp = WidgetDef {
            id: "mw_custom_1".to_owned(),
            kind: WidgetKind::Composite,
            label: "Mini Deck".to_owned(),
            sublabel: None,
            row: 0,
            col: 0,
            row_span: 2,
            col_span: 3,
            bg_rgb: Some(0x000F_172A),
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
            bind: None,
            radius_px: None,
            border_px: None,
            border_rgb: None,
            nodes: vec![
                CompositeNode::new(CompositeNodeKind::Col, None),
                CompositeNode {
                    id: Some("btn_play".to_owned()),
                    text: Some("Play".to_owned()),
                    ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
                },
            ],
            template_id: None,
            template_revision: None,
            template_node_ids: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let comp_tpl = widget_to_meta_widget_template(&comp, &actions, &[]);
        assert_eq!(comp_tpl.id, "mini_deck");
        assert_eq!(comp_tpl.nodes, comp.nodes);
        assert_eq!(comp_tpl.default_actions.len(), 1);
        assert_eq!(
            comp_tpl.default_actions.get("btn_play"),
            Some(&ActionPreset::MediaPlayPause.to_action_json())
        );
        assert!(comp_tpl.lua_code.is_some());
    }
}
