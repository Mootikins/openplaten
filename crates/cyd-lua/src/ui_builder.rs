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

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use cyd_assets::{
    IconSpec, MAX_ICON_SIZE_PX, MAX_STROKE_WIDTH_X10, MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10,
    normalize_icon_name,
};
use cyd_protocol::{MAX_LABEL_LEN, MAX_WIDGET_ID_LEN};
use mlua::{ChunkMode, Function, Lua, Table, UserData, Value};
use serde::{Deserialize, Serialize};

/// Maximum composite nodes permitted in a single widget template (`protocol/schema.cddl`).
pub const MAX_UI_NODES: usize = 24;

/// Maximum total `UiNode` instances constructed via `ui.*` during a single script initialization
/// (caps untracked Rust heap allocations independently of Lua's memory limit).
pub const MAX_UI_NODES_CONSTRUCTED_PER_INIT: usize = 1024;

/// Maximum nesting depth permitted in a composite widget tree (root = depth 0; max = 4).
pub const MAX_UI_DEPTH: usize = 4;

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

/// Maximum 24-bit RGB value (`0x00RRGGBB`).
pub const MAX_UI_RGB: u32 = 0x00FF_FFFF;

/// Maximum template description byte length.
pub const MAX_TEMPLATE_DESC_LEN: usize = 512;

/// Maximum grid column span for a template (`protocol/schema.cddl`).
pub const MAX_TEMPLATE_COL_SPAN: u8 = 16;

/// Maximum grid row span for a template (`protocol/schema.cddl`).
pub const MAX_TEMPLATE_ROW_SPAN: u8 = 12;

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

/// Flat pre-order composite node emitted by Lua `deck:define_widget` (`wire_node` keys `0..16`).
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
    children: Vec<Rc<UiNodeInner>>,
    subtree_nodes: usize,
    subtree_height: usize,
}

impl UserData for UiNode {}

impl UiNode {
    /// Flatten this immutable node tree into canonical pre-order `Vec<LuaCompositeNode>`,
    /// checking unique sub-node IDs, total node count `<= 24`, and depth `<= 4`.
    pub(crate) fn flatten(&self) -> Result<Vec<LuaCompositeNode>, String> {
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
        self.inner.flatten_rec(None, 0, &mut out, &mut seen_ids)?;
        Ok(out)
    }
}

impl UiNodeInner {
    fn flatten_rec(
        &self,
        parent_idx: Option<i16>,
        depth: usize,
        out: &mut Vec<LuaCompositeNode>,
        seen_ids: &mut HashSet<String>,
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
        if let Some(ref id) = flat.id
            && !seen_ids.insert(id.clone())
        {
            return Err(format!("duplicate composite sub-node id `{id}`"));
        }

        let self_idx = i16::try_from(out.len())
            .map_err(|_| "composite widget node index overflow".to_owned())?;
        out.push(flat);

        if !self.children.is_empty() && !self.node.kind.is_container() {
            return Err("only row and col nodes may contain child nodes".to_owned());
        }

        for child in &self.children {
            child.flatten_rec(Some(self_idx), depth + 1, out, seen_ids)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct UiBuilderGate {
    staging: Rc<Cell<bool>>,
    constructed_nodes: Rc<Cell<usize>>,
}

impl UiBuilderGate {
    fn new(staging: Rc<Cell<bool>>) -> Self {
        Self {
            staging,
            constructed_nodes: Rc::new(Cell::new(0)),
        }
    }

    fn check_and_charge(&self) -> mlua::Result<()> {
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
}

/// Installs the read-only `ui` global builder table into `lua`, strictly gated to `staging = true`
/// and capped at [`MAX_UI_NODES_CONSTRUCTED_PER_INIT`] total constructed nodes.
pub(crate) fn install_ui_builder_global(lua: &Lua, staging: Rc<Cell<bool>>) -> mlua::Result<()> {
    let methods = lua.create_table()?;
    let gate = UiBuilderGate::new(staging);

    for (name, kind) in [("row", LuaNodeKind::Row), ("col", LuaNodeKind::Col)] {
        let g = gate.clone();
        methods.set(
            name,
            lua.create_function(move |_, (first, second): (Option<Value>, Option<Value>)| {
                g.check_and_charge()?;
                build_container_node(kind, first, second)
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
                g.check_and_charge()?;
                build_leaf_node(kind, opts)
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
    }

    Ok(ParsedWidgetMeta {
        name,
        description,
        col_span,
        row_span,
        bg_rgb,
        fg_rgb,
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
    let node = match opts {
        None | Some(Value::Nil) => default_node(kind),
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

    let node = match opts_tbl {
        Some(ref tbl) => parse_node_opts(kind, tbl).map_err(mlua::Error::RuntimeError)?,
        None => default_node(kind),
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
    }
}

fn reject_metatable(tbl: &Table, label: &str) -> Result<(), String> {
    if tbl.metatable().is_some() {
        return Err(format!("{label} table cannot have a metatable"));
    }
    Ok(())
}

fn parse_node_opts(kind: LuaNodeKind, tbl: &Table) -> Result<LuaCompositeNode, String> {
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

    Ok(LuaCompositeNode {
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
    })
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
