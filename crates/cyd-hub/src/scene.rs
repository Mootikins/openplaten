//! Declarative scene graph, Phase 1B default layout, CBOR encoding, and chunked scene transfer.
//!
//! Matches `protocol/schema.cddl` (`wire_scene_document`, `wire_tab`, `wire_widget`) and
//! `docs/ARCHITECTURE.md` §4.4 & §5.1:
//! - Hub encodes only the visual scene layout into compact integer-keyed CBOR for the deck.
//! - Hub retains [`ButtonAction`] bindings server-side so the low-trust deck peripheral never
//!   authorizes or dictates OS actions directly.

use std::collections::{BTreeMap, HashSet};

use cyd_agent::{AgentCommand, HotkeyMode, KeyCode, MediaCmd, Modifier, PhysicalKey, VolumeTarget};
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

    /// Returns `true` if any tab in this scene contains a widget with identifier `widget_id`.
    #[must_use]
    pub fn has_widget(&self, widget_id: &str) -> bool {
        self.tabs
            .iter()
            .any(|t| t.widgets.iter().any(|w| w.id == widget_id))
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

    /// Collect all unique, valid 16-byte asset hashes referenced by widgets in this scene
    /// in deterministic tab/widget traversal order.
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
            }
        }
        out
    }

    /// Collect widget IDs in this scene representing master volume sliders (widgets named
    /// `"vol_master"` or `"slider_master"`, or bound to `VolumeSlider { target: Master }`).
    #[must_use]
    pub fn master_volume_widget_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        for tab in &self.tabs {
            for widget in &tab.widgets {
                let is_master = widget.id == "vol_master"
                    || widget.id == "slider_master"
                    || matches!(
                        self.actions.get(&widget.id),
                        Some(ButtonAction::VolumeSlider {
                            target: VolumeTarget::Master
                        })
                    );
                if is_master && !out.contains(&widget.id) {
                    out.push(widget.id.clone());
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
        let tabs = self
            .tabs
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

fn validate_action_no_nul(action: &ButtonAction) -> Result<(), SceneError> {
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

    for w in &tab.widgets {
        validate_widget(w, tab.cols, tab.rows, widget_ids)?;
    }
    Ok(())
}

fn validate_widget<'a>(
    w: &'a WidgetDef,
    cols: u8,
    rows: u8,
    widget_ids: &mut HashSet<&'a str>,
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
    if !widget_ids.insert(w.id.as_str()) {
        return Err(SceneError::Validation("duplicate widget id in scene"));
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

fn make_button(id: &str, label: &str, row: u8, col: u8, bg_rgb: u32) -> WidgetDef {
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
    }
}

fn make_button_span(
    id: &str,
    label: &str,
    sublabel: Option<&str>,
    pos: (u8, u8),
    span: (u8, u8),
    bg_rgb: u32,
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
    }
}

/// Build the high-density, zero-waste `6×4` default `1024×600` deck layout with two tabs:
/// - **Main (`main`)**: 2×2 Now Playing `MediaCard` + tight 2×2 media transport pad directly below,
///   center `Clock` + live `CPU`/`RAM` gauges + allowlisted `Copy`/`Paste` + `Utilities ->` switch,
///   quick action column (`Focus 25m`, `Switch PC`, `Vol 50%`, `Panic Rel`), and a compact right-edge
///   audio strip (`Vol +`, 2-cell `Master` slider, `Vol -`).
/// - **Utilities (`utilities`)**: `<- Main Deck`, quick audio presets (`Mute`, `Vol 25%`, `Vol 75%`,
///   `Vol 100%`), `Switch PC`, `Hold PTT`, `Release All`, `Stop Media`, and `Host Stats`.
///
/// Copy/Paste bindings use allowlisted `NamedHotkey` IDs (`"edit.copy"` / `"edit.paste"`)
/// rather than high-privilege `ArbitraryKeyboard`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn default_phase1b_scene() -> SceneDocument {
    let main_widgets = vec![
        // Cols 0..=1, Rows 0..=1: Live SMTC Now Playing + Album Art MediaCard (2x2)
        WidgetDef {
            id: "media_now_playing".to_owned(),
            kind: WidgetKind::MediaCard,
            label: "Nothing Playing".to_owned(),
            sublabel: Some("Windows Media".to_owned()),
            row: 0,
            col: 0,
            row_span: 2,
            col_span: 2,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00F8_FAFC),
            min_value: None,
            max_value: None,
            value: None,
            long_press_ms: None,
            img_hash16: None,
        },
        // Cols 0..=1, Rows 2..=3: Compact 2-column Media Controls directly beneath Now Playing
        make_button("btn_prev", "<< Prev", 2, 0, 0x001E_293B),
        make_button("btn_play_pause", "Play / Pause", 2, 1, 0x0025_63EB),
        make_button("btn_next", "Next >>", 3, 0, 0x001E_293B),
        make_button("btn_mute", "Mute", 3, 1, 0x00B4_5309),
        // Cols 2..=3: Live Dashboard Center (Clock, CPU/RAM Gauges, Copy/Paste, Tab Switch)
        WidgetDef {
            id: "clock_main".to_owned(),
            kind: WidgetKind::Clock,
            label: "Clock".to_owned(),
            sublabel: None,
            row: 0,
            col: 2,
            row_span: 1,
            col_span: 2,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00E2_E8F0),
            min_value: None,
            max_value: None,
            value: None,
            long_press_ms: None,
            img_hash16: None,
        },
        WidgetDef {
            id: "gauge_cpu".to_owned(),
            kind: WidgetKind::Gauge,
            label: "CPU".to_owned(),
            sublabel: Some("0%".to_owned()),
            row: 1,
            col: 2,
            row_span: 1,
            col_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x0022_C55E),
            min_value: Some(0),
            max_value: Some(1000),
            value: Some(0),
            long_press_ms: None,
            img_hash16: None,
        },
        WidgetDef {
            id: "gauge_ram".to_owned(),
            kind: WidgetKind::Gauge,
            label: "RAM".to_owned(),
            sublabel: Some("0%".to_owned()),
            row: 1,
            col: 3,
            row_span: 1,
            col_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x00A8_55F7),
            min_value: Some(0),
            max_value: Some(1000),
            value: Some(0),
            long_press_ms: None,
            img_hash16: None,
        },
        make_button("btn_copy", "Copy", 2, 2, 0x0033_4155),
        make_button("btn_paste", "Paste", 2, 3, 0x0033_4155),
        make_button_span(
            "btn_tab_utils",
            "Utilities ->",
            None,
            (3, 2),
            (1, 2),
            0x004F_46E5,
        ),
        // Col 4: Quick Actions
        make_button_span(
            "btn_focus_pomo",
            "Focus 25m",
            Some("Pomodoro"),
            (0, 4),
            (1, 1),
            0x0005_9669,
        ),
        make_button("btn_cycle_pc", "Switch PC", 1, 4, 0x007C_3AED),
        make_button("btn_resync_audio", "Vol 50%", 2, 4, 0x000F_766E),
        make_button("btn_release_keys", "Panic Rel", 3, 4, 0x0099_1B1B),
        // Col 5: Compact Audio Strip (Vol +, 2-cell Master Slider, Vol -)
        make_button("btn_vol_up", "Vol +", 0, 5, 0x001E_293B),
        WidgetDef {
            id: "slider_master".to_owned(),
            kind: WidgetKind::Slider,
            label: "Master".to_owned(),
            sublabel: Some("50%".to_owned()),
            row: 1,
            col: 5,
            row_span: 2,
            col_span: 1,
            bg_rgb: Some(0x000F_172A),
            fg_rgb: Some(0x0038_BDF8),
            min_value: Some(0),
            max_value: Some(1000),
            value: Some(500),
            long_press_ms: None,
            img_hash16: None,
        },
        make_button("btn_vol_down", "Vol -", 3, 5, 0x001E_293B),
    ];

    let utilities_widgets = vec![
        make_button_span(
            "btn_tab_main",
            "<- Main Deck",
            None,
            (0, 0),
            (1, 2),
            0x004F_46E5,
        ),
        make_button("btn_util_mute", "Mute", 0, 2, 0x00B4_5309),
        make_button("btn_util_vol_25", "Vol 25%", 0, 3, 0x001E_293B),
        make_button("btn_util_vol_75", "Vol 75%", 0, 4, 0x001E_293B),
        make_button("btn_util_vol_100", "Vol 100%", 0, 5, 0x001E_293B),
        make_button_span(
            "btn_util_cycle",
            "Switch PC",
            None,
            (1, 0),
            (1, 2),
            0x007C_3AED,
        ),
        make_button_span(
            "btn_hold_ptt",
            "Hold PTT",
            None,
            (1, 2),
            (1, 2),
            0x0005_9669,
        ),
        make_button_span(
            "btn_util_release",
            "Release All",
            None,
            (1, 4),
            (1, 2),
            0x0099_1B1B,
        ),
        make_button_span(
            "btn_util_stop",
            "Stop Media",
            None,
            (2, 0),
            (1, 2),
            0x007F_1D1D,
        ),
        make_button_span(
            "btn_util_stats",
            "Host Stats",
            None,
            (2, 2),
            (1, 2),
            0x000F_766E,
        ),
    ];

    let mut actions = BTreeMap::new();
    // Main tab actions
    actions.insert(
        "btn_play_pause".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::PlayPause)),
    );
    actions.insert(
        "btn_prev".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Previous)),
    );
    actions.insert(
        "btn_next".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::Next)),
    );
    actions.insert(
        "btn_mute".to_owned(),
        ButtonAction::Agent(AgentCommand::Media(MediaCmd::MuteToggle)),
    );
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
        "btn_resync_audio".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeSet {
            target: VolumeTarget::Master,
            level_0_to_1000: 500,
        }),
    );
    actions.insert(
        "btn_release_keys".to_owned(),
        ButtonAction::Agent(AgentCommand::ReleaseAll),
    );
    actions.insert(
        "btn_vol_up".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeStep {
            target: VolumeTarget::Master,
            delta: 50,
        }),
    );
    actions.insert(
        "slider_master".to_owned(),
        ButtonAction::VolumeSlider {
            target: VolumeTarget::Master,
        },
    );
    actions.insert(
        "btn_vol_down".to_owned(),
        ButtonAction::Agent(AgentCommand::VolumeStep {
            target: VolumeTarget::Master,
            delta: -50,
        }),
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
    fn default_phase1b_scene_matches_wire_schema_and_uses_named_hotkeys() {
        let mut scene = default_phase1b_scene();
        scene.validate().expect("default scene must be valid");
        assert_eq!(scene.tabs.len(), 2);

        let main = &scene.tabs[0];
        assert_eq!(main.id, "main");
        assert_eq!(main.cols, 6);
        assert_eq!(main.rows, 4);

        // Verify zero overlaps and 100% grid density (all 24 cells filled) on the main 6x4 tab.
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
        assert!(
            occupied.iter().flatten().all(|&cell| cell),
            "main 6x4 tab must have zero wasted cells"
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
            scene.media_card_widget_ids(),
            vec!["media_now_playing".to_owned()]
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
}
