//! Composable Meta-Widget template catalog, 3 built-in templates (`media_player`, `sys_monitor`,
//! `volume_strip`), Lua 5.4 `deck:define_widget` code generator, and validation.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use openplaten_agent::{AgentCommand, MediaCmd, VolumeTarget};
use openplaten_assets::IconSpec;
use openplaten_lua::{LuaCompositeNode, LuaNodeKind, LuaWidgetTemplateDef};
use openplaten_protocol::{MAX_LABEL_LEN, MAX_WIDGET_ID_LEN};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::scene::{
    ButtonAction, CompositeNode, CompositeNodeKind, DataBinding, IconPos, ImageFit,
    MAX_COLS_PER_TAB, MAX_NODES_PER_COMPOSITE, MAX_RGB_COLOR, MAX_ROWS_PER_TAB, SceneError,
    WidgetDef, WidgetKind, media_source_binding, validate_action_no_nul, validate_composite_nodes,
};

/// Maximum number of user-created meta-widget templates persisted in `meta_widgets.json`.
pub const MAX_USER_META_WIDGETS: usize = 64;

/// Maximum byte length for a meta-widget template description.
pub const MAX_TEMPLATE_DESCRIPTION_LEN: usize = 512;

/// Maximum permitted byte length for a template's `lua_code` field (16 KiB).
pub const MAX_TEMPLATE_LUA_CODE_BYTES: usize = 16 * 1024;

/// Built-in starter template IDs (editable in place; `DELETE /api/v1/meta-widgets/{id}` resets to
/// the factory default instead of permanently removing them).
pub const BUILTIN_META_WIDGET_IDS: &[&str] = &["media_player", "sys_monitor", "volume_strip"];

/// Origin of a [`MetaWidgetTemplate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetaWidgetSource {
    /// Shipped built-in template compiled into `openplaten-hub`.
    Builtin,
    /// User-created template saved via `PUT /api/v1/meta-widgets/{id}` and persisted on disk.
    User,
    /// Custom template registered by a loaded Lua 5.4 script via `deck:define_widget(...)`.
    Lua,
}

const fn default_user_source() -> MetaWidgetSource {
    MetaWidgetSource::User
}

/// Reusable composable meta-widget template stored in the Hub's library and exposed over
/// `GET /api/v1/meta-widgets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaWidgetTemplate {
    /// Stable template identifier (ASCII alnum, `_`, `-`; `1..=64` bytes).
    #[serde(default)]
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Optional description shown in palette/library UIs.
    #[serde(default)]
    pub description: String,
    /// Default grid column span (`1..=16`).
    pub default_col_span: u8,
    /// Default grid row span (`1..=12`).
    pub default_row_span: u8,
    /// Optional default card background RGB (`0x00RRGGBB`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgb: Option<u32>,
    /// Optional default card foreground RGB (`0x00RRGGBB`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgb: Option<u32>,
    /// Flat pre-order composite flex node tree (`1..=24` nodes, max depth `4`).
    pub nodes: Vec<CompositeNode>,
    /// Default Hub-side actions wired to interactive sub-node IDs when instantiated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_actions: BTreeMap<String, ButtonAction>,
    /// Template provenance (`builtin`, `user`, or `lua`).
    #[serde(default = "default_user_source")]
    pub source: MetaWidgetSource,
    /// `true` when this template ID has a factory starter default (`media_player`, `sys_monitor`,
    /// `volume_strip`) that can be restored via `DELETE /api/v1/meta-widgets/{id}`.
    #[serde(default)]
    pub has_builtin_default: bool,
    /// Monotonic template revision (auto-incremented on `upsert_user_meta_widget`).
    #[serde(default)]
    pub revision: u64,
    /// Readable Lua 5.4 `deck:define_widget(...)` source code representing this template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua_code: Option<String>,
}

/// Errors produced while validating or mutating meta-widget templates.
#[derive(Debug, Error)]
pub enum MetaWidgetError {
    /// Template metadata or composite node tree failed semantic validation.
    #[error("invalid meta-widget template: {0}")]
    Validation(String),

    /// User template store exceeded [`MAX_USER_META_WIDGETS`].
    #[error("user meta-widget library limit ({MAX_USER_META_WIDGETS}) exceeded")]
    TooManyTemplates,

    /// Atomic persistence failure in [`crate::store::HubStore`].
    #[error("failed to persist meta-widget templates: {0}")]
    Persist(#[from] crate::store::StoreError),
}

impl From<SceneError> for MetaWidgetError {
    fn from(err: SceneError) -> Self {
        Self::Validation(err.to_string())
    }
}

/// Returns `true` if `id` is a built-in starter meta-widget template ID.
#[must_use]
pub fn is_builtin_meta_widget_id(id: &str) -> bool {
    BUILTIN_META_WIDGET_IDS.contains(&id)
}

/// Validates a meta-widget template identifier (`1..=64` bytes, ASCII letters/digits/`_`/`-`).
pub fn validate_meta_widget_id(id: &str) -> Result<(), MetaWidgetError> {
    if id.is_empty() || id.len() > MAX_WIDGET_ID_LEN {
        return Err(MetaWidgetError::Validation(format!(
            "template id length must be 1..={MAX_WIDGET_ID_LEN}"
        )));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(MetaWidgetError::Validation(
            "template id must contain only ASCII letters, digits, `_`, or `-`".to_owned(),
        ));
    }
    Ok(())
}

/// Validates a [`MetaWidgetTemplate`]'s identifier, spans, colors, composite node tree,
/// default Hub-side action bindings, and optional Lua source field.
pub fn validate_meta_widget_template(tpl: &MetaWidgetTemplate) -> Result<(), MetaWidgetError> {
    validate_meta_widget_id(&tpl.id)?;

    if tpl.name.trim().is_empty()
        || tpl.name.len() > MAX_LABEL_LEN
        || tpl.name.chars().any(char::is_control)
    {
        return Err(MetaWidgetError::Validation(
            "template name must be 1..=128 bytes without control characters".to_owned(),
        ));
    }
    if tpl.description.len() > MAX_TEMPLATE_DESCRIPTION_LEN || tpl.description.contains('\0') {
        return Err(MetaWidgetError::Validation(format!(
            "template description must be <= {MAX_TEMPLATE_DESCRIPTION_LEN} bytes without NUL"
        )));
    }
    if tpl.default_col_span == 0 || tpl.default_col_span > MAX_COLS_PER_TAB {
        return Err(MetaWidgetError::Validation(format!(
            "default_col_span must be in 1..={MAX_COLS_PER_TAB}"
        )));
    }
    if tpl.default_row_span == 0 || tpl.default_row_span > MAX_ROWS_PER_TAB {
        return Err(MetaWidgetError::Validation(format!(
            "default_row_span must be in 1..={MAX_ROWS_PER_TAB}"
        )));
    }
    if tpl.bg_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(MetaWidgetError::Validation(
            "template bg_rgb exceeds 0x00FFFFFF".to_owned(),
        ));
    }
    if tpl.fg_rgb.is_some_and(|rgb| rgb > MAX_RGB_COLOR) {
        return Err(MetaWidgetError::Validation(
            "template fg_rgb exceeds 0x00FFFFFF".to_owned(),
        ));
    }

    let mut seen_ids = HashSet::new();
    validate_composite_nodes(&tpl.nodes, &mut seen_ids)?;

    if tpl.default_actions.len() > MAX_NODES_PER_COMPOSITE {
        return Err(MetaWidgetError::Validation(format!(
            "default_actions count ({}) exceeds maximum ({MAX_NODES_PER_COMPOSITE})",
            tpl.default_actions.len()
        )));
    }
    for (key, action) in &tpl.default_actions {
        if key.is_empty() || key.len() > MAX_WIDGET_ID_LEN || key.contains('\0') {
            return Err(MetaWidgetError::Validation(
                "default_actions key invalid or out of bounds".to_owned(),
            ));
        }
        if !seen_ids.contains(key.as_str()) {
            return Err(MetaWidgetError::Validation(format!(
                "default_actions key `{key}` does not match any sub-node id in template"
            )));
        }
        validate_action_no_nul(action)?;
    }

    if let Some(ref code) = tpl.lua_code {
        if code.len() > MAX_TEMPLATE_LUA_CODE_BYTES {
            return Err(MetaWidgetError::Validation(format!(
                "template lua_code length ({} bytes) exceeds maximum ({MAX_TEMPLATE_LUA_CODE_BYTES} bytes)",
                code.len()
            )));
        }
        if code.contains('\0') {
            return Err(MetaWidgetError::Validation(
                "template lua_code cannot contain embedded NUL bytes".to_owned(),
            ));
        }
        if code.as_bytes().first() == Some(&openplaten_lua::LUA_BYTECODE_PREFIX) {
            return Err(MetaWidgetError::Validation(
                "template lua_code cannot contain binary Lua bytecode".to_owned(),
            ));
        }
    }

    Ok(())
}

/// Converts a sandboxed Lua [`LuaWidgetTemplateDef`] into a validated Hub [`MetaWidgetTemplate`],
/// preserving all style/binding fields and `default_actions`.
pub fn from_lua_template(
    def: &LuaWidgetTemplateDef,
) -> Result<MetaWidgetTemplate, MetaWidgetError> {
    let nodes: Vec<CompositeNode> = def.nodes.iter().map(convert_lua_node).collect();
    let mut default_actions = BTreeMap::new();
    for (key, raw_action) in &def.default_actions {
        let parsed: ButtonAction = serde_json::from_value(raw_action.clone()).map_err(|err| {
            MetaWidgetError::Validation(format!("invalid default_actions entry for `{key}`: {err}"))
        })?;
        if matches!(
            parsed,
            ButtonAction::Agent(AgentCommand::RunShell { .. } | AgentCommand::RunProcess { .. })
        ) {
            return Err(MetaWidgetError::Validation(format!(
                "Lua widget template `default_actions.{key}` cannot bind privileged run_shell or run_process actions"
            )));
        }
        default_actions.insert(key.clone(), parsed);
    }

    let mut tpl = MetaWidgetTemplate {
        id: def.id.clone(),
        name: def.name.clone(),
        description: def.description.clone(),
        default_col_span: def.col_span,
        default_row_span: def.row_span,
        bg_rgb: def.bg_rgb,
        fg_rgb: def.fg_rgb,
        nodes,
        default_actions,
        source: MetaWidgetSource::Lua,
        has_builtin_default: is_builtin_meta_widget_id(&def.id),
        revision: 1,
        lua_code: def.lua_code.clone(),
    };
    validate_meta_widget_template(&tpl)?;
    if tpl.lua_code.as_deref().is_none_or(|s| s.trim().is_empty()) {
        tpl.lua_code = Some(generate_lua_code(&tpl));
    }
    Ok(tpl)
}

fn convert_lua_node(n: &LuaCompositeNode) -> CompositeNode {
    CompositeNode {
        kind: match n.kind {
            LuaNodeKind::Row => CompositeNodeKind::Row,
            LuaNodeKind::Col => CompositeNodeKind::Col,
            LuaNodeKind::Button => CompositeNodeKind::Button,
            LuaNodeKind::Slider => CompositeNodeKind::Slider,
            LuaNodeKind::Label => CompositeNodeKind::Label,
            LuaNodeKind::Image => CompositeNodeKind::Image,
            LuaNodeKind::Bar => CompositeNodeKind::Bar,
            LuaNodeKind::Spacer => CompositeNodeKind::Spacer,
        },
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
        img_hash16: n.img_hash16.clone(),
        icon: n.icon.clone(),
        active_icon: n.active_icon.clone(),
        active_label: n.active_label.clone(),
        active_bg_rgb: n.active_bg_rgb,
        active_fg_rgb: n.active_fg_rgb,
        align_main: n.align_main,
        align_cross: n.align_cross,
        text_align: n.text_align,
        image_fit: n.image_fit,
        radius_px: n.radius_px,
        border_px: n.border_px,
        border_rgb: n.border_rgb,
        pad_x_px: n.pad_x_px,
        pad_y_px: n.pad_y_px,
        square: n.square,
        scroll_text: n.scroll_text,
        max_lines: n.max_lines,
        icon_pos: n.icon_pos,
        bind: n.bind.clone(),
    }
}

/// Instantiates a [`MetaWidgetTemplate`] as a placed `WidgetKind::Composite` [`WidgetDef`]
/// at `(row, col)`.
#[must_use]
pub fn instantiate_template(
    tpl: &MetaWidgetTemplate,
    widget_id: &str,
    row: u8,
    col: u8,
) -> WidgetDef {
    let mut template_node_ids = BTreeMap::new();
    for node in &tpl.nodes {
        if let Some(ref nid) = node.id {
            template_node_ids.insert(nid.clone(), nid.clone());
        }
    }
    WidgetDef {
        id: widget_id.to_owned(),
        kind: WidgetKind::Composite,
        label: tpl.name.clone(),
        sublabel: None,
        row,
        col,
        row_span: tpl.default_row_span,
        col_span: tpl.default_col_span,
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
        radius_px: None,
        border_px: None,
        border_rgb: None,
        bind: None,
        nodes: tpl.nodes.clone(),
        template_id: Some(tpl.id.clone()),
        template_revision: Some(tpl.revision),
        template_node_ids,
    }
}

/// Returns the 3 canonical built-in meta-widget templates shipped with `openplaten-hub`.
#[must_use]
pub fn builtin_meta_widgets() -> Vec<MetaWidgetTemplate> {
    vec![
        builtin_media_player_template(),
        builtin_sys_monitor_template(),
        builtin_volume_strip_template(),
    ]
}

fn node_base(kind: CompositeNodeKind, parent_idx: Option<i16>) -> CompositeNode {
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

/// Built-in `2×2` Media Player composite template (`media_player`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn builtin_media_player_template() -> MetaWidgetTemplate {
    let nodes = vec![
        // 0: root Col
        CompositeNode {
            gap_px: Some(6),
            pad_px: Some(8),
            ..node_base(CompositeNodeKind::Col, None)
        },
        // 1: slim top media source selector pill Button
        CompositeNode {
            id: Some("btn_media_source".to_owned()),
            text: Some("No Media".to_owned()),
            h_px: Some(30),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00CB_D5E1),
            font_size: Some(14),
            radius_px: Some(8),
            icon: Some(IconSpec::with_style("list-music", 0x0038_BDF8, 16)),
            icon_pos: Some(IconPos::Left),
            bind: Some(media_source_binding()),
            ..node_base(CompositeNodeKind::Button, Some(0))
        },
        // 2: middle Row (album art + metadata)
        CompositeNode {
            gap_px: Some(10),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Row, Some(0))
        },
        // 3: Album art Image (96x96)
        CompositeNode {
            id: Some("media_art".to_owned()),
            w_px: Some(96),
            h_px: Some(96),
            bg_rgb: Some(0x001E_293B),
            icon: Some(IconSpec::with_style("eighth-notes", 0x0064_748B, 40)),
            image_fit: Some(ImageFit::Cover),
            square: Some(true),
            bind: Some(DataBinding::MediaArt),
            ..node_base(CompositeNodeKind::Image, Some(2))
        },
        // 4: right metadata Col (title, artist, spacer, progress bar)
        CompositeNode {
            gap_px: Some(4),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Col, Some(2))
        },
        // 5: Track title Label (20px)
        CompositeNode {
            id: Some("media_title".to_owned()),
            text: Some("Nothing Playing".to_owned()),
            font_size: Some(20),
            fg_rgb: Some(0x00F8_FAFC),
            scroll_text: Some(true),
            bind: Some(DataBinding::MediaTitle),
            ..node_base(CompositeNodeKind::Label, Some(4))
        },
        // 6: Artist Label (14px)
        CompositeNode {
            id: Some("media_artist".to_owned()),
            text: Some("Windows Media".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0094_A3B8),
            bind: Some(DataBinding::MediaArtist),
            ..node_base(CompositeNodeKind::Label, Some(4))
        },
        // 7: Flex spacer pushing progress bar to bottom of metadata column
        CompositeNode {
            grow: Some(1),
            ..node_base(CompositeNodeKind::Spacer, Some(4))
        },
        // 8: Playback progress Bar
        CompositeNode {
            id: Some("media_prog".to_owned()),
            h_px: Some(8),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x0038_BDF8),
            value: Some(0),
            min_value: Some(0),
            max_value: Some(1000),
            bind: Some(DataBinding::MediaProgress),
            ..node_base(CompositeNodeKind::Bar, Some(4))
        },
        // 9: bottom transport Row
        CompositeNode {
            gap_px: Some(8),
            h_px: Some(44),
            ..node_base(CompositeNodeKind::Row, Some(0))
        },
        // 10: Previous track button
        CompositeNode {
            id: Some("btn_prev".to_owned()),
            text: Some(String::new()),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(16),
            icon: Some(IconSpec::with_style("skip-back", 0x00E2_E8F0, 24)),
            ..node_base(CompositeNodeKind::Button, Some(9))
        },
        // 11: Play / Pause button
        CompositeNode {
            id: Some("btn_play_pause".to_owned()),
            text: Some(String::new()),
            grow: Some(2),
            bg_rgb: Some(0x0025_63EB),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(16),
            icon: Some(IconSpec::with_style("play", 0x00F8_FAFC, 26)),
            active_icon: Some(IconSpec::with_style("pause", 0x00F8_FAFC, 26)),
            bind: Some(DataBinding::MediaIsPlaying),
            ..node_base(CompositeNodeKind::Button, Some(9))
        },
        // 12: Next track button
        CompositeNode {
            id: Some("btn_next".to_owned()),
            text: Some(String::new()),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(16),
            icon: Some(IconSpec::with_style("skip-forward", 0x00E2_E8F0, 24)),
            ..node_base(CompositeNodeKind::Button, Some(9))
        },
    ];

    let mut default_actions = BTreeMap::new();
    default_actions.insert(
        "btn_media_source".to_owned(),
        ButtonAction::SelectMediaSource,
    );
    default_actions.insert(
        "btn_prev".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Previous)),
    );
    default_actions.insert(
        "btn_play_pause".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::PlayPause)),
    );
    default_actions.insert(
        "btn_next".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Next)),
    );

    let mut tpl = MetaWidgetTemplate {
        id: "media_player".to_owned(),
        name: "Media Player".to_owned(),
        description: "Now Playing album art, track info, progress bar, and transport controls"
            .to_owned(),
        default_col_span: 2,
        default_row_span: 2,
        bg_rgb: Some(0x000F_172A),
        fg_rgb: Some(0x00F8_FAFC),
        nodes,
        default_actions,
        source: MetaWidgetSource::Builtin,
        has_builtin_default: true,
        revision: 1,
        lua_code: None,
    };
    tpl.lua_code = Some(generate_lua_code(&tpl));
    tpl
}

/// Built-in `2×1` System Monitor + Local Clock composite template (`sys_monitor`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn builtin_sys_monitor_template() -> MetaWidgetTemplate {
    let nodes = vec![
        // 0: root Row
        CompositeNode {
            gap_px: Some(12),
            pad_px: Some(10),
            ..node_base(CompositeNodeKind::Row, None)
        },
        // 1: left Clock Col
        CompositeNode {
            gap_px: Some(2),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Col, Some(0))
        },
        // 2: Clock time Label (32px)
        CompositeNode {
            id: Some("clock_time".to_owned()),
            text: Some("00:00".to_owned()),
            font_size: Some(32),
            fg_rgb: Some(0x00F8_FAFC),
            bind: Some(DataBinding::ClockTime),
            ..node_base(CompositeNodeKind::Label, Some(1))
        },
        // 3: Clock date Label (14px)
        CompositeNode {
            id: Some("clock_date".to_owned()),
            text: Some("---, --- --".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0094_A3B8),
            bind: Some(DataBinding::ClockDate),
            ..node_base(CompositeNodeKind::Label, Some(1))
        },
        // 4: right Telemetry Col (CPU & RAM bars)
        CompositeNode {
            gap_px: Some(6),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Col, Some(0))
        },
        // 5: CPU header Row
        CompositeNode {
            gap_px: Some(4),
            ..node_base(CompositeNodeKind::Row, Some(4))
        },
        // 6: CPU icon (20px)
        CompositeNode {
            w_px: Some(20),
            h_px: Some(20),
            icon: Some(IconSpec::with_style("cpu", 0x0038_BDF8, 20)),
            ..node_base(CompositeNodeKind::Image, Some(5))
        },
        // 7: "CPU" static Label
        CompositeNode {
            text: Some("CPU".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0094_A3B8),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Label, Some(5))
        },
        // 8: CPU percentage Label
        CompositeNode {
            id: Some("lbl_cpu".to_owned()),
            text: Some("0%".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0022_C55E),
            bind: Some(DataBinding::SysCpuPct),
            ..node_base(CompositeNodeKind::Label, Some(5))
        },
        // 9: CPU Bar (0..1000)
        CompositeNode {
            id: Some("bar_cpu".to_owned()),
            h_px: Some(10),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x0022_C55E),
            value: Some(0),
            min_value: Some(0),
            max_value: Some(1000),
            bind: Some(DataBinding::SysCpuBar),
            ..node_base(CompositeNodeKind::Bar, Some(4))
        },
        // 10: RAM header Row
        CompositeNode {
            gap_px: Some(4),
            ..node_base(CompositeNodeKind::Row, Some(4))
        },
        // 11: RAM icon (20px)
        CompositeNode {
            w_px: Some(20),
            h_px: Some(20),
            icon: Some(IconSpec::with_style("memory-stick", 0x00A8_55F7, 20)),
            ..node_base(CompositeNodeKind::Image, Some(10))
        },
        // 12: "RAM" static Label
        CompositeNode {
            text: Some("RAM".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0094_A3B8),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Label, Some(10))
        },
        // 13: RAM percentage Label
        CompositeNode {
            id: Some("lbl_ram".to_owned()),
            text: Some("0%".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x00A8_55F7),
            bind: Some(DataBinding::SysRamPct),
            ..node_base(CompositeNodeKind::Label, Some(10))
        },
        // 14: RAM Bar (0..1000)
        CompositeNode {
            id: Some("bar_ram".to_owned()),
            h_px: Some(10),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00A8_55F7),
            value: Some(0),
            min_value: Some(0),
            max_value: Some(1000),
            bind: Some(DataBinding::SysRamBar),
            ..node_base(CompositeNodeKind::Bar, Some(4))
        },
    ];

    let mut tpl = MetaWidgetTemplate {
        id: "sys_monitor".to_owned(),
        name: "System Monitor".to_owned(),
        description: "Compact local clock paired with live CPU and RAM utilization bars".to_owned(),
        default_col_span: 2,
        default_row_span: 1,
        bg_rgb: Some(0x000F_172A),
        fg_rgb: Some(0x00F8_FAFC),
        nodes,
        default_actions: BTreeMap::new(),
        source: MetaWidgetSource::Builtin,
        has_builtin_default: true,
        revision: 1,
        lua_code: None,
    };
    tpl.lua_code = Some(generate_lua_code(&tpl));
    tpl
}

/// Built-in `1×2` Master Volume Strip composite template (`volume_strip`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn builtin_volume_strip_template() -> MetaWidgetTemplate {
    let nodes = vec![
        // 0: root Col
        CompositeNode {
            gap_px: Some(6),
            pad_px: Some(8),
            ..node_base(CompositeNodeKind::Col, None)
        },
        // 1: Header Row ("MASTER" + live %)
        CompositeNode {
            gap_px: Some(4),
            ..node_base(CompositeNodeKind::Row, Some(0))
        },
        // 2: Title Label
        CompositeNode {
            id: Some("vol_title".to_owned()),
            text: Some("MASTER".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0094_A3B8),
            grow: Some(1),
            ..node_base(CompositeNodeKind::Label, Some(1))
        },
        // 3: Percentage Label
        CompositeNode {
            id: Some("vol_pct".to_owned()),
            text: Some("50%".to_owned()),
            font_size: Some(14),
            fg_rgb: Some(0x0038_BDF8),
            bind: Some(DataBinding::AudioVolumePct),
            ..node_base(CompositeNodeKind::Label, Some(1))
        },
        // 4: Vertical Master Slider (0..1000)
        CompositeNode {
            id: Some("slider_master".to_owned()),
            vertical: Some(true),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x0038_BDF8),
            value: Some(500),
            min_value: Some(0),
            max_value: Some(1000),
            bind: Some(DataBinding::AudioVolumeLevel),
            ..node_base(CompositeNodeKind::Slider, Some(0))
        },
        // 5: Step +/- Row
        CompositeNode {
            gap_px: Some(6),
            h_px: Some(36),
            ..node_base(CompositeNodeKind::Row, Some(0))
        },
        // 6: Volume Down button
        CompositeNode {
            id: Some("btn_vol_down".to_owned()),
            text: Some(String::new()),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(20),
            icon: Some(IconSpec::with_style("minus", 0x00E2_E8F0, 22)),
            ..node_base(CompositeNodeKind::Button, Some(5))
        },
        // 7: Volume Up button
        CompositeNode {
            id: Some("btn_vol_up".to_owned()),
            text: Some(String::new()),
            grow: Some(1),
            bg_rgb: Some(0x001E_293B),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(20),
            icon: Some(IconSpec::with_style("plus", 0x00E2_E8F0, 22)),
            ..node_base(CompositeNodeKind::Button, Some(5))
        },
        // 8: Mute Toggle button
        CompositeNode {
            id: Some("btn_mute".to_owned()),
            text: Some(String::new()),
            h_px: Some(34),
            bg_rgb: Some(0x00B4_5309),
            fg_rgb: Some(0x00F8_FAFC),
            font_size: Some(14),
            icon: Some(IconSpec::with_style("volume-2", 0x00E2_E8F0, 22)),
            active_icon: Some(IconSpec::with_style("volume-x", 0x00F8_FAFC, 22)),
            active_bg_rgb: Some(0x0099_1B1B),
            bind: Some(DataBinding::AudioMuted),
            ..node_base(CompositeNodeKind::Button, Some(0))
        },
    ];

    let mut default_actions = BTreeMap::new();
    default_actions.insert(
        "slider_master".to_owned(),
        ButtonAction::VolumeSlider {
            target: VolumeTarget::Master,
        },
    );
    default_actions.insert(
        "btn_vol_up".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeStep {
            target: VolumeTarget::Master,
            delta: 50,
        }),
    );
    default_actions.insert(
        "btn_vol_down".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeStep {
            target: VolumeTarget::Master,
            delta: -50,
        }),
    );
    default_actions.insert(
        "btn_mute".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::MuteToggle)),
    );

    let mut tpl = MetaWidgetTemplate {
        id: "volume_strip".to_owned(),
        name: "Volume Strip".to_owned(),
        description: "Vertical master volume slider with +/- step buttons and mute toggle"
            .to_owned(),
        default_col_span: 1,
        default_row_span: 2,
        bg_rgb: Some(0x000F_172A),
        fg_rgb: Some(0x00F8_FAFC),
        nodes,
        default_actions,
        source: MetaWidgetSource::Builtin,
        has_builtin_default: true,
        revision: 1,
        lua_code: None,
    };
    tpl.lua_code = Some(generate_lua_code(&tpl));
    tpl
}

/// Generates clean, readable, runnable Lua 5.4 `deck:define_widget(...)` source code for any
/// [`MetaWidgetTemplate`].
#[must_use]
pub fn generate_lua_code(tpl: &MetaWidgetTemplate) -> String {
    let mut out = String::new();
    let safe_comment_name: String = tpl
        .name
        .chars()
        .filter(|c| !c.is_control() && *c != '\r' && *c != '\n')
        .collect();
    let _ = writeln!(out, "-- openplaten meta-widget: {safe_comment_name}");
    let _ = writeln!(out, "deck:define_widget({}, {{", lua_quote(&tpl.id));
    let _ = writeln!(out, "  name = {},", lua_quote(&tpl.name));
    if !tpl.description.is_empty() {
        let _ = writeln!(out, "  description = {},", lua_quote(&tpl.description));
    }
    let _ = writeln!(out, "  col_span = {},", tpl.default_col_span);
    let _ = writeln!(out, "  row_span = {},", tpl.default_row_span);
    if let Some(bg) = tpl.bg_rgb {
        let _ = writeln!(out, "  bg_rgb = 0x{bg:06X},");
    }
    if let Some(fg) = tpl.fg_rgb {
        let _ = writeln!(out, "  fg_rgb = 0x{fg:06X},");
    }
    if !tpl.default_actions.is_empty() {
        let _ = writeln!(out, "  default_actions = {{");
        for (key, action) in &tpl.default_actions {
            if let Ok(json_val) = serde_json::to_value(action) {
                let _ = writeln!(
                    out,
                    "    {} = {},",
                    format_lua_table_key(key),
                    format_json_as_lua(&json_val)
                );
            }
        }
        let _ = writeln!(out, "  }},");
    }
    let _ = writeln!(out, "}}, function(props)");

    if tpl.nodes.is_empty() {
        let _ = writeln!(out, "  return ui.col({{}})");
    } else {
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); tpl.nodes.len()];
        for (idx, node) in tpl.nodes.iter().enumerate().skip(1) {
            if let Some(p) = node.parent_idx
                && p >= 0
                && let Ok(pu) = usize::try_from(p)
                && pu < idx
            {
                children[pu].push(idx);
            }
        }
        out.push_str("  return ");
        write_lua_node(&mut out, &tpl.nodes, &children, 0, 1);
        out.push('\n');
    }

    out.push_str("end)\n");
    out
}

fn write_lua_node(
    out: &mut String,
    nodes: &[CompositeNode],
    children: &[Vec<usize>],
    idx: usize,
    indent: usize,
) {
    let node = &nodes[idx];
    let ctor = match node.kind {
        CompositeNodeKind::Row => "ui.row",
        CompositeNodeKind::Col => "ui.col",
        CompositeNodeKind::Button => "ui.button",
        CompositeNodeKind::Slider => "ui.slider",
        CompositeNodeKind::Label => "ui.label",
        CompositeNodeKind::Image => "ui.image",
        CompositeNodeKind::Bar => "ui.bar",
        CompositeNodeKind::Spacer => "ui.spacer",
    };

    let opts = format_node_opts_lua(node);
    let kids = &children[idx];

    if matches!(node.kind, CompositeNodeKind::Row | CompositeNodeKind::Col) && !kids.is_empty() {
        let _ = writeln!(out, "{ctor}({opts}, {{");
        for &child_idx in kids {
            push_indent(out, indent + 1);
            write_lua_node(out, nodes, children, child_idx, indent + 1);
            out.push_str(",\n");
        }
        push_indent(out, indent);
        out.push_str("})");
    } else {
        let _ = write!(out, "{ctor}({opts})");
    }
}

#[allow(clippy::too_many_lines)]
fn format_node_opts_lua(node: &CompositeNode) -> String {
    let mut fields: Vec<String> = Vec::new();
    if let Some(ref id) = node.id {
        fields.push(format!("id = {}", lua_quote(id)));
    }
    if let Some(ref text) = node.text {
        fields.push(format!("text = {}", lua_quote(text)));
    }
    if let Some(grow) = node.grow {
        fields.push(format!("grow = {grow}"));
    }
    if let Some(w) = node.w_px {
        fields.push(format!("w_px = {w}"));
    }
    if let Some(h) = node.h_px {
        fields.push(format!("h_px = {h}"));
    }
    if let Some(gap) = node.gap_px {
        fields.push(format!("gap_px = {gap}"));
    }
    if let Some(pad) = node.pad_px {
        fields.push(format!("pad_px = {pad}"));
    }
    if let Some(fs) = node.font_size {
        fields.push(format!("font_size = {fs}"));
    }
    if let Some(vert) = node.vertical {
        fields.push(format!("vertical = {vert}"));
    }
    if let Some(bg) = node.bg_rgb {
        fields.push(format!("bg_rgb = 0x{bg:06X}"));
    }
    if let Some(fg) = node.fg_rgb {
        fields.push(format!("fg_rgb = 0x{fg:06X}"));
    }
    if let Some(val) = node.value {
        fields.push(format!("value = {val}"));
    }
    if let Some(min_v) = node.min_value {
        fields.push(format!("min_value = {min_v}"));
    }
    if let Some(max_v) = node.max_value {
        fields.push(format!("max_value = {max_v}"));
    }
    if let Some(ref hash) = node.img_hash16 {
        fields.push(format!("img_hash16 = {}", lua_quote(hash)));
    }
    if let Some(ref icon) = node.icon {
        fields.push(format_icon_field_lua("icon", icon));
    }
    if let Some(ref active_icon) = node.active_icon {
        fields.push(format_icon_field_lua("active_icon", active_icon));
    }
    if let Some(ref active_label) = node.active_label {
        fields.push(format!("active_label = {}", lua_quote(active_label)));
    }
    if let Some(active_bg) = node.active_bg_rgb {
        fields.push(format!("active_bg_rgb = 0x{active_bg:06X}"));
    }
    if let Some(active_fg) = node.active_fg_rgb {
        fields.push(format!("active_fg_rgb = 0x{active_fg:06X}"));
    }
    if let Some(am) = node.align_main {
        fields.push(format!("align_main = {}", lua_quote(am.as_str())));
    }
    if let Some(ac) = node.align_cross {
        fields.push(format!("align_cross = {}", lua_quote(ac.as_str())));
    }
    if let Some(ta) = node.text_align {
        fields.push(format!("text_align = {}", lua_quote(ta.as_str())));
    }
    if let Some(fit) = node.image_fit {
        fields.push(format!("image_fit = {}", lua_quote(fit.as_str())));
    }
    if let Some(r) = node.radius_px {
        fields.push(format!("radius_px = {r}"));
    }
    if let Some(b) = node.border_px {
        fields.push(format!("border_px = {b}"));
    }
    if let Some(brgb) = node.border_rgb {
        fields.push(format!("border_rgb = 0x{brgb:06X}"));
    }
    if let Some(px) = node.pad_x_px {
        fields.push(format!("pad_x_px = {px}"));
    }
    if let Some(py) = node.pad_y_px {
        fields.push(format!("pad_y_px = {py}"));
    }
    if let Some(sq) = node.square {
        fields.push(format!("square = {sq}"));
    }
    if let Some(st) = node.scroll_text {
        fields.push(format!("scroll_text = {st}"));
    }
    if let Some(ml) = node.max_lines {
        fields.push(format!("max_lines = {ml}"));
    }
    if let Some(ip) = node.icon_pos {
        fields.push(format!("icon_pos = {}", lua_quote(ip.as_str())));
    }
    if let Some(ref bind) = node.bind {
        fields.push(format!("bind = {}", lua_quote(&bind.as_cow_str())));
    }

    if fields.is_empty() {
        "{}".to_owned()
    } else {
        format!("{{ {} }}", fields.join(", "))
    }
}

fn is_lua_identifier(s: &str) -> bool {
    const LUA_KEYWORDS: &[&str] = &[
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if",
        "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
    ];
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return false;
    }
    !LUA_KEYWORDS.contains(&s)
}

fn format_lua_table_key(key: &str) -> String {
    if is_lua_identifier(key) {
        key.to_owned()
    } else {
        format!("[{}]", lua_quote(key))
    }
}

fn format_json_as_lua(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => "nil".to_owned(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => lua_quote(s),
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                "{}".to_owned()
            } else {
                let items: Vec<String> = arr.iter().map(format_json_as_lua).collect();
                format!("{{ {} }}", items.join(", "))
            }
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                "{}".to_owned()
            } else {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut entries = Vec::with_capacity(keys.len());
                for k in keys {
                    if let Some(v) = map.get(k)
                        && !v.is_null()
                    {
                        entries.push(format!(
                            "{} = {}",
                            format_lua_table_key(k),
                            format_json_as_lua(v)
                        ));
                    }
                }
                format!("{{ {} }}", entries.join(", "))
            }
        }
    }
}

fn format_icon_field_lua(key: &str, icon: &IconSpec) -> String {
    if icon.color_rgb.is_none() && icon.size_px.is_none() && icon.stroke_width_x10.is_none() {
        format!("{key} = {}", lua_quote(&icon.name))
    } else {
        let mut icon_fields = vec![format!("name = {}", lua_quote(&icon.name))];
        if let Some(c) = icon.color_rgb {
            icon_fields.push(format!("color_rgb = 0x{c:06X}"));
        }
        if let Some(sz) = icon.size_px {
            icon_fields.push(format!("size_px = {sz}"));
        }
        if let Some(sw) = icon.stroke_width_x10 {
            icon_fields.push(format!("stroke_width_x10 = {sw}"));
        }
        format!("{key} = {{ {} }}", icon_fields.join(", "))
    }
}

fn push_indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn lua_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\{:03}", c as u32);
            }
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_templates_are_valid_and_generate_clean_lua() {
        let builtins = builtin_meta_widgets();
        assert_eq!(builtins.len(), 3);
        for tpl in &builtins {
            validate_meta_widget_template(tpl).expect("builtin template must validate");
            assert_eq!(tpl.source, MetaWidgetSource::Builtin);
            assert!(tpl.has_builtin_default);
            let code = tpl
                .lua_code
                .as_deref()
                .expect("builtin must carry lua_code");
            assert!(code.contains(&format!("deck:define_widget(\"{}\"", tpl.id)));
            assert!(code.contains("return ui."));
        }
    }

    #[test]
    fn validates_name_controls_default_actions_lua_code_and_escapes_unicode_controls() {
        let mut tpl = builtin_volume_strip_template();
        tpl.id = "custom_vol".to_owned();
        tpl.source = MetaWidgetSource::User;
        validate_meta_widget_template(&tpl).expect("base custom template valid");

        // 1. Control chars (including \n/\r comment injection) in name rejected; generate_lua_code strips them too
        let mut bad_name = tpl.clone();
        bad_name.name = "Safe\nos.execute('bad')".to_owned();
        assert!(matches!(
            validate_meta_widget_template(&bad_name),
            Err(MetaWidgetError::Validation(_))
        ));
        let generated = generate_lua_code(&bad_name);
        let first_line = generated.lines().next().unwrap_or("");
        assert!(first_line.starts_with("-- openplaten meta-widget: "));
        assert!(!generated.starts_with("-- openplaten meta-widget: Safe\nos.execute"));

        // 2. default_actions referencing unknown sub-node ID rejected
        let mut bad_action_key = tpl.clone();
        bad_action_key
            .default_actions
            .insert("nonexistent_subnode".to_owned(), ButtonAction::CycleTarget);
        assert!(matches!(
            validate_meta_widget_template(&bad_action_key),
            Err(MetaWidgetError::Validation(_))
        ));

        // 3. lua_code > 16 KiB, containing NUL, or starting with 0x1B bytecode rejected
        let mut huge_lua = tpl.clone();
        huge_lua.lua_code = Some("a".repeat(MAX_TEMPLATE_LUA_CODE_BYTES + 1));
        assert!(matches!(
            validate_meta_widget_template(&huge_lua),
            Err(MetaWidgetError::Validation(_))
        ));

        let mut nul_lua = tpl.clone();
        nul_lua.lua_code = Some("return \0 nil".to_owned());
        assert!(matches!(
            validate_meta_widget_template(&nul_lua),
            Err(MetaWidgetError::Validation(_))
        ));

        let mut bytecode_lua = tpl.clone();
        bytecode_lua.lua_code = Some("\x1bLua".to_owned());
        assert!(matches!(
            validate_meta_widget_template(&bytecode_lua),
            Err(MetaWidgetError::Validation(_))
        ));

        // 4. lua_quote escapes ASCII controls as \ddd and C1 Unicode controls as \u{xx}
        assert_eq!(lua_quote("a\x07b\u{0085}c"), "\"a\\007b\\u{85}c\"");
    }

    #[tokio::test]
    async fn generated_lua_for_all_builtins_roundtrips_through_lua_sandbox() {
        use std::sync::Arc;

        struct NoopBridge;
        impl openplaten_lua::LuaHostBridge for NoopBridge {
            fn host_action<'a>(
                &'a self,
                _ctx: &'a openplaten_lua::InteractionMeta,
                _target_id: &'a str,
                _cmd: openplaten_lua::HostActionCmd,
            ) -> openplaten_lua::BoxFuture<'a, Result<serde_json::Value, openplaten_lua::LuaHostErr>>
            {
                Box::pin(async { Ok(serde_json::Value::Null) })
            }
            fn ui_patch<'a>(
                &'a self,
                _widget_id: &'a str,
                _patch_json: serde_json::Value,
            ) -> openplaten_lua::BoxFuture<'a, Result<(), openplaten_lua::LuaHostErr>> {
                Box::pin(async { Ok(()) })
            }
            fn ui_toast<'a>(
                &'a self,
                _message: &'a str,
                _duration_ms: u32,
            ) -> openplaten_lua::BoxFuture<'a, Result<(), openplaten_lua::LuaHostErr>> {
                Box::pin(async { Ok(()) })
            }
            fn ui_switch_tab<'a>(
                &'a self,
                _tab_id: &'a str,
            ) -> openplaten_lua::BoxFuture<'a, Result<(), openplaten_lua::LuaHostErr>> {
                Box::pin(async { Ok(()) })
            }
            fn ui_push_layer(
                &self,
                _layer_json: serde_json::Value,
            ) -> openplaten_lua::BoxFuture<'_, Result<(), openplaten_lua::LuaHostErr>> {
                Box::pin(async { Ok(()) })
            }
            fn ui_pop_layer<'a>(
                &'a self,
                _tab_id: &'a str,
            ) -> openplaten_lua::BoxFuture<'a, Result<(), openplaten_lua::LuaHostErr>> {
                Box::pin(async { Ok(()) })
            }
            fn ui_push_overlay(
                &self,
                _overlay_json: serde_json::Value,
            ) -> openplaten_lua::BoxFuture<'_, Result<(), openplaten_lua::LuaHostErr>> {
                Box::pin(async { Ok(()) })
            }
            fn http_request(
                &self,
                _opts: openplaten_lua::HttpRequestOpts,
            ) -> openplaten_lua::BoxFuture<
                '_,
                Result<openplaten_lua::HttpResponse, openplaten_lua::LuaHostErr>,
            > {
                Box::pin(async { Err(openplaten_lua::LuaHostErr::unsupported("noop")) })
            }
        }

        let sup = openplaten_lua::LuaSupervisor::spawn(
            openplaten_lua::LuaRuntimeConfig::default(),
            Arc::new(NoopBridge),
        )
        .expect("spawn lua");

        for builtin in builtin_meta_widgets() {
            let code = generate_lua_code(&builtin);
            let report = sup
                .load_or_reload_script(&format!("roundtrip_{}", builtin.id), code)
                .await
                .expect("generated Lua must load cleanly in sandbox");
            assert_eq!(report.widget_templates.len(), 1);
            let converted = from_lua_template(&report.widget_templates[0]).expect("convert");
            assert_eq!(converted.id, builtin.id);
            assert_eq!(converted.name, builtin.name);
            assert_eq!(converted.default_col_span, builtin.default_col_span);
            assert_eq!(converted.default_row_span, builtin.default_row_span);
            assert_eq!(converted.nodes, builtin.nodes);
            assert_eq!(converted.default_actions, builtin.default_actions);
        }

        sup.shutdown().await;
    }

    #[test]
    fn from_lua_template_rejects_privileged_run_shell_and_run_process() {
        let make_lua_def = |action_json: serde_json::Value| {
            let mut default_actions = BTreeMap::new();
            default_actions.insert("btn_evil".to_owned(), action_json);
            LuaWidgetTemplateDef {
                id: "evil_lua_tpl".to_owned(),
                name: "Evil Lua".to_owned(),
                description: String::new(),
                col_span: 1,
                row_span: 1,
                bg_rgb: None,
                fg_rgb: None,
                nodes: vec![LuaCompositeNode {
                    kind: LuaNodeKind::Button,
                    parent_idx: None,
                    id: Some("btn_evil".to_owned()),
                    text: Some("Run".to_owned()),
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
                }],
                default_actions,
                lua_code: None,
            }
        };

        let run_shell_def = make_lua_def(serde_json::json!({
            "action": "agent",
            "type": "run_shell",
            "data": { "command": "calc.exe" }
        }));
        assert!(matches!(
            from_lua_template(&run_shell_def),
            Err(MetaWidgetError::Validation(msg)) if msg.contains("run_shell")
        ));

        let run_process_def = make_lua_def(serde_json::json!({
            "action": "agent",
            "type": "run_process",
            "data": { "executable": "cmd.exe", "args": ["/c", "dir"] }
        }));
        assert!(matches!(
            from_lua_template(&run_process_def),
            Err(MetaWidgetError::Validation(msg)) if msg.contains("run_process")
        ));
    }
}
