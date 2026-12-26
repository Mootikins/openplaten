//! In-app modular Lua 5.4 script editor modal (`T1-8a`).
//!
//! Connects directly to `GET/PUT/DELETE /api/v1/scripts` and `POST /api/v1/scripts/reload` so
//! users can inspect, create, edit, delete, and transactionally hot-reload `init.lua`,
//! `components/*.lua`, `lib/*.lua`, and standalone scripts without leaving Platen.

use gpui::prelude::*;
use gpui::{Context, FontWeight, MouseButton, ScrollHandle, div, px, relative, rgb, rgba};
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::input::{Editor, Input};

use crate::hub_client::{PutScriptOutcome, ScriptEntry, ScriptKind};
use crate::icons::ui_icon;
use crate::studio::render_draggable_scrollbar_rail;
use crate::theme::{
    ACCENT, BG_ELEVATED, BG_INSET, BG_SURFACE, BORDER_STRONG, BORDER_SUBTLE, SEMANTIC_DANGER,
    SEMANTIC_LUA, SEMANTIC_SUCCESS, SEMANTIC_WARN, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::{BannerTone, ControlConsole};
use crate::ui_docs::DocsTab;
use crate::ui_shared::{action_button, danger_button, icon_action_btn, section_label};

/// Inline transactional hot-reload error surfaced on HTTP `422`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptReloadError {
    pub(crate) message: String,
    pub(crate) line: Option<u32>,
    pub(crate) previous_generation_kept: bool,
}

/// Interactive state for the modular Lua Script Editor modal.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ScriptsModalState {
    pub(crate) open: bool,
    pub(crate) scripts_dir_configured: bool,
    pub(crate) has_init_lua: bool,
    pub(crate) scripts: Vec<ScriptEntry>,
    pub(crate) active_path: Option<String>,
    pub(crate) saved_content: String,
    pub(crate) dirty: bool,
    pub(crate) loading_list: bool,
    pub(crate) loading_file: bool,
    pub(crate) saving: bool,
    pub(crate) deleting: bool,
    pub(crate) reloading: bool,
    pub(crate) pending_editor_content: Option<String>,
    pub(crate) reload_error: Option<ScriptReloadError>,
    pub(crate) general_error: Option<String>,
    pub(crate) status_note: Option<String>,
    pub(crate) new_component_name: String,
    pub(crate) pending_clear_new_name: bool,
    pub(crate) confirm_delete_path: Option<String>,
    pub(crate) request_gen: u64,
    pub(crate) tree_scroll: ScrollHandle,
}

impl ScriptsModalState {
    pub(crate) fn new() -> Self {
        Self {
            open: false,
            scripts_dir_configured: true,
            has_init_lua: false,
            scripts: Vec::new(),
            active_path: None,
            saved_content: String::new(),
            dirty: false,
            loading_list: false,
            loading_file: false,
            saving: false,
            deleting: false,
            reloading: false,
            pending_editor_content: None,
            reload_error: None,
            general_error: None,
            status_note: None,
            new_component_name: String::new(),
            pending_clear_new_name: false,
            confirm_delete_path: None,
            request_gen: 0,
            tree_scroll: ScrollHandle::new(),
        }
    }

    pub(crate) const fn is_busy(&self) -> bool {
        self.saving || self.deleting || self.reloading
    }

    pub(crate) fn active_entry(&self) -> Option<&ScriptEntry> {
        let active = self.active_path.as_deref()?;
        self.scripts.iter().find(|s| s.path == active)
    }
}

/// Append `.lua` if `raw` does not already end with a `.lua` extension.
#[must_use]
pub fn normalize_lua_script_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if std::path::Path::new(trimmed)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
    {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.lua")
    }
}

/// Normalize a user-supplied component name into `components/<slug>.lua`.
pub fn normalize_component_slug(raw: &str) -> Result<String, &'static str> {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("components/") {
        s = rest.to_owned();
    }
    if let Some(rest) = s.strip_suffix(".lua") {
        s = rest.to_owned();
    }
    let slug: String = s
        .trim()
        .chars()
        .map(|c| if c == '-' || c == ' ' { '_' } else { c })
        .collect();
    if slug.is_empty() || slug.len() > 48 {
        return Err("Component name must be 1..=48 characters");
    }
    let first = slug.as_bytes()[0];
    if !(first.is_ascii_lowercase() || first == b'_') {
        return Err("Component name must start with a letter or `_`");
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err("Use only letters, digits, `_`, or `-`");
    }
    Ok(format!("components/{slug}.lua"))
}

/// Generate a clean `deck:on(...)` starter Lua 5.4 snippet for a new component path.
#[must_use]
pub fn starter_component_lua(path: &str) -> String {
    let mod_name = path
        .trim()
        .strip_prefix("components/")
        .unwrap_or(path.trim());
    let mod_name = mod_name
        .strip_suffix(".lua")
        .or_else(|| mod_name.strip_suffix(".LUA"))
        .unwrap_or(mod_name);
    let safe_name = if mod_name.is_empty() {
        "component"
    } else {
        mod_name
    };
    format!(
        "-- Component: {path}\n\
         -- Require from init.lua with: require(\"components.{safe_name}\")\n\
         \n\
         local widget_id = \"{safe_name}_btn\"\n\
         \n\
         deck:on(widget_id, function(ctx, _event)\n\
             local state = ctx:state()\n\
             local count = (state:get(\"{safe_name}.count\") or 0) + 1\n\
             state:set(\"{safe_name}.count\", count)\n\
             ctx:ui():patch(\"lua:{safe_name}.label\", {{\n\
                 label = string.format(\"Pressed %d\", count),\n\
                 active = (count % 2) == 1,\n\
             }})\n\
             ctx:ui():toast(string.format(\"{safe_name}: %d\", count), 1500)\n\
         end)\n"
    )
}

/// Compact badge text and semantic color for a [`ScriptKind`].
#[must_use]
pub const fn script_kind_badge(kind: ScriptKind) -> (&'static str, u32) {
    let color = match kind {
        ScriptKind::Entry => ACCENT,
        ScriptKind::Component => SEMANTIC_LUA,
        ScriptKind::Lib => SEMANTIC_SUCCESS,
        ScriptKind::Standalone => TEXT_SECONDARY,
    };
    (kind.badge_label(), color)
}

/// Format structured headline and detail strings for an HTTP `422 lua_reload_failed` banner.
#[must_use]
pub fn format_script_reload_error(
    message: &str,
    line: Option<u32>,
    previous_generation_kept: bool,
) -> (String, String) {
    let headline = match line {
        Some(n) => format!("Hot-reload failed on Line {n}"),
        None => "Hot-reload failed".to_owned(),
    };
    let detail = if previous_generation_kept {
        format!("{message} — Previous live script is still running")
    } else {
        message.to_owned()
    };
    (headline, detail)
}

fn pick_default_script(scripts: &[ScriptEntry], current: Option<&str>) -> Option<String> {
    if let Some(cur) = current
        && scripts.iter().any(|s| s.path == cur)
    {
        return Some(cur.to_owned());
    }
    if let Some(init) = scripts.iter().find(|s| s.path == "init.lua") {
        return Some(init.path.clone());
    }
    scripts.first().map(|s| s.path.clone())
}

impl ControlConsole {
    /// Open the modular Lua Script Editor modal, optionally jumping directly to `target_path`.
    pub(crate) fn open_scripts_modal(
        &mut self,
        target_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.docs_modal.open = false;
        self.updates_modal.open = false;
        self.theme_popover_open = false;
        self.context_menu = None;
        self.scripts_modal.open = true;
        self.scripts_modal.general_error = None;
        self.scripts_modal.status_note = None;
        self.scripts_modal.confirm_delete_path = None;
        self.scripts_modal.loading_list = true;

        let normalized_target = target_path.map(|p| normalize_lua_script_path(&p));
        if let Some(ref path) = normalized_target {
            self.scripts_modal.reload_error = None;
            self.scripts_select_file(path.clone(), cx);
        }

        let client = self.client.clone();
        let auto_pick = normalized_target.is_none();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.list_scripts() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.scripts_modal.loading_list = false;
                match res {
                    Ok(list) => {
                        view.scripts_modal.scripts_dir_configured = list.scripts_dir_configured;
                        view.scripts_modal.has_init_lua = list.has_init_lua;
                        let pick = auto_pick.then(|| {
                            pick_default_script(
                                &list.scripts,
                                view.scripts_modal.active_path.as_deref(),
                            )
                        });
                        view.scripts_modal.scripts = list.scripts;
                        if let Some(Some(path)) = pick {
                            view.scripts_select_file(path, cx);
                        }
                    }
                    Err(err) => {
                        view.scripts_modal.general_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn close_scripts_modal(&mut self, cx: &mut Context<Self>) {
        self.scripts_modal.open = false;
        self.scripts_modal.confirm_delete_path = None;
        self.focus_root_needed = true;
        cx.notify();
    }

    pub(crate) fn on_script_editor_changed(&mut self, code: &str, cx: &mut Context<Self>) {
        let is_dirty =
            self.scripts_modal.active_path.is_some() && code != self.scripts_modal.saved_content;
        if self.scripts_modal.dirty != is_dirty {
            self.scripts_modal.dirty = is_dirty;
            cx.notify();
        }
    }

    pub(crate) fn scripts_select_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.scripts_modal.active_path = Some(path.clone());
        self.scripts_modal.loading_file = true;
        self.scripts_modal.general_error = None;
        self.scripts_modal.reload_error = None;
        self.scripts_modal.confirm_delete_path = None;
        self.scripts_modal.request_gen = self.scripts_modal.request_gen.wrapping_add(1);
        let req_gen = self.scripts_modal.request_gen;
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.get_script(&path) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.scripts_modal.request_gen != req_gen {
                    return;
                }
                view.scripts_modal.loading_file = false;
                match res {
                    Ok(resp) => {
                        view.scripts_modal.active_path = Some(resp.path);
                        view.scripts_modal.saved_content.clone_from(&resp.content);
                        view.scripts_modal.dirty = false;
                        view.scripts_modal.pending_editor_content = Some(resp.content);
                        if let Some(entry) = view.scripts_modal.active_entry()
                            && let Some(ref err_msg) = entry.error
                        {
                            view.scripts_modal.reload_error = Some(ScriptReloadError {
                                message: err_msg.clone(),
                                line: None,
                                previous_generation_kept: entry.loaded,
                            });
                        }
                    }
                    Err(err) => {
                        view.scripts_modal.general_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn scripts_save_active(&mut self, cx: &mut Context<Self>) {
        if self.scripts_modal.is_busy() {
            return;
        }
        let Some(path) = self.scripts_modal.active_path.clone() else {
            return;
        };
        let content = self.inputs.script_editor.read(cx).value().to_string();
        self.scripts_modal.saving = true;
        self.scripts_modal.general_error = None;
        self.scripts_modal.status_note = None;
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let sent_content = content.clone();
            let req_path = path.clone();
            let res = cx
                .background_executor()
                .spawn(async move { client.put_script(&req_path, &sent_content) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.scripts_modal.saving = false;
                match res {
                    Ok(PutScriptOutcome::Saved(saved)) => {
                        view.scripts_modal.saved_content = content;
                        view.scripts_modal.dirty = false;
                        view.scripts_modal.reload_error = None;
                        let note = format!(
                            "Saved & hot-reloaded {} ({} handler{}, {} timer{})",
                            saved.path,
                            saved.handlers.len(),
                            if saved.handlers.len() == 1 { "" } else { "s" },
                            saved.timers,
                            if saved.timers == 1 { "" } else { "s" },
                        );
                        view.scripts_modal.status_note = Some(note.clone());
                        view.set_banner(BannerTone::Success, note);
                        view.refresh_after_script_change(cx);
                    }
                    Ok(PutScriptOutcome::ReloadFailed {
                        message,
                        line,
                        saved,
                        previous_generation_kept,
                    }) => {
                        if saved {
                            view.scripts_modal.saved_content = content;
                            view.scripts_modal.dirty = false;
                        }
                        view.scripts_modal.reload_error = Some(ScriptReloadError {
                            message: message.clone(),
                            line,
                            previous_generation_kept,
                        });
                        let (headline, detail) =
                            format_script_reload_error(&message, line, previous_generation_kept);
                        view.set_banner(BannerTone::Error, format!("{headline}: {detail}"));
                        view.refresh_after_script_change(cx);
                    }
                    Err(err) => {
                        view.scripts_modal.general_error = Some(err.to_string());
                        view.set_banner(BannerTone::Error, err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn scripts_create_component(&mut self, cx: &mut Context<Self>) {
        if self.scripts_modal.is_busy() {
            return;
        }
        let raw = self.inputs.script_new_name.read(cx).value().to_string();
        let rel_path = match normalize_component_slug(&raw) {
            Ok(p) => p,
            Err(msg) => {
                self.scripts_modal.general_error = Some(msg.to_owned());
                cx.notify();
                return;
            }
        };
        if self
            .scripts_modal
            .scripts
            .iter()
            .any(|s| s.path == rel_path)
        {
            self.scripts_modal.general_error =
                Some(format!("`{rel_path}` already exists — opening it"));
            self.scripts_select_file(rel_path, cx);
            return;
        }

        let starter = starter_component_lua(&rel_path);
        self.scripts_modal.saving = true;
        self.scripts_modal.general_error = None;
        self.scripts_modal.reload_error = None;
        self.scripts_modal.status_note = None;
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let req_path = rel_path.clone();
            let req_body = starter.clone();
            let res = cx
                .background_executor()
                .spawn(async move { client.put_script(&req_path, &req_body) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.scripts_modal.saving = false;
                match res {
                    Ok(PutScriptOutcome::Saved(_)) => {
                        view.scripts_modal.new_component_name.clear();
                        view.scripts_modal.pending_clear_new_name = true;
                        view.scripts_modal.active_path = Some(rel_path.clone());
                        view.scripts_modal.saved_content.clone_from(&starter);
                        view.scripts_modal.dirty = false;
                        view.scripts_modal.pending_editor_content = Some(starter);
                        view.scripts_modal.status_note = Some(format!("Created {rel_path}"));
                        view.set_banner(
                            BannerTone::Success,
                            format!("Created and loaded {rel_path}"),
                        );
                        view.refresh_after_script_change(cx);
                    }
                    Ok(PutScriptOutcome::ReloadFailed {
                        message,
                        line,
                        saved,
                        previous_generation_kept,
                    }) => {
                        if saved {
                            view.scripts_modal.new_component_name.clear();
                            view.scripts_modal.pending_clear_new_name = true;
                            view.scripts_modal.active_path = Some(rel_path);
                            view.scripts_modal.saved_content.clone_from(&starter);
                            view.scripts_modal.dirty = false;
                            view.scripts_modal.pending_editor_content = Some(starter);
                        }
                        view.scripts_modal.reload_error = Some(ScriptReloadError {
                            message,
                            line,
                            previous_generation_kept,
                        });
                        view.refresh_after_script_change(cx);
                    }
                    Err(err) => {
                        view.scripts_modal.general_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn scripts_delete_active(&mut self, cx: &mut Context<Self>) {
        if self.scripts_modal.is_busy() {
            return;
        }
        let Some(path) = self.scripts_modal.active_path.clone() else {
            return;
        };
        if path == "init.lua" {
            self.scripts_modal.general_error = Some("init.lua cannot be deleted".to_owned());
            cx.notify();
            return;
        }
        if self.scripts_modal.confirm_delete_path.as_deref() != Some(path.as_str()) {
            self.scripts_modal.confirm_delete_path = Some(path);
            cx.notify();
            return;
        }

        self.scripts_modal.deleting = true;
        self.scripts_modal.confirm_delete_path = None;
        self.scripts_modal.general_error = None;
        self.scripts_modal.reload_error = None;
        self.scripts_modal.status_note = None;
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let req_path = path.clone();
            let res = cx
                .background_executor()
                .spawn(async move { client.delete_script(&req_path) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.scripts_modal.deleting = false;
                match res {
                    Ok(outcome) => {
                        view.scripts_modal.scripts.retain(|s| s.path != path);
                        let next = pick_default_script(&view.scripts_modal.scripts, None);
                        if outcome.reload_errors.is_empty() {
                            let note = format!(
                                "Deleted {} (reloaded {} script{})",
                                outcome.path,
                                outcome.reloaded_scripts.len(),
                                if outcome.reloaded_scripts.len() == 1 {
                                    ""
                                } else {
                                    "s"
                                },
                            );
                            view.scripts_modal.status_note = Some(note.clone());
                            view.set_banner(BannerTone::Success, note);
                        } else {
                            let errs = outcome
                                .reload_errors
                                .iter()
                                .map(|(k, v)| format!("{k}: {v}"))
                                .collect::<Vec<_>>()
                                .join("; ");
                            view.scripts_modal.general_error =
                                Some(format!("Deleted {}, reload errors: {errs}", outcome.path));
                            view.set_banner(
                                BannerTone::Error,
                                format!("Deleted {}, reload errors: {errs}", outcome.path),
                            );
                        }
                        if let Some(next_path) = next {
                            view.scripts_select_file(next_path, cx);
                        } else {
                            view.scripts_modal.active_path = None;
                            view.scripts_modal.saved_content.clear();
                            view.scripts_modal.dirty = false;
                            view.scripts_modal.pending_editor_content = Some(String::new());
                        }
                        view.refresh_after_script_change(cx);
                    }
                    Err(err) => {
                        view.scripts_modal.general_error = Some(err.to_string());
                        view.set_banner(BannerTone::Error, err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn scripts_reload_all(&mut self, cx: &mut Context<Self>) {
        if self.scripts_modal.is_busy() {
            return;
        }
        self.scripts_modal.reloading = true;
        self.scripts_modal.general_error = None;
        self.scripts_modal.status_note = None;
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.reload_scripts() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.scripts_modal.reloading = false;
                match res {
                    Ok(list) => {
                        let err_count = list.scripts.iter().filter(|s| s.error.is_some()).count();
                        view.scripts_modal.scripts_dir_configured = list.scripts_dir_configured;
                        view.scripts_modal.has_init_lua = list.has_init_lua;
                        view.scripts_modal.scripts = list.scripts;
                        if err_count == 0 {
                            view.scripts_modal.reload_error = None;
                            let note = format!(
                                "Reloaded all {} script(s)",
                                view.scripts_modal.scripts.len()
                            );
                            view.scripts_modal.status_note = Some(note.clone());
                            view.set_banner(BannerTone::Success, note);
                        } else {
                            let msg = format!("Reload completed with {err_count} script error(s)");
                            view.scripts_modal.general_error = Some(msg.clone());
                            view.set_banner(BannerTone::Error, msg);
                        }
                        view.refresh_after_script_change(cx);
                    }
                    Err(err) => {
                        view.scripts_modal.general_error = Some(err.to_string());
                        view.set_banner(BannerTone::Error, err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_after_script_change(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (scripts_res, live_res, meta_res) = cx
                .background_executor()
                .spawn(async move {
                    (
                        client.list_scripts(),
                        client.live_state(),
                        client.list_meta_widgets(),
                    )
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(list) = scripts_res {
                    view.scripts_modal.scripts_dir_configured = list.scripts_dir_configured;
                    view.scripts_modal.has_init_lua = list.has_init_lua;
                    view.scripts_modal.scripts = list.scripts;
                }
                if let Ok(live) = live_res {
                    view.live_state = Some(live);
                }
                if let Ok(meta) = meta_res {
                    let prev_draft = view.studio.draft.clone();
                    view.studio.sync_library(meta.templates);
                    if !view.studio.dirty && view.studio.draft != prev_draft {
                        view.inputs_sync_needed = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_scripts_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.scripts_modal.open {
            return None;
        }

        let active_path = self.scripts_modal.active_path.clone();
        let active_entry = self.scripts_modal.active_entry();
        let active_handlers = active_entry.map_or(&[][..], |e| e.handlers.as_slice());
        let is_entry = active_path.as_deref() == Some("init.lua");
        let confirming_delete = active_path.is_some()
            && self.scripts_modal.confirm_delete_path.as_deref() == active_path.as_deref();
        let is_busy = self.scripts_modal.is_busy();
        let script_count = self.scripts_modal.scripts.len();

        let tree_rows: Vec<_> = self
            .scripts_modal
            .scripts
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let path = entry.path.clone();
                let is_sel = active_path.as_deref() == Some(entry.path.as_str());
                let (kind_lbl, kind_color) = script_kind_badge(entry.kind);
                let dot_color = if entry.error.is_some() {
                    SEMANTIC_DANGER
                } else if entry.loaded {
                    SEMANTIC_SUCCESS
                } else {
                    TEXT_MUTED
                };
                div()
                    .id(("script-tree-row", idx))
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .bg(if is_sel {
                        rgba(0x38bd_f81e)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else if entry.error.is_some() {
                        rgb(SEMANTIC_DANGER)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.scripts_select_file(path.clone(), cx);
                    }))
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
                                    .gap_1p5()
                                    .min_w(px(0.0))
                                    .child(
                                        div()
                                            .size(px(7.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(rgb(dot_color)),
                                    )
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(10.5))
                                            .font_weight(if is_sel {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(entry.path.clone()),
                                    ),
                            )
                            .when(entry.error.is_some(), |el| {
                                el.child(ui_icon(IconName::CircleAlert, 11.0, SEMANTIC_DANGER))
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
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgb(BG_INSET))
                                    .text_size(px(8.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(kind_color))
                                    .child(kind_lbl),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .font_family("Consolas")
                                    .text_size(px(9.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .when(!entry.handlers.is_empty(), |el| {
                                        el.child(format!("{}h", entry.handlers.len()))
                                    })
                                    .when(entry.timers > 0, |el| {
                                        el.child(format!("{}t", entry.timers))
                                    }),
                            ),
                    )
            })
            .collect();

        let handler_pills: Vec<_> = active_handlers
            .iter()
            .take(8)
            .map(|h| {
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgba(0xa855_f71a))
                    .border_1()
                    .border_color(rgb(SEMANTIC_LUA))
                    .font_family("Consolas")
                    .text_size(px(9.5))
                    .text_color(rgb(SEMANTIC_LUA))
                    .child(h.clone())
            })
            .collect();

        Some(
            div()
                .id("scripts-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x0508_0dcc))
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_scripts_modal(cx);
                }))
                .child(
                    div()
                        .id("scripts-modal-card")
                        .w(px(1120.0))
                        .h(px(680.0))
                        .max_w_full()
                        .max_h_full()
                        .p_3()
                        .rounded_lg()
                        .bg(rgb(BG_SURFACE))
                        .border_1()
                        .border_color(rgb(BORDER_STRONG))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Modal header bar
                        .child(
                            div()
                                .flex_shrink_0()
                                .pb_2()
                                .border_b_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(ui_icon(IconName::SquareTerminal, 15.0, SEMANTIC_LUA))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(TEXT_PRIMARY))
                                                .child("Lua Scripts"),
                                        )
                                        .child(
                                            div()
                                                .font_family("Consolas")
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgb(BG_INSET))
                                                .text_size(px(10.0))
                                                .text_color(rgb(TEXT_SECONDARY))
                                                .child(format!("{script_count} files")),
                                        )
                                        .when(!self.scripts_modal.scripts_dir_configured, |el| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(rgba(0xf59e_0b1c))
                                                    .border_1()
                                                    .border_color(rgb(SEMANTIC_WARN))
                                                    .text_size(px(9.5))
                                                    .text_color(rgb(SEMANTIC_WARN))
                                                    .child("No --scripts-dir"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            action_button(
                                                "scripts-reload-all",
                                                if self.scripts_modal.reloading {
                                                    "Reloading..."
                                                } else {
                                                    "Reload All"
                                                },
                                                false,
                                            )
                                            .when(!is_busy, |el| {
                                                el.on_click(cx.listener(|view, _, _, cx| {
                                                    view.scripts_reload_all(cx);
                                                }))
                                            }),
                                        )
                                        .child(
                                            action_button("scripts-lua-docs", "? Lua Docs", false)
                                                .on_click(cx.listener(|view, _, _, cx| {
                                                    view.open_docs_modal(Some(DocsTab::LuaApi), cx);
                                                })),
                                        )
                                        .child(
                                            icon_action_btn(
                                                "scripts-close-btn",
                                                IconName::Close,
                                                None,
                                                true,
                                            )
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.close_scripts_modal(cx);
                                            })),
                                        ),
                                ),
                        )
                        // Split Body: Left file tree + Right Lua editor
                        .child(
                            div()
                                .flex_1()
                                .min_h(px(0.0))
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap_2p5()
                                .overflow_hidden()
                                // Left File Tree (~240px)
                                .child(
                                    div()
                                        .w(px(240.0))
                                        .flex_shrink_0()
                                        .h_full()
                                        .min_h(px(0.0))
                                        .p_2()
                                        .rounded_md()
                                        .bg(rgb(BG_INSET))
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_col()
                                                .gap_1()
                                                .child(section_label("+ New Component"))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            div().flex_1().min_w(px(0.0)).child(
                                                                Input::new(
                                                                    &self.inputs.script_new_name,
                                                                )
                                                                .xsmall(),
                                                            ),
                                                        )
                                                        .child(
                                                            action_button(
                                                                "scripts-new-comp-btn",
                                                                "Add",
                                                                true,
                                                            )
                                                            .when(!is_busy, |el| {
                                                                el.on_click(cx.listener(
                                                                    |view, _, _, cx| {
                                                                        view.scripts_create_component(
                                                                            cx,
                                                                        );
                                                                    },
                                                                ))
                                                            }),
                                                        ),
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
                                                        .id("scripts-tree-scroll")
                                                        .flex_1()
                                                        .min_w(px(0.0))
                                                        .h_full()
                                                        .overflow_y_scroll()
                                                        .track_scroll(
                                                            &self.scripts_modal.tree_scroll,
                                                        )
                                                        .flex()
                                                        .flex_col()
                                                        .gap_1()
                                                        .children(if tree_rows.is_empty() {
                                                            vec![
                                                                div()
                                                                    .p_2()
                                                                    .text_xs()
                                                                    .text_color(rgb(TEXT_MUTED))
                                                                    .child(
                                                                        if self
                                                                            .scripts_modal
                                                                            .loading_list
                                                                        {
                                                                            "Loading scripts..."
                                                                        } else if !self
                                                                            .scripts_modal
                                                                            .scripts_dir_configured
                                                                        {
                                                                            "Hub was started without --scripts-dir."
                                                                        } else {
                                                                            "No scripts found. Create a component above."
                                                                        },
                                                                    )
                                                                    .into_any_element(),
                                                            ]
                                                        } else {
                                                            tree_rows
                                                                .into_iter()
                                                                .map(IntoElement::into_any_element)
                                                                .collect()
                                                        }),
                                                )
                                                .child(render_draggable_scrollbar_rail(
                                                    "rail-scripts-tree",
                                                    self.scripts_modal.tree_scroll.clone(),
                                                    self.is_scrollbar_dragging("rail-scripts-tree"),
                                                    |drag, view: &mut Self, cx| {
                                                        view.start_scrollbar_drag(drag, cx);
                                                    },
                                                    cx,
                                                )),
                                        ),
                                )
                                // Right Editor Column
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .h_full()
                                        .min_h(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .gap_1p5()
                                        .overflow_hidden()
                                        // Active file toolbar
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .min_w(px(0.0))
                                                        .child(
                                                            div()
                                                                .font_family("Consolas")
                                                                .text_xs()
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(rgb(TEXT_PRIMARY))
                                                                .child(
                                                                    active_path
                                                                        .clone()
                                                                        .unwrap_or_else(|| {
                                                                            "No script selected"
                                                                                .to_owned()
                                                                        }),
                                                                ),
                                                        )
                                                        .when(self.scripts_modal.dirty, |el| {
                                                            el.child(
                                                                div()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(rgba(0xf59e_0b1c))
                                                                    .border_1()
                                                                    .border_color(rgb(
                                                                        SEMANTIC_WARN,
                                                                    ))
                                                                    .text_size(px(9.0))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(rgb(SEMANTIC_WARN))
                                                                    .child("Unsaved"),
                                                            )
                                                        })
                                                        .children(handler_pills)
                                                        .when(active_handlers.len() > 8, |el| {
                                                            el.child(
                                                                div()
                                                                    .text_size(px(9.5))
                                                                    .text_color(rgb(TEXT_MUTED))
                                                                    .child(format!(
                                                                        "+{}",
                                                                        active_handlers.len() - 8
                                                                    )),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .when(
                                                            active_path.is_some() && !is_entry,
                                                            |el| {
                                                                if confirming_delete {
                                                                    el.child(
                                                                        danger_button(
                                                                            "scripts-confirm-del",
                                                                            IconName::Delete,
                                                                            "Confirm Delete",
                                                                        )
                                                                        .on_click(cx.listener(
                                                                            |view, _, _, cx| {
                                                                                view.scripts_delete_active(cx);
                                                                            },
                                                                        )),
                                                                    )
                                                                    .child(
                                                                        action_button(
                                                                            "scripts-cancel-del",
                                                                            "Cancel",
                                                                            false,
                                                                        )
                                                                        .on_click(cx.listener(
                                                                            |view, _, _, cx| {
                                                                                view.scripts_modal
                                                                                    .confirm_delete_path =
                                                                                    None;
                                                                                cx.notify();
                                                                            },
                                                                        )),
                                                                    )
                                                                } else {
                                                                    el.child(
                                                                        danger_button(
                                                                            "scripts-delete-btn",
                                                                            IconName::Delete,
                                                                            "Delete",
                                                                        )
                                                                        .when(!is_busy, |btn| {
                                                                            btn.on_click(cx.listener(
                                                                                |view, _, _, cx| {
                                                                                    view.scripts_delete_active(cx);
                                                                                },
                                                                            ))
                                                                        }),
                                                                    )
                                                                }
                                                            },
                                                        )
                                                        .child(
                                                            action_button(
                                                                "scripts-save-btn",
                                                                if self.scripts_modal.saving {
                                                                    "Saving..."
                                                                } else {
                                                                    "Save & Hot-Reload"
                                                                },
                                                                true,
                                                            )
                                                            .when(
                                                                active_path.is_some() && !is_busy,
                                                                |btn| {
                                                                    btn.on_click(cx.listener(
                                                                        |view, _, _, cx| {
                                                                            view.scripts_save_active(
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                },
                                                            ),
                                                        ),
                                                ),
                                        )
                                        // Transactional 422 Lua error banner
                                        .when_some(
                                            self.scripts_modal.reload_error.as_ref(),
                                            |el, err| {
                                                let (headline, detail) = format_script_reload_error(
                                                    &err.message,
                                                    err.line,
                                                    err.previous_generation_kept,
                                                );
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_2p5()
                                                        .py_1p5()
                                                        .rounded_md()
                                                        .bg(rgba(0xef44_441e))
                                                        .border_1()
                                                        .border_color(rgb(SEMANTIC_DANGER))
                                                        .flex()
                                                        .flex_col()
                                                        .gap_0p5()
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_1p5()
                                                                .text_size(px(11.0))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(rgb(SEMANTIC_DANGER))
                                                                .child(ui_icon(
                                                                    IconName::CircleAlert,
                                                                    12.0,
                                                                    SEMANTIC_DANGER,
                                                                ))
                                                                .child(headline),
                                                        )
                                                        .child(
                                                            div()
                                                                .font_family("Consolas")
                                                                .text_size(px(10.0))
                                                                .text_color(rgb(TEXT_PRIMARY))
                                                                .child(detail),
                                                        ),
                                                )
                                            },
                                        )
                                        // General error banner
                                        .when_some(
                                            self.scripts_modal.general_error.as_ref(),
                                            |el, err| {
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_sm()
                                                        .bg(rgba(0xef44_4418))
                                                        .border_1()
                                                        .border_color(rgb(SEMANTIC_DANGER))
                                                        .text_size(px(10.5))
                                                        .text_color(rgb(SEMANTIC_DANGER))
                                                        .child(err.clone()),
                                                )
                                            },
                                        )
                                        // Inline save/reload status note
                                        .when_some(
                                            self.scripts_modal.status_note.as_ref(),
                                            |el, note| {
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_sm()
                                                        .bg(rgba(0x22c5_5e18))
                                                        .border_1()
                                                        .border_color(rgb(SEMANTIC_SUCCESS))
                                                        .flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .text_size(px(10.5))
                                                        .text_color(rgb(SEMANTIC_SUCCESS))
                                                        .child(ui_icon(
                                                            IconName::CircleCheck,
                                                            12.0,
                                                            SEMANTIC_SUCCESS,
                                                        ))
                                                        .child(note.clone()),
                                                )
                                            },
                                        )
                                        // Syntax-highlighted Lua 5.4 code editor
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_h(px(0.0))
                                                .w_full()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .overflow_hidden()
                                                .child(
                                                    Editor::new(&self.inputs.script_editor)
                                                        .h(relative(1.0))
                                                        .xsmall(),
                                                ),
                                        ),
                                ),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_component_slug_builds_safe_component_paths() {
        assert_eq!(
            normalize_component_slug("Pomodoro Timer").expect("spaces"),
            "components/pomodoro_timer.lua"
        );
        assert_eq!(
            normalize_component_slug("components/quick-mixer.lua").expect("prefix+ext"),
            "components/quick_mixer.lua"
        );
        assert!(normalize_component_slug("").is_err());
        assert!(normalize_component_slug("123bad").is_err());
        assert!(normalize_component_slug("../evil").is_err());
        assert!(normalize_component_slug("foo/bar").is_err());
    }

    #[test]
    fn starter_component_template_includes_deck_on_and_require_hint() {
        let code = starter_component_lua("components/pomodoro.lua");
        assert!(code.contains("require(\"components.pomodoro\")"));
        assert!(code.contains("deck:on(widget_id, function(ctx, _event)"));
        assert!(code.contains("ctx:ui():patch(\"lua:pomodoro.label\""));
        assert!(code.contains("ctx:ui():toast("));
    }

    #[test]
    fn format_script_reload_error_mentions_line_and_previous_generation() {
        let (headline, detail) = format_script_reload_error("syntax error", Some(27), true);
        assert_eq!(headline, "Hot-reload failed on Line 27");
        assert!(detail.contains("syntax error"));
        assert!(detail.contains("Previous live script is still running"));

        let (headline2, detail2) = format_script_reload_error("runtime error", None, false);
        assert_eq!(headline2, "Hot-reload failed");
        assert_eq!(detail2, "runtime error");
    }

    #[test]
    fn normalize_lua_script_path_preserves_existing_extension() {
        assert_eq!(normalize_lua_script_path("init.lua"), "init.lua");
        assert_eq!(
            normalize_lua_script_path("components/pomodoro"),
            "components/pomodoro.lua"
        );
        assert_eq!(
            normalize_lua_script_path("components/POMODORO.LUA"),
            "components/POMODORO.LUA"
        );
    }
}
