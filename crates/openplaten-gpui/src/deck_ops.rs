//! Pure Deck Console CRUD, Tab CRUD, grid shrink blocker detection, full-footprint drop preview,
//! and 1-to-1 same-span widget swap operations.

use std::collections::{BTreeMap, HashSet};

use crate::hub_client::{
    CompositeNode, MAX_COMPOSITE_NODES_PER_TAB, MAX_WIDGET_ID_LEN, SceneDocument, TabDef, TabScope,
    WidgetDef, WidgetKind,
};
use crate::studio::is_grid_rect_open;

/// Maximum widgets allowed on a single tab (`protocol/schema.cddl`).
pub const MAX_WIDGETS_PER_TAB: usize = 24;

/// Protocol grid dimension bounds (`protocol/schema.cddl`: up to `16×12`).
pub const MIN_GRID_COLS: u8 = 2;
pub const MAX_GRID_COLS: u8 = 16;
pub const MIN_GRID_ROWS: u8 = 2;
pub const MAX_GRID_ROWS: u8 = 12;

/// Outcome of hovering a dragged widget or template over a Deck Canvas cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropFootprintKind {
    ValidMove,
    ValidSwap(String),
    Blocked,
}

/// Full multi-span footprint preview rendered on the Deck Canvas during drag-over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropFootprintPreview {
    pub col: u8,
    pub row: u8,
    pub col_span: u8,
    pub row_span: u8,
    pub kind: DropFootprintKind,
}

/// Collect every widget ID and composite sub-node ID currently referenced across `scene`.
#[must_use]
pub fn collect_all_scene_ids(scene: &SceneDocument) -> HashSet<String> {
    let mut ids = HashSet::new();
    for tab in &scene.tabs {
        for w in &tab.widgets {
            ids.insert(w.id.clone());
            for n in &w.nodes {
                if let Some(ref nid) = n.id {
                    ids.insert(nid.clone());
                }
            }
        }
    }
    ids
}

fn next_unique_id(prefix: &str, used: &HashSet<String>) -> String {
    for n in 1..=9999usize {
        let candidate = format!("{prefix}_{n}");
        if candidate.len() <= MAX_WIDGET_ID_LEN && !used.contains(&candidate) {
            return candidate;
        }
    }
    format!("{prefix}_x")
}

fn find_open_slot(tab: &TabDef, col_span: u8, row_span: u8) -> Option<(u8, u8)> {
    let cols = tab.cols.clamp(1, MAX_GRID_COLS);
    let rows = tab.rows.clamp(1, MAX_GRID_ROWS);
    let cs = col_span.clamp(1, cols);
    let rs = row_span.clamp(1, rows);
    for r in 0..=rows.saturating_sub(rs) {
        for c in 0..=cols.saturating_sub(cs) {
            if is_grid_rect_open(tab, None, c, r, cs, rs) {
                return Some((c, r));
            }
        }
    }
    None
}

/// Add a basic non-composite widget (`Button`, `Slider`, `Gauge`, `Clock`, `MediaCard`) to `tab_id`.
pub fn add_basic_widget_to_tab(
    scene: &mut SceneDocument,
    tab_id: &str,
    kind: WidgetKind,
) -> Result<String, &'static str> {
    add_basic_widget_impl(scene, tab_id, kind, None)
}

/// Add a basic non-composite widget directly at `(col, row)` on `tab_id` (used by empty-cell
/// right-click context menus). Uses preferred span if open at `(col, row)`, falling back to `1×1`.
pub fn add_basic_widget_at_cell(
    scene: &mut SceneDocument,
    tab_id: &str,
    kind: WidgetKind,
    col: u8,
    row: u8,
) -> Result<String, &'static str> {
    add_basic_widget_impl(scene, tab_id, kind, Some((col, row)))
}

#[allow(clippy::too_many_lines)]
fn add_basic_widget_impl(
    scene: &mut SceneDocument,
    tab_id: &str,
    kind: WidgetKind,
    explicit_cell: Option<(u8, u8)>,
) -> Result<String, &'static str> {
    if kind == WidgetKind::Composite {
        return Err("use Meta-Widget Studio or Library to instantiate Composite widgets");
    }
    let tab_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("active tab not found")?;
    if scene.tabs[tab_idx].widgets.len() >= MAX_WIDGETS_PER_TAB {
        return Err("tab has reached the 24-widget protocol limit");
    }

    let (pref_cols, pref_rows) = match kind {
        WidgetKind::Button | WidgetKind::Clock => (1u8, 1u8),
        WidgetKind::Slider => (1, 2),
        WidgetKind::Gauge => (2, 1),
        WidgetKind::MediaCard | WidgetKind::Composite => (2, 2),
    };

    let tab_ref = &scene.tabs[tab_idx];
    let eff_pref_c = pref_cols.min(tab_ref.cols.max(1));
    let eff_pref_r = pref_rows.min(tab_ref.rows.max(1));

    let (col, row, col_span, row_span) = if let Some((ec, er)) = explicit_cell {
        if is_grid_rect_open(tab_ref, None, ec, er, eff_pref_c, eff_pref_r) {
            (ec, er, eff_pref_c, eff_pref_r)
        } else if is_grid_rect_open(tab_ref, None, ec, er, 1, 1) {
            (ec, er, 1, 1)
        } else {
            return Err("that cell is already occupied");
        }
    } else if let Some((c, r)) = find_open_slot(tab_ref, eff_pref_c, eff_pref_r) {
        (c, r, eff_pref_c, eff_pref_r)
    } else if let Some((c, r)) = find_open_slot(tab_ref, 1, 1) {
        (c, r, 1, 1)
    } else {
        return Err("no open cell available on this tab — expand the grid or remove a widget");
    };

    let used = collect_all_scene_ids(scene);
    let (prefix, label, sublabel, bg_rgb, fg_rgb, value, min_v, max_v, bind) = match kind {
        WidgetKind::Button => (
            "btn",
            "Button",
            None,
            Some(0x001E_293B),
            Some(0x00F8_FAFC),
            None,
            None,
            None,
            None,
        ),
        WidgetKind::Slider => (
            "slider",
            "Volume",
            Some("50%".to_owned()),
            Some(0x000F_172A),
            Some(0x0038_BDF8),
            Some(500),
            Some(0),
            Some(1000),
            Some("audio.volume_level".to_owned()),
        ),
        WidgetKind::Gauge => (
            "gauge",
            "CPU",
            Some("25%".to_owned()),
            Some(0x000F_172A),
            Some(0x0022_C55E),
            Some(250),
            Some(0),
            Some(1000),
            Some("sys.cpu_bar".to_owned()),
        ),
        WidgetKind::Clock => (
            "clock",
            "Clock",
            Some("12:00".to_owned()),
            Some(0x000F_172A),
            Some(0x00F8_FAFC),
            None,
            None,
            None,
            Some("clock.time".to_owned()),
        ),
        WidgetKind::MediaCard => (
            "media",
            "Now Playing",
            Some("Artist".to_owned()),
            Some(0x000F_172A),
            Some(0x00F8_FAFC),
            None,
            None,
            None,
            Some("media.card".to_owned()),
        ),
        WidgetKind::Composite => unreachable!(),
    };

    let id = next_unique_id(prefix, &used);
    scene.tabs[tab_idx].widgets.push(WidgetDef {
        id: id.clone(),
        kind,
        label: label.to_owned(),
        sublabel,
        row,
        col,
        row_span,
        col_span,
        bg_rgb,
        fg_rgb,
        min_value: min_v,
        max_value: max_v,
        value,
        long_press_ms: None,
        img_hash16: None,
        icon: None,
        active_icon: None,
        active_label: None,
        active_bg_rgb: None,
        active_fg_rgb: None,
        bind,
        radius_px: None,
        border_px: None,
        border_rgb: None,
        nodes: Vec::new(),
        template_id: None,
        template_revision: None,
        template_node_ids: BTreeMap::new(),
        extra: BTreeMap::new(),
    });
    Ok(id)
}

fn find_nearest_open_slot(
    tab: &TabDef,
    pref_col: u8,
    pref_row: u8,
    col_span: u8,
    row_span: u8,
) -> Option<(u8, u8)> {
    let cols = tab.cols.clamp(1, MAX_GRID_COLS);
    let rows = tab.rows.clamp(1, MAX_GRID_ROWS);
    let cs = col_span.clamp(1, cols);
    let rs = row_span.clamp(1, rows);
    let mut best: Option<(usize, u8, u8)> = None;
    for r in 0..=rows.saturating_sub(rs) {
        for c in 0..=cols.saturating_sub(cs) {
            if is_grid_rect_open(tab, None, c, r, cs, rs) {
                let dist = usize::from(c.abs_diff(pref_col)) + usize::from(r.abs_diff(pref_row));
                if best.is_none_or(|(best_d, _, _)| dist < best_d) {
                    best = Some((dist, c, r));
                }
            }
        }
    }
    best.map(|(_, c, r)| (c, r))
}

fn next_unique_copy_id(base: &str, used: &mut HashSet<String>) -> String {
    let stripped = base
        .rsplit_once('_')
        .filter(|(p, s)| !p.is_empty() && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .map_or(base, |(p, _)| p);
    let max_prefix = MAX_WIDGET_ID_LEN.saturating_sub(6);
    let prefix = if stripped.len() > max_prefix {
        &stripped[..max_prefix]
    } else {
        stripped
    };
    for n in 2..=9999usize {
        let candidate = format!("{prefix}_{n}");
        if candidate.len() <= MAX_WIDGET_ID_LEN && !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
    }
    let fallback = format!("{prefix}_copy");
    used.insert(fallback.clone());
    fallback
}

/// Deep-clone `widget_id` on `tab_id` (preserving label, sublabel, colors, radius, border,
/// icons, active overrides, binding, values, composite nodes with fresh unique sub-node IDs,
/// remapped `template_node_ids`, and cloned `scene.actions`) into the nearest open grid rect.
pub fn duplicate_widget_in_tab(
    scene: &mut SceneDocument,
    tab_id: &str,
    widget_id: &str,
) -> Result<String, &'static str> {
    let tab_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("active tab not found")?;
    if scene.tabs[tab_idx].widgets.len() >= MAX_WIDGETS_PER_TAB {
        return Err("tab has reached the 24-widget protocol limit");
    }
    let orig = scene.tabs[tab_idx]
        .widgets
        .iter()
        .find(|w| w.id == widget_id)
        .cloned()
        .ok_or("selected widget not found")?;

    let tab = &scene.tabs[tab_idx];
    let (col, row, col_span, row_span) = if let Some((c, r)) =
        find_nearest_open_slot(tab, orig.col, orig.row, orig.col_span, orig.row_span)
    {
        (
            c,
            r,
            orig.col_span.min(tab.cols),
            orig.row_span.min(tab.rows),
        )
    } else if let Some((c, r)) = find_nearest_open_slot(tab, orig.col, orig.row, 1, 1) {
        (c, r, 1, 1)
    } else {
        return Err("no open cell available on this tab — expand the grid or remove a widget");
    };

    let mut used = collect_all_scene_ids(scene);
    let new_widget_id = next_unique_copy_id(&orig.id, &mut used);

    let mut cloned = orig.clone();
    cloned.id.clone_from(&new_widget_id);
    cloned.col = col;
    cloned.row = row;
    cloned.col_span = col_span;
    cloned.row_span = row_span;

    // Clone top-level action if bound
    if let Some(act) = scene.actions.get(&orig.id).cloned() {
        scene.actions.insert(new_widget_id.clone(), act);
    }

    // Remap every composite sub-node ID uniquely across the entire scene, updating
    // `template_node_ids` and cloning matching `scene.actions` entries!
    let mut sub_id_map: BTreeMap<String, String> = BTreeMap::new();
    for node in &mut cloned.nodes {
        if let Some(old_nid) = node.id.clone() {
            let new_nid = next_unique_copy_id(&old_nid, &mut used);
            if let Some(act) = scene.actions.get(&old_nid).cloned() {
                scene.actions.insert(new_nid.clone(), act);
            }
            sub_id_map.insert(old_nid, new_nid.clone());
            node.id = Some(new_nid);
        }
    }
    if !cloned.template_node_ids.is_empty() {
        for mapped_id in cloned.template_node_ids.values_mut() {
            if let Some(new_nid) = sub_id_map.get(mapped_id.as_str()) {
                mapped_id.clone_from(new_nid);
            }
        }
    }

    scene.tabs[tab_idx].widgets.push(cloned);
    Ok(new_widget_id)
}

/// Delete `widget_id` from `tab_id`, pruning any orphaned `scene.actions` belonging solely to it
/// or its composite sub-nodes. Returns the next widget ID to select on `tab_id`.
pub fn delete_widget_from_tab(
    scene: &mut SceneDocument,
    tab_id: &str,
    widget_id: &str,
) -> Result<Option<String>, &'static str> {
    let tab_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("active tab not found")?;
    let w_pos = scene.tabs[tab_idx]
        .widgets
        .iter()
        .position(|w| w.id == widget_id)
        .ok_or("widget not found")?;

    let removed = scene.tabs[tab_idx].widgets.remove(w_pos);
    let mut candidate_keys = vec![removed.id];
    for node in &removed.nodes {
        if let Some(ref nid) = node.id {
            candidate_keys.push(nid.clone());
        }
    }

    let remaining_ids = collect_all_scene_ids(scene);
    for key in candidate_keys {
        if !remaining_ids.contains(&key) {
            scene.actions.remove(&key);
        }
    }

    let next_sel = scene.tabs[tab_idx]
        .widgets
        .get(w_pos.min(scene.tabs[tab_idx].widgets.len().saturating_sub(1)))
        .map(|w| w.id.clone());
    Ok(next_sel)
}

/// Add a brand-new tab to `scene` with a unique ID and return its ID.
pub fn add_tab(scene: &mut SceneDocument) -> String {
    let existing: HashSet<&str> = scene.tabs.iter().map(|t| t.id.as_str()).collect();
    let mut n = scene.tabs.len() + 1;
    let id = loop {
        let cand = format!("tab_{n}");
        if !existing.contains(cand.as_str()) {
            break cand;
        }
        n += 1;
    };
    let title = format!("Tab {n}");
    scene.tabs.push(TabDef {
        id: id.clone(),
        title,
        scope: TabScope::Global,
        target_id: None,
        cols: 5,
        rows: 4,
        widgets: Vec::new(),
        extra: BTreeMap::new(),
    });
    id
}

/// Validate and sanitize a tab ID (`1..=64` ASCII alphanumeric / `_` / `-`).
#[must_use]
pub fn is_valid_identifier(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_WIDGET_ID_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Rename a tab's title and/or ID, updating `scene.active_tab` and any `switch_tab` actions cleanly.
pub fn rename_tab(
    scene: &mut SceneDocument,
    old_id: &str,
    new_title: &str,
    new_id: &str,
) -> Result<String, &'static str> {
    let trimmed_title = new_title.trim();
    let trimmed_id = new_id.trim();
    if trimmed_title.is_empty() {
        return Err("tab title cannot be empty");
    }
    if !is_valid_identifier(trimmed_id) {
        return Err("tab id must be 1..=64 ASCII letters, digits, `_`, or `-`");
    }
    let tab_pos = scene
        .tabs
        .iter()
        .position(|t| t.id == old_id)
        .ok_or("tab not found")?;
    if trimmed_id != old_id && scene.tabs.iter().any(|t| t.id == trimmed_id) {
        return Err("another tab already uses that ID");
    }

    trimmed_title.clone_into(&mut scene.tabs[tab_pos].title);
    if trimmed_id != old_id {
        trimmed_id.clone_into(&mut scene.tabs[tab_pos].id);
        if scene.active_tab == old_id {
            trimmed_id.clone_into(&mut scene.active_tab);
        }
        for act in scene.actions.values_mut() {
            if let Some(obj) = act.as_object_mut()
                && obj.get("action").and_then(serde_json::Value::as_str) == Some("switch_tab")
                && obj.get("tab_id").and_then(serde_json::Value::as_str) == Some(old_id)
            {
                obj.insert(
                    "tab_id".to_owned(),
                    serde_json::Value::String(trimmed_id.to_owned()),
                );
            }
        }
    }
    Ok(trimmed_id.to_owned())
}

/// Toggle a tab's scope between `Global` and `TargetBound`.
pub fn toggle_tab_scope(scene: &mut SceneDocument, tab_id: &str) -> Option<TabScope> {
    let tab = scene.tabs.iter_mut().find(|t| t.id == tab_id)?;
    tab.scope = match tab.scope {
        TabScope::Global => TabScope::TargetBound,
        TabScope::TargetBound => {
            tab.target_id = None;
            TabScope::Global
        }
    };
    Some(tab.scope)
}

/// Bind a `TargetBound` tab to a specific `target_id` (or clear it with `None`).
pub fn set_tab_target_id(
    scene: &mut SceneDocument,
    tab_id: &str,
    target_id: Option<String>,
) -> bool {
    let Some(tab) = scene.tabs.iter_mut().find(|t| t.id == tab_id) else {
        return false;
    };
    let normalized = target_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if tab.target_id == normalized {
        return false;
    }
    tab.target_id = normalized;
    true
}

/// Set `scene.active_tab` (the default boot tab on the deck) to `tab_id`.
pub fn set_default_tab(scene: &mut SceneDocument, tab_id: &str) -> bool {
    if scene.tabs.iter().any(|t| t.id == tab_id) {
        tab_id.clone_into(&mut scene.active_tab);
        true
    } else {
        false
    }
}

/// Delete `tab_id` (refusing if it is the last tab), pruning orphaned actions and any `switch_tab`
/// actions referencing the deleted tab. Returns the replacement active tab ID.
pub fn delete_tab(scene: &mut SceneDocument, tab_id: &str) -> Result<String, &'static str> {
    if scene.tabs.len() <= 1 {
        return Err("cannot delete the only tab in a scene");
    }
    let pos = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("tab not found")?;
    let removed = scene.tabs.remove(pos);

    let mut removed_keys = Vec::new();
    for w in &removed.widgets {
        removed_keys.push(w.id.clone());
        for n in &w.nodes {
            if let Some(ref nid) = n.id {
                removed_keys.push(nid.clone());
            }
        }
    }
    let remaining_ids = collect_all_scene_ids(scene);
    for key in removed_keys {
        if !remaining_ids.contains(&key) {
            scene.actions.remove(&key);
        }
    }
    scene.actions.retain(|_, v| {
        !(v.get("action").and_then(serde_json::Value::as_str) == Some("switch_tab")
            && v.get("tab_id").and_then(serde_json::Value::as_str) == Some(tab_id))
    });

    let next_id = scene
        .tabs
        .get(pos.min(scene.tabs.len().saturating_sub(1)))
        .map_or_default(|t| t.id.clone());
    if scene.active_tab == tab_id {
        scene.active_tab.clone_from(&next_id);
    }
    Ok(next_id)
}

/// Return IDs of widgets on `tab` that would be clipped if resizing to `(new_cols, new_rows)`.
#[must_use]
pub fn find_grid_shrink_blockers(tab: &TabDef, new_cols: u8, new_rows: u8) -> Vec<String> {
    let mut blockers = Vec::new();
    for w in &tab.widgets {
        let right = usize::from(w.col) + usize::from(w.col_span.max(1));
        let bottom = usize::from(w.row) + usize::from(w.row_span.max(1));
        if right > usize::from(new_cols) || bottom > usize::from(new_rows) {
            blockers.push(w.id.clone());
        }
    }
    blockers
}

/// Compute which single same-span widget (if any) occupies `(target_col, target_row, cs, rs)`.
fn find_swappable_occupant(
    tab: &TabDef,
    drag_widget_id: &str,
    target_col: u8,
    target_row: u8,
    cs: u8,
    rs: u8,
) -> Option<usize> {
    let c0 = usize::from(target_col);
    let r0 = usize::from(target_row);
    let c1 = c0 + usize::from(cs);
    let r1 = r0 + usize::from(rs);
    let mut overlapping = Vec::new();
    for (idx, w) in tab.widgets.iter().enumerate() {
        if w.id == drag_widget_id {
            continue;
        }
        let wc0 = usize::from(w.col);
        let wr0 = usize::from(w.row);
        let wc1 = wc0 + usize::from(w.col_span.max(1));
        let wr1 = wr0 + usize::from(w.row_span.max(1));
        if c0 < wc1 && c1 > wc0 && r0 < wr1 && r1 > wr0 {
            overlapping.push(idx);
        }
    }
    if overlapping.len() == 1 {
        let occ = &tab.widgets[overlapping[0]];
        if occ.col_span == cs && occ.row_span == rs {
            return Some(overlapping[0]);
        }
    }
    None
}

/// Compute full multi-span drop footprint preview (valid move, valid 1-to-1 swap, or blocked).
#[must_use]
pub fn compute_drop_preview_state(
    tab: &TabDef,
    drag_widget_id: Option<&str>,
    col_span: u8,
    row_span: u8,
    anchor_col: u8,
    anchor_row: u8,
) -> DropFootprintPreview {
    let cols = tab.cols.clamp(1, MAX_GRID_COLS);
    let rows = tab.rows.clamp(1, MAX_GRID_ROWS);
    let cs = col_span.clamp(1, cols);
    let rs = row_span.clamp(1, rows);
    let clamped_c = anchor_col.min(cols.saturating_sub(cs));
    let clamped_r = anchor_row.min(rows.saturating_sub(rs));

    if is_grid_rect_open(tab, drag_widget_id, clamped_c, clamped_r, cs, rs) {
        return DropFootprintPreview {
            col: clamped_c,
            row: clamped_r,
            col_span: cs,
            row_span: rs,
            kind: DropFootprintKind::ValidMove,
        };
    }

    if let Some(wid) = drag_widget_id
        && let Some(occ_idx) = find_swappable_occupant(tab, wid, clamped_c, clamped_r, cs, rs)
    {
        let occ = &tab.widgets[occ_idx];
        return DropFootprintPreview {
            col: occ.col,
            row: occ.row,
            col_span: cs,
            row_span: rs,
            kind: DropFootprintKind::ValidSwap(occ.id.clone()),
        };
    }

    DropFootprintPreview {
        col: clamped_c,
        row: clamped_r,
        col_span: cs,
        row_span: rs,
        kind: DropFootprintKind::Blocked,
    }
}

/// Move `widget_id` to `(dest_col, dest_row)` inside `tab`, OR perform a clean 1-to-1 Swap when
/// dropping directly onto a single same-span widget!
/// Returns `(final_col, final_row, swapped_widget_id)`.
pub fn move_or_swap_widget_to_cell(
    tab: &mut TabDef,
    widget_id: &str,
    dest_col: u8,
    dest_row: u8,
) -> Result<(u8, u8, Option<String>), &'static str> {
    let idx = tab
        .widgets
        .iter()
        .position(|w| w.id == widget_id)
        .ok_or("widget not found on active tab")?;
    let cols = tab.cols.clamp(1, MAX_GRID_COLS);
    let rows = tab.rows.clamp(1, MAX_GRID_ROWS);
    let cs = tab.widgets[idx].col_span.clamp(1, cols);
    let rs = tab.widgets[idx].row_span.clamp(1, rows);
    let old_col = tab.widgets[idx].col;
    let old_row = tab.widgets[idx].row;

    let clamped_col = dest_col.min(cols.saturating_sub(cs));
    let clamped_row = dest_row.min(rows.saturating_sub(rs));

    if is_grid_rect_open(tab, Some(widget_id), dest_col, dest_row, cs, rs) {
        tab.widgets[idx].col = dest_col;
        tab.widgets[idx].row = dest_row;
        return Ok((dest_col, dest_row, None));
    }
    if is_grid_rect_open(tab, Some(widget_id), clamped_col, clamped_row, cs, rs) {
        tab.widgets[idx].col = clamped_col;
        tab.widgets[idx].row = clamped_row;
        return Ok((clamped_col, clamped_row, None));
    }

    // 1-to-1 Swap if dropping onto a single same-span widget
    if let Some(occ_idx) = find_swappable_occupant(tab, widget_id, clamped_col, clamped_row, cs, rs)
    {
        let target_c = tab.widgets[occ_idx].col;
        let target_r = tab.widgets[occ_idx].row;
        let swapped_id = tab.widgets[occ_idx].id.clone();
        tab.widgets[occ_idx].col = old_col;
        tab.widgets[occ_idx].row = old_row;
        tab.widgets[idx].col = target_c;
        tab.widgets[idx].row = target_r;
        return Ok((target_c, target_r, Some(swapped_id)));
    }

    Err("cannot move widget: target cells overlap another widget")
}

/// One-click cohesive tile style preset for Deck Console `Color & Size` (T1-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileStylePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub bg_rgb: u32,
    pub fg_rgb: u32,
    pub border_px: u8,
    pub border_rgb: u32,
    pub radius_px: u8,
}

/// Six curated quick tile styles for instant non-technical styling.
pub const TILE_STYLE_PRESETS: [TileStylePreset; 6] = [
    TileStylePreset {
        id: "slate",
        label: "Slate",
        bg_rgb: 0x001E_293B,
        fg_rgb: 0x00F8_FAFC,
        border_px: 1,
        border_rgb: 0x0033_4155,
        radius_px: 10,
    },
    TileStylePreset {
        id: "accent",
        label: "Accent",
        bg_rgb: 0x0025_63EB,
        fg_rgb: 0x00F8_FAFC,
        border_px: 1,
        border_rgb: 0x0060_A5FA,
        radius_px: 10,
    },
    TileStylePreset {
        id: "success",
        label: "Success",
        bg_rgb: 0x0005_9669,
        fg_rgb: 0x00F8_FAFC,
        border_px: 1,
        border_rgb: 0x0034_D399,
        radius_px: 10,
    },
    TileStylePreset {
        id: "amber",
        label: "Amber",
        bg_rgb: 0x00B4_5309,
        fg_rgb: 0x00FF_FBEB,
        border_px: 1,
        border_rgb: 0x00F5_9E0B,
        radius_px: 10,
    },
    TileStylePreset {
        id: "danger",
        label: "Danger",
        bg_rgb: 0x0099_1B1B,
        fg_rgb: 0x00FE_F2F2,
        border_px: 1,
        border_rgb: 0x00EF_4444,
        radius_px: 10,
    },
    TileStylePreset {
        id: "outline",
        label: "Outline",
        bg_rgb: 0x000F_172A,
        fg_rgb: 0x00E2_E8F0,
        border_px: 2,
        border_rgb: 0x0038_BDF8,
        radius_px: 12,
    },
];

/// Apply a one-click [`TileStylePreset`] to a Deck widget.
pub const fn apply_tile_style_preset(widget: &mut WidgetDef, preset: TileStylePreset) {
    widget.bg_rgb = Some(preset.bg_rgb);
    widget.fg_rgb = Some(preset.fg_rgb);
    widget.border_px = Some(preset.border_px);
    widget.border_rgb = Some(preset.border_rgb);
    widget.radius_px = Some(preset.radius_px);
}

/// Visual styling properties copied by `Copy Style` / `Paste Style` (`Ctrl+Shift+C` / `V`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WidgetStyleClipboard {
    pub bg_rgb: Option<u32>,
    pub fg_rgb: Option<u32>,
    pub active_bg_rgb: Option<u32>,
    pub active_fg_rgb: Option<u32>,
    pub radius_px: Option<u8>,
    pub border_px: Option<u8>,
    pub border_rgb: Option<u32>,
    pub icon_color_rgb: Option<u32>,
    pub icon_size_px: Option<u16>,
    pub icon_stroke_x10: Option<u8>,
}

/// Snapshot visual styling (including active colors & icon tint/size/stroke) from `widget`.
#[must_use]
pub fn copy_widget_style(widget: &WidgetDef) -> WidgetStyleClipboard {
    let icon = widget.icon.as_ref().or(widget.active_icon.as_ref());
    WidgetStyleClipboard {
        bg_rgb: widget.bg_rgb,
        fg_rgb: widget.fg_rgb,
        active_bg_rgb: widget.active_bg_rgb,
        active_fg_rgb: widget.active_fg_rgb,
        radius_px: widget.radius_px,
        border_px: widget.border_px,
        border_rgb: widget.border_rgb,
        icon_color_rgb: icon.and_then(|i| i.color_rgb),
        icon_size_px: icon.and_then(|i| i.size_px),
        icon_stroke_x10: icon.and_then(|i| i.stroke_width_x10),
    }
}

/// Apply copied visual styling onto `widget`, preserving the target's icon glyphs and action.
pub fn paste_widget_style(widget: &mut WidgetDef, style: WidgetStyleClipboard) {
    widget.bg_rgb = style.bg_rgb;
    widget.fg_rgb = style.fg_rgb;
    widget.active_bg_rgb = style.active_bg_rgb;
    widget.active_fg_rgb = style.active_fg_rgb;
    widget.radius_px = style.radius_px;
    widget.border_px = style.border_px;
    widget.border_rgb = style.border_rgb;
    if let Some(ref mut icon) = widget.icon {
        icon.color_rgb = style.icon_color_rgb;
        icon.size_px = style.icon_size_px;
        icon.stroke_width_x10 = style.icon_stroke_x10;
    }
    if let Some(ref mut active_icon) = widget.active_icon {
        active_icon.color_rgb = style.icon_color_rgb;
        active_icon.size_px = style.icon_size_px;
        active_icon.stroke_width_x10 = style.icon_stroke_x10;
    }
}

/// Snapshot visual styling from a Studio [`CompositeNode`] into a [`WidgetStyleClipboard`].
#[must_use]
pub fn copy_node_style(node: &CompositeNode) -> WidgetStyleClipboard {
    let icon = node.icon.as_ref().or(node.active_icon.as_ref());
    WidgetStyleClipboard {
        bg_rgb: node.bg_rgb,
        fg_rgb: node.fg_rgb,
        active_bg_rgb: node.active_bg_rgb,
        active_fg_rgb: node.active_fg_rgb,
        radius_px: node.radius_px,
        border_px: node.border_px,
        border_rgb: node.border_rgb,
        icon_color_rgb: icon.and_then(|i| i.color_rgb),
        icon_size_px: icon.and_then(|i| i.size_px),
        icon_stroke_x10: icon.and_then(|i| i.stroke_width_x10),
    }
}

/// Apply copied visual styling onto a Studio [`CompositeNode`], preserving its icon glyphs.
pub fn paste_node_style(node: &mut CompositeNode, style: WidgetStyleClipboard) {
    node.bg_rgb = style.bg_rgb;
    node.fg_rgb = style.fg_rgb;
    node.active_bg_rgb = style.active_bg_rgb;
    node.active_fg_rgb = style.active_fg_rgb;
    node.radius_px = style.radius_px;
    node.border_px = style.border_px;
    node.border_rgb = style.border_rgb;
    if let Some(ref mut icon) = node.icon {
        icon.color_rgb = style.icon_color_rgb;
        icon.size_px = style.icon_size_px;
        icon.stroke_width_x10 = style.icon_stroke_x10;
    }
    if let Some(ref mut active_icon) = node.active_icon {
        active_icon.color_rgb = style.icon_color_rgb;
        active_icon.size_px = style.icon_size_px;
        active_icon.stroke_width_x10 = style.icon_stroke_x10;
    }
}

/// Paste a previously copied [`WidgetDef`] (with its associated `scene.actions` entries) into
/// `tab_id` at the nearest open slot, assigning unique widget and sub-node IDs across `scene`.
pub fn paste_widget_into_tab(
    scene: &mut SceneDocument,
    tab_id: &str,
    orig: &WidgetDef,
    orig_actions: &BTreeMap<String, serde_json::Value>,
) -> Result<String, &'static str> {
    let tab_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("active tab not found")?;
    if scene.tabs[tab_idx].widgets.len() >= MAX_WIDGETS_PER_TAB {
        return Err("tab has reached the 24-widget protocol limit");
    }
    let existing_nodes: usize = scene.tabs[tab_idx]
        .widgets
        .iter()
        .map(|w| w.nodes.len())
        .sum();
    if existing_nodes.saturating_add(orig.nodes.len()) > MAX_COMPOSITE_NODES_PER_TAB {
        return Err("destination tab exceeds the 96 composite-node budget");
    }

    let tab = &scene.tabs[tab_idx];
    let (col, row, col_span, row_span) = if let Some((c, r)) =
        find_nearest_open_slot(tab, orig.col, orig.row, orig.col_span, orig.row_span)
    {
        (
            c,
            r,
            orig.col_span.min(tab.cols),
            orig.row_span.min(tab.rows),
        )
    } else if let Some((c, r)) = find_nearest_open_slot(tab, orig.col, orig.row, 1, 1) {
        (c, r, 1, 1)
    } else {
        return Err("no open cell available on this tab — expand the grid or remove a widget");
    };

    let mut used = collect_all_scene_ids(scene);
    let new_widget_id = next_unique_copy_id(&orig.id, &mut used);

    let mut cloned = orig.clone();
    cloned.id.clone_from(&new_widget_id);
    cloned.col = col;
    cloned.row = row;
    cloned.col_span = col_span;
    cloned.row_span = row_span;

    if let Some(act) = orig_actions.get(&orig.id).cloned() {
        scene.actions.insert(new_widget_id.clone(), act);
    }

    let mut sub_id_map: BTreeMap<String, String> = BTreeMap::new();
    for node in &mut cloned.nodes {
        if let Some(old_nid) = node.id.clone() {
            let new_nid = next_unique_copy_id(&old_nid, &mut used);
            if let Some(act) = orig_actions.get(&old_nid).cloned() {
                scene.actions.insert(new_nid.clone(), act);
            }
            sub_id_map.insert(old_nid, new_nid.clone());
            node.id = Some(new_nid);
        }
    }
    if !cloned.template_node_ids.is_empty() {
        for mapped_id in cloned.template_node_ids.values_mut() {
            if let Some(new_nid) = sub_id_map.get(mapped_id.as_str()) {
                mapped_id.clone_from(new_nid);
            }
        }
    }

    scene.tabs[tab_idx].widgets.push(cloned);
    Ok(new_widget_id)
}

/// Deep-clone `tab_id` right after the source tab with fresh unique widget IDs, composite
/// sub-node IDs, remapped `template_node_ids`, and cloned `scene.actions` entries.
pub fn duplicate_tab(scene: &mut SceneDocument, tab_id: &str) -> Result<String, &'static str> {
    let pos = scene
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or("tab not found")?;
    let orig_tab = scene.tabs[pos].clone();

    let used_tabs: HashSet<String> = scene.tabs.iter().map(|t| t.id.clone()).collect();
    let max_prefix = MAX_WIDGET_ID_LEN.saturating_sub(6);
    let base = if orig_tab.id.len() > max_prefix {
        &orig_tab.id[..max_prefix]
    } else {
        &orig_tab.id
    };
    let mut new_tab_id = format!("{base}_copy");
    if used_tabs.contains(&new_tab_id) {
        let mut n = 2usize;
        loop {
            let cand = format!("{base}_{n}");
            if !used_tabs.contains(&cand) {
                new_tab_id = cand;
                break;
            }
            n += 1;
        }
    }

    let mut used_ids = collect_all_scene_ids(scene);
    let mut new_widgets = Vec::with_capacity(orig_tab.widgets.len());
    for orig_w in &orig_tab.widgets {
        let new_wid = next_unique_copy_id(&orig_w.id, &mut used_ids);
        let mut cloned = orig_w.clone();
        cloned.id.clone_from(&new_wid);
        if let Some(act) = scene.actions.get(&orig_w.id).cloned() {
            scene.actions.insert(new_wid.clone(), act);
        }
        let mut sub_id_map: BTreeMap<String, String> = BTreeMap::new();
        for node in &mut cloned.nodes {
            if let Some(old_nid) = node.id.clone() {
                let next_sub_id = next_unique_copy_id(&old_nid, &mut used_ids);
                if let Some(act) = scene.actions.get(&old_nid).cloned() {
                    scene.actions.insert(next_sub_id.clone(), act);
                }
                sub_id_map.insert(old_nid, next_sub_id.clone());
                node.id = Some(next_sub_id);
            }
        }
        if !cloned.template_node_ids.is_empty() {
            for mapped_id in cloned.template_node_ids.values_mut() {
                if let Some(new_nid) = sub_id_map.get(mapped_id.as_str()) {
                    mapped_id.clone_from(new_nid);
                }
            }
        }
        new_widgets.push(cloned);
    }

    scene.tabs.insert(
        pos + 1,
        TabDef {
            id: new_tab_id.clone(),
            title: format!("{} Copy", orig_tab.title),
            scope: orig_tab.scope,
            target_id: orig_tab.target_id,
            cols: orig_tab.cols,
            rows: orig_tab.rows,
            widgets: new_widgets,
            extra: orig_tab.extra,
        },
    );
    Ok(new_tab_id)
}

/// Reset all custom color overrides on `widget` back to clean defaults.
pub const fn reset_widget_colors(widget: &mut WidgetDef) {
    widget.bg_rgb = None;
    widget.fg_rgb = None;
    widget.border_rgb = None;
    widget.active_bg_rgb = None;
    widget.active_fg_rgb = None;
}

/// Move `widget_id` from `from_tab_id` to the first open slot on `to_tab_id` (falling back to
/// `1×1` if the widget's original span does not fit). Preserves all `scene.actions` intact.
pub fn move_widget_to_tab(
    scene: &mut SceneDocument,
    from_tab_id: &str,
    to_tab_id: &str,
    widget_id: &str,
) -> Result<(u8, u8), &'static str> {
    if from_tab_id == to_tab_id {
        return Err("widget is already on that tab");
    }
    let from_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == from_tab_id)
        .ok_or("source tab not found")?;
    let to_idx = scene
        .tabs
        .iter()
        .position(|t| t.id == to_tab_id)
        .ok_or("destination tab not found")?;
    let w_pos = scene.tabs[from_idx]
        .widgets
        .iter()
        .position(|w| w.id == widget_id)
        .ok_or("widget not found")?;

    if scene.tabs[to_idx].widgets.len() >= MAX_WIDGETS_PER_TAB {
        return Err("destination tab has reached the 24-widget protocol limit");
    }

    let incoming_nodes = scene.tabs[from_idx].widgets[w_pos].nodes.len();
    let dest_nodes: usize = scene.tabs[to_idx]
        .widgets
        .iter()
        .map(|w| w.nodes.len())
        .sum();
    if dest_nodes.saturating_add(incoming_nodes) > MAX_COMPOSITE_NODES_PER_TAB {
        return Err("destination tab exceeds the 96 composite-node budget");
    }

    let orig_col_span = scene.tabs[from_idx].widgets[w_pos].col_span;
    let orig_row_span = scene.tabs[from_idx].widgets[w_pos].row_span;
    let dest_tab = &scene.tabs[to_idx];
    let fit_cols = orig_col_span.clamp(1, dest_tab.cols.max(1));
    let fit_rows = orig_row_span.clamp(1, dest_tab.rows.max(1));

    let (dest_col, dest_row, placed_cols, placed_rows) =
        if let Some((c, r)) = find_open_slot(dest_tab, fit_cols, fit_rows) {
            (c, r, fit_cols, fit_rows)
        } else if let Some((c, r)) = find_open_slot(dest_tab, 1, 1) {
            (c, r, 1, 1)
        } else {
            return Err("no open cell available on destination tab");
        };

    let mut widget = scene.tabs[from_idx].widgets.remove(w_pos);
    widget.col = dest_col;
    widget.row = dest_row;
    widget.col_span = placed_cols;
    widget.row_span = placed_rows;
    scene.tabs[to_idx].widgets.push(widget);
    Ok((dest_col, dest_row))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scene() -> SceneDocument {
        SceneDocument {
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
                cols: 5,
                rows: 4,
                widgets: Vec::new(),
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn basic_widget_add_and_delete_cleans_up_orphaned_actions() {
        let mut scene = test_scene();
        let b1 = add_basic_widget_to_tab(&mut scene, "main", WidgetKind::Button).expect("add btn");
        let s1 = add_basic_widget_to_tab(&mut scene, "main", WidgetKind::Slider).expect("add sld");
        assert_eq!(scene.tabs[0].widgets.len(), 2);

        scene
            .actions
            .insert(b1.clone(), serde_json::json!({ "action": "cycle_target" }));
        scene.actions.insert(
            s1.clone(),
            serde_json::json!({ "action": "volume_slider", "target": "master" }),
        );

        let next = delete_widget_from_tab(&mut scene, "main", &b1).expect("delete btn");
        assert_eq!(next.as_deref(), Some(s1.as_str()));
        assert!(!scene.actions.contains_key(&b1));
        assert!(scene.actions.contains_key(&s1));
    }

    #[test]
    fn tab_crud_updates_switch_tab_actions_and_prevents_deleting_last_tab() {
        let mut scene = test_scene();
        assert!(delete_tab(&mut scene, "main").is_err());

        let t2 = add_tab(&mut scene);
        assert_eq!(scene.tabs.len(), 2);

        scene.actions.insert(
            "btn_go_t2".to_owned(),
            serde_json::json!({ "action": "switch_tab", "tab_id": t2 }),
        );

        // Rename t2 -> "media"
        let renamed = rename_tab(&mut scene, &t2, "Media Deck", "media").expect("rename");
        assert_eq!(renamed, "media");
        assert_eq!(
            scene.actions["btn_go_t2"]["tab_id"],
            serde_json::json!("media")
        );

        // Toggle scope, bind target_id, & set default
        assert_eq!(
            toggle_tab_scope(&mut scene, "media"),
            Some(TabScope::TargetBound)
        );
        assert!(set_tab_target_id(
            &mut scene,
            "media",
            Some("impulse".to_owned())
        ));
        assert_eq!(scene.tabs[1].target_id.as_deref(), Some("impulse"));
        assert!(set_default_tab(&mut scene, "media"));
        assert_eq!(scene.active_tab, "media");

        // Deleting "media" cleans up switch_tab action and resets active_tab to "main"
        let fallback = delete_tab(&mut scene, "media").expect("delete media");
        assert_eq!(fallback, "main");
        assert_eq!(scene.active_tab, "main");
        assert!(!scene.actions.contains_key("btn_go_t2"));
    }

    #[test]
    fn move_or_swap_swaps_same_span_widgets_and_rejects_mismatched_spans() {
        let mut scene = test_scene();
        let w1 = add_basic_widget_to_tab(&mut scene, "main", WidgetKind::Button).expect("w1");
        let w2 = add_basic_widget_to_tab(&mut scene, "main", WidgetKind::Button).expect("w2");
        let tab = &mut scene.tabs[0];
        // w1 at (0,0), w2 at (1,0) — both 1x1
        let preview = compute_drop_preview_state(tab, Some(&w1), 1, 1, 1, 0);
        assert_eq!(preview.kind, DropFootprintKind::ValidSwap(w2.clone()));

        let (c, r, swapped) = move_or_swap_widget_to_cell(tab, &w1, 1, 0).expect("swap w1 and w2");
        assert_eq!((c, r), (1, 0));
        assert_eq!(swapped.as_deref(), Some(w2.as_str()));
        assert_eq!((tab.widgets[0].col, tab.widgets[0].row), (1, 0));
        assert_eq!((tab.widgets[1].col, tab.widgets[1].row), (0, 0));

        // Grid shrink blockers list widgets exceeding proposed grid
        tab.widgets[0].col = 4;
        tab.widgets[0].row = 3;
        let blockers = find_grid_shrink_blockers(tab, 4, 3);
        assert_eq!(blockers, vec![w1]);
    }

    #[test]
    fn duplicate_widget_deep_clones_style_composite_nodes_and_actions() {
        use crate::hub_client::{CompositeNode, CompositeNodeKind, IconSpec};

        let mut scene = test_scene();
        let mut tmap = BTreeMap::new();
        tmap.insert("btn_play".to_owned(), "btn_play".to_owned());
        scene.tabs[0].widgets.push(WidgetDef {
            id: "mw_media".to_owned(),
            kind: WidgetKind::Composite,
            label: "Media Card".to_owned(),
            sublabel: Some("Spotify".to_owned()),
            row: 0,
            col: 0,
            row_span: 2,
            col_span: 2,
            bg_rgb: Some(0x0011_2233),
            fg_rgb: Some(0x00AA_BBCC),
            min_value: None,
            max_value: None,
            value: None,
            long_press_ms: None,
            img_hash16: None,
            icon: Some(IconSpec::named("music")),
            active_icon: Some(IconSpec::named("pause")),
            active_label: Some("Playing".to_owned()),
            active_bg_rgb: Some(0x0022_3344),
            active_fg_rgb: Some(0x00FF_FFFF),
            bind: Some("media.card".to_owned()),
            radius_px: Some(14),
            border_px: Some(2),
            border_rgb: Some(0x0038_BDF8),
            nodes: vec![
                CompositeNode::new(CompositeNodeKind::Col, None),
                CompositeNode {
                    id: Some("btn_play".to_owned()),
                    text: Some("Play".to_owned()),
                    ..CompositeNode::new(CompositeNodeKind::Button, Some(0))
                },
            ],
            template_id: Some("media_player".to_owned()),
            template_revision: Some(3),
            template_node_ids: tmap,
            extra: BTreeMap::new(),
        });
        scene.actions.insert(
            "btn_play".to_owned(),
            serde_json::json!({ "action": "agent", "type": "media", "data": "play_pause" }),
        );

        let dup_id =
            duplicate_widget_in_tab(&mut scene, "main", "mw_media").expect("duplicate composite");
        assert_eq!(dup_id, "mw_media_2");
        assert_eq!(scene.tabs[0].widgets.len(), 2);

        let dup = &scene.tabs[0].widgets[1];
        assert_eq!(dup.label, "Media Card");
        assert_eq!(dup.sublabel.as_deref(), Some("Spotify"));
        assert_eq!(dup.bg_rgb, Some(0x0011_2233));
        assert_eq!(dup.radius_px, Some(14));
        assert_eq!(dup.border_px, Some(2));
        assert_eq!(dup.border_rgb, Some(0x0038_BDF8));
        assert_eq!(dup.bind.as_deref(), Some("media.card"));
        assert_eq!(dup.active_label.as_deref(), Some("Playing"));
        assert_eq!(dup.col_span, 2);
        assert_eq!(dup.row_span, 2);
        assert_ne!((dup.col, dup.row), (0, 0));

        let dup_sub_id = dup.nodes[1].id.as_deref().expect("remapped sub-node id");
        assert_ne!(dup_sub_id, "btn_play");
        assert_eq!(
            dup.template_node_ids.get("btn_play").map(String::as_str),
            Some(dup_sub_id)
        );
        assert_eq!(scene.actions.get(dup_sub_id), scene.actions.get("btn_play"));
    }

    #[test]
    fn context_menu_copy_paste_style_reset_colors_add_at_cell_and_move_to_tab() {
        let mut scene = test_scene();
        let tab2 = add_tab(&mut scene);

        // Add button directly at cell (3, 2)
        let btn_a =
            add_basic_widget_at_cell(&mut scene, "main", WidgetKind::Button, 3, 2).expect("btn_a");
        let w_a = scene.tabs[0]
            .widgets
            .iter_mut()
            .find(|w| w.id == btn_a)
            .expect("find btn_a");
        assert_eq!((w_a.col, w_a.row), (3, 2));
        w_a.bg_rgb = Some(0x0025_63EB);
        w_a.fg_rgb = Some(0x00F8_FAFC);
        w_a.radius_px = Some(14);
        w_a.border_px = Some(2);
        w_a.border_rgb = Some(0x0038_BDF8);
        let copied = copy_widget_style(w_a);

        // Adding at occupied cell (3, 2) fails cleanly
        assert!(add_basic_widget_at_cell(&mut scene, "main", WidgetKind::Clock, 3, 2).is_err());

        // Add clock at cell (0, 0) and paste style
        let clk =
            add_basic_widget_at_cell(&mut scene, "main", WidgetKind::Clock, 0, 0).expect("clk");
        let w_clk = scene.tabs[0]
            .widgets
            .iter_mut()
            .find(|w| w.id == clk)
            .expect("find clk");
        paste_widget_style(w_clk, copied);
        assert_eq!(w_clk.bg_rgb, Some(0x0025_63EB));
        assert_eq!(w_clk.radius_px, Some(14));
        assert_eq!(w_clk.border_px, Some(2));
        assert_eq!(w_clk.border_rgb, Some(0x0038_BDF8));

        // Reset colors clears RGB overrides
        reset_widget_colors(w_clk);
        assert_eq!(w_clk.bg_rgb, None);
        assert_eq!(w_clk.fg_rgb, None);
        assert_eq!(w_clk.border_rgb, None);

        // Move btn_a from main -> tab2
        scene.actions.insert(
            btn_a.clone(),
            serde_json::json!({ "action": "cycle_target" }),
        );
        let (dc, dr) = move_widget_to_tab(&mut scene, "main", &tab2, &btn_a).expect("move tab");
        assert_eq!((dc, dr), (0, 0));
        assert_eq!(scene.tabs[0].widgets.len(), 1);
        assert_eq!(scene.tabs[1].widgets.len(), 1);
        assert_eq!(scene.tabs[1].widgets[0].id, btn_a);
        assert!(scene.actions.contains_key(&btn_a));
    }

    #[test]
    fn extended_style_clipboard_preserves_active_colors_and_icon_styling_only() {
        use crate::hub_client::{CompositeNodeKind, IconSpec};

        let mut scene = test_scene();
        let a = add_basic_widget_at_cell(&mut scene, "main", WidgetKind::Button, 0, 0).expect("a");
        let b = add_basic_widget_at_cell(&mut scene, "main", WidgetKind::Button, 1, 0).expect("b");

        let wa = &mut scene.tabs[0].widgets[0];
        wa.bg_rgb = Some(0x0011_2233);
        wa.fg_rgb = Some(0x00EE_EEFF);
        wa.active_bg_rgb = Some(0x0099_1B1B);
        wa.active_fg_rgb = Some(0x00FE_F2F2);
        wa.border_px = Some(2);
        wa.border_rgb = Some(0x0038_BDF8);
        wa.radius_px = Some(14);
        wa.icon = Some(IconSpec {
            name: "play".to_owned(),
            color_rgb: Some(0x0022_C55E),
            size_px: Some(32),
            stroke_width_x10: Some(25),
        });
        let clip = copy_widget_style(wa);

        let wb = &mut scene.tabs[0].widgets[1];
        wb.icon = Some(IconSpec::named("mic"));
        paste_widget_style(wb, clip);

        assert_eq!(wb.bg_rgb, Some(0x0011_2233));
        assert_eq!(wb.fg_rgb, Some(0x00EE_EEFF));
        assert_eq!(wb.active_bg_rgb, Some(0x0099_1B1B));
        assert_eq!(wb.active_fg_rgb, Some(0x00FE_F2F2));
        assert_eq!(wb.border_px, Some(2));
        assert_eq!(wb.border_rgb, Some(0x0038_BDF8));
        assert_eq!(wb.radius_px, Some(14));
        // Target icon name stays "mic" while tint/size/stroke update!
        let icon = wb.icon.as_ref().expect("icon");
        assert_eq!(icon.name, "mic");
        assert_eq!(icon.color_rgb, Some(0x0022_C55E));
        assert_eq!(icon.size_px, Some(32));
        assert_eq!(icon.stroke_width_x10, Some(25));

        // Studio node paste works with the same clipboard
        let mut node = CompositeNode::new(CompositeNodeKind::Button, Some(0));
        node.icon = Some(IconSpec::named("pause"));
        paste_node_style(&mut node, clip);
        assert_eq!(node.active_bg_rgb, Some(0x0099_1B1B));
        assert_eq!(node.radius_px, Some(14));
        assert_eq!(node.icon.as_ref().expect("node icon").name, "pause");
        assert_eq!(node.icon.as_ref().expect("node icon").size_px, Some(32));
        let node_clip = copy_node_style(&node);
        assert_eq!(node_clip, clip);

        assert_eq!(scene.tabs[0].widgets[0].id, a);
        assert_eq!(scene.tabs[0].widgets[1].id, b);
    }

    #[test]
    fn duplicate_tab_and_paste_widget_remap_ids_and_clone_actions() {
        let mut scene = test_scene();
        let w1 = add_basic_widget_to_tab(&mut scene, "main", WidgetKind::Button).expect("w1");
        scene.actions.insert(
            w1.clone(),
            serde_json::json!({ "action": "agent", "type": "media", "data": "play_pause" }),
        );
        let orig_w = scene.tabs[0].widgets[0].clone();
        let orig_actions = scene.actions.clone();

        let new_tab = duplicate_tab(&mut scene, "main").expect("dup tab");
        assert_eq!(scene.tabs.len(), 2);
        assert_eq!(scene.tabs[1].id, new_tab);
        assert_eq!(scene.tabs[1].title, "Main Copy");
        let cloned_wid = scene.tabs[1].widgets[0].id.clone();
        assert_ne!(cloned_wid, w1);
        assert_eq!(scene.actions.get(&cloned_wid), scene.actions.get(&w1));

        let pasted_wid =
            paste_widget_into_tab(&mut scene, &new_tab, &orig_w, &orig_actions).expect("paste");
        assert_ne!(pasted_wid, w1);
        assert_ne!(pasted_wid, cloned_wid);
        assert_eq!(scene.tabs[1].widgets.len(), 2);
        assert_eq!(scene.actions.get(&pasted_wid), scene.actions.get(&w1));
    }
}
