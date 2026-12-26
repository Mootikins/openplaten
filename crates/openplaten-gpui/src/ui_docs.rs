//! In-app tabbed `? Docs` reference modal (`T1-8b`).
//!
//! Embeds the repository's live Markdown documentation (`docs/LUA_API.md`, `docs/API.md`,
//! `docs/CLI.md`) alongside a generated Live Bindings catalog and Keyboard Shortcuts reference,
//! with a lightweight Markdown block renderer and live search filter.

use std::fmt::Write as _;

use gpui::prelude::*;
use gpui::{
    ClipboardItem, Context, Div, FontWeight, MouseButton, ScrollHandle, div, point, px, rgb, rgba,
};
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::input::Input;

use crate::bindings::{BindingCategory, DATA_BINDINGS};
use crate::icons::ui_icon;
use crate::studio::render_draggable_scrollbar_rail;
use crate::theme::{
    ACCENT, ACCENT_CTA, BG_ELEVATED, BG_INSET, BG_SURFACE, BORDER_STRONG, BORDER_SUBTLE,
    SEMANTIC_LUA, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::{BannerTone, ControlConsole};
use crate::ui_shared::{action_button, icon_action_btn};

const LUA_API_MD: &str = include_str!("../../../docs/LUA_API.md");
const CONTROL_API_MD: &str = include_str!("../../../docs/API.md");
const HEADLESS_CLI_MD: &str = include_str!("../../../docs/CLI.md");

const SHORTCUTS_MD: &str = "\
# Platen Keyboard Shortcuts

Shortcuts are active whenever a text input or Lua code editor is not focused (except modal `Esc`, `Ctrl+S` inside the Lua Script Editor, and `Ctrl+F` on Deck Console).

| Shortcut | Scope | Action |
|---|---|---|
| `Ctrl+F` | Deck Console | Focus Library search |
| `Ctrl+Z` | Deck / Studio | Undo last edit |
| `Ctrl+Y` / `Ctrl+Shift+Z` | Deck / Studio | Redo edit |
| `Ctrl+S` | Deck / Studio / Scripts | Push scene, save template, or save & hot-reload active Lua script |
| `Ctrl+D` | Deck / Studio | Duplicate selected widget or node |
| `Ctrl+C` / `Ctrl+V` | Deck Console | Copy / paste selected widget |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | Deck / Studio | Copy / paste styling only |
| `Delete` / `Backspace` | Deck / Studio | Delete selected widget or node |
| `Arrow Keys` | Deck Console | Nudge selected widget by 1 cell |
| `Shift+Arrow Keys` | Deck Console | Resize selected widget span by 1 cell |
| `Esc` | Global / Modals | Close active modal, popover, or menu; cancel recording; deselect |
";

/// Active documentation tab in the `? Docs` reference modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocsTab {
    LuaApi,
    ControlApi,
    HeadlessCli,
    LiveBindings,
    Shortcuts,
}

impl DocsTab {
    pub(crate) const ALL: [Self; 5] = [
        Self::LuaApi,
        Self::ControlApi,
        Self::HeadlessCli,
        Self::LiveBindings,
        Self::Shortcuts,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::LuaApi => "Lua API",
            Self::ControlApi => "Control API",
            Self::HeadlessCli => "Headless CLI",
            Self::LiveBindings => "Live Bindings",
            Self::Shortcuts => "Shortcuts",
        }
    }

    pub(crate) fn raw_markdown(self) -> String {
        match self {
            Self::LuaApi => LUA_API_MD.to_owned(),
            Self::ControlApi => CONTROL_API_MD.to_owned(),
            Self::HeadlessCli => HEADLESS_CLI_MD.to_owned(),
            Self::LiveBindings => build_live_bindings_markdown(),
            Self::Shortcuts => SHORTCUTS_MD.to_owned(),
        }
    }
}

/// Interactive state for the `? Docs` reference modal.
pub(crate) struct DocsModalState {
    pub(crate) open: bool,
    pub(crate) tab: DocsTab,
    pub(crate) search_query: String,
    pub(crate) scroll: ScrollHandle,
}

impl DocsModalState {
    pub(crate) fn new() -> Self {
        Self {
            open: false,
            tab: DocsTab::LuaApi,
            search_query: String::new(),
            scroll: ScrollHandle::new(),
        }
    }
}

/// Lightweight parsed Markdown block for styled GPUI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    Bullet(String),
    CodeBlock {
        lang: String,
        code: String,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Rule,
}

/// Generate the structured Live Bindings catalog Markdown directly from [`DATA_BINDINGS`].
#[must_use]
pub fn build_live_bindings_markdown() -> String {
    let mut out = String::from(
        "# Live Data Bindings\n\n\
         Set `bind` on any Deck widget or composite sub-node and `openplaten-hub` streams updates automatically.\n\n",
    );
    let categories = [
        BindingCategory::Media,
        BindingCategory::Audio,
        BindingCategory::System,
        BindingCategory::Clock,
        BindingCategory::HostDeck,
    ];
    for cat in categories {
        let _ = writeln!(out, "## {}", cat.label());
        out.push_str("| Key | Label | Sample |\n|---|---|---|\n");
        for spec in DATA_BINDINGS.iter().filter(|s| s.category == cat) {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} |",
                spec.key, spec.label, spec.sample_value
            );
        }
        out.push('\n');
    }
    out.push_str(
        "## Userspace Lua Bindings\n\
         | Key Pattern | Label | Sample |\n|---|---|---|\n\
         | `lua:<your.key>` | Custom Lua binding updated via `ctx:ui():patch(\"lua:<your.key>\", ...)` | `2 waiting` |\n",
    );
    out
}

fn is_table_separator_row(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return false;
    }
    trimmed.trim_matches('|').split('|').all(|cell| {
        let c = cell.trim();
        !c.is_empty() && c.bytes().all(|b| matches!(b, b'-' | b':' | b' '))
    })
}

fn split_table_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

/// Parse Markdown into headings, paragraphs, bullet rows, fenced code blocks, tables, and rules.
#[must_use]
pub fn parse_markdown_blocks(markdown: &str) -> Vec<DocBlock> {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim().to_owned();
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                code_lines.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            blocks.push(DocBlock::CodeBlock {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Horizontal rule
        if matches!(trimmed, "---" | "***" | "___") {
            blocks.push(DocBlock::Rule);
            i += 1;
            continue;
        }

        // Heading
        if trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            let rest = trimmed[hashes..].trim();
            if (1..=6).contains(&hashes) && !rest.is_empty() {
                blocks.push(DocBlock::Heading {
                    level: hashes as u8,
                    text: rest.to_owned(),
                });
                i += 1;
                continue;
            }
        }

        // Pipe table (header + separator + rows)
        if trimmed.contains('|') && i + 1 < lines.len() && is_table_separator_row(lines[i + 1]) {
            let headers = split_table_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_trim = lines[i].trim();
                if row_trim.is_empty() || !row_trim.contains('|') {
                    break;
                }
                rows.push(split_table_row(row_trim));
                i += 1;
            }
            blocks.push(DocBlock::Table { headers, rows });
            continue;
        }

        // Bullet item
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            blocks.push(DocBlock::Bullet(item.trim().to_owned()));
            i += 1;
            continue;
        }

        // Paragraph (coalesce consecutive plain lines)
        let mut para = vec![trimmed.to_owned()];
        i += 1;
        while i < lines.len() {
            let next = lines[i].trim();
            if next.is_empty()
                || next.starts_with("```")
                || next.starts_with('#')
                || next.starts_with("- ")
                || next.starts_with("* ")
                || matches!(next, "---" | "***" | "___")
                || (next.contains('|')
                    && i + 1 < lines.len()
                    && is_table_separator_row(lines[i + 1]))
            {
                break;
            }
            para.push(next.to_owned());
            i += 1;
        }
        blocks.push(DocBlock::Paragraph(para.join(" ")));
    }

    blocks
}

/// Filter parsed Markdown blocks by a case-insensitive substring query.
#[must_use]
pub fn filter_doc_blocks(blocks: &[DocBlock], query: &str) -> Vec<DocBlock> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return blocks.to_vec();
    }

    let mut out = Vec::new();
    for block in blocks {
        match block {
            DocBlock::Heading { text, .. } | DocBlock::Paragraph(text) | DocBlock::Bullet(text) => {
                if text.to_ascii_lowercase().contains(&q) {
                    out.push(block.clone());
                }
            }
            DocBlock::CodeBlock { lang, code } => {
                if lang.to_ascii_lowercase().contains(&q) || code.to_ascii_lowercase().contains(&q)
                {
                    out.push(block.clone());
                }
            }
            DocBlock::Table { headers, rows } => {
                let header_hit = headers.iter().any(|h| h.to_ascii_lowercase().contains(&q));
                if header_hit {
                    out.push(block.clone());
                } else {
                    let matching_rows: Vec<_> = rows
                        .iter()
                        .filter(|row| row.iter().any(|c| c.to_ascii_lowercase().contains(&q)))
                        .cloned()
                        .collect();
                    if !matching_rows.is_empty() {
                        out.push(DocBlock::Table {
                            headers: headers.clone(),
                            rows: matching_rows,
                        });
                    }
                }
            }
            DocBlock::Rule => {}
        }
    }
    out
}

/// Strip simple inline Markdown formatting (`**bold**`, `` `code` ``) for clean compact display.
#[must_use]
pub fn strip_inline_md(text: &str) -> String {
    text.replace("**", "").replace('`', "")
}

enum InlineSpan {
    Plain(String),
    Code(String),
    Bold(String),
}

fn parse_inline_spans(text: &str) -> Vec<InlineSpan> {
    let mut spans = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next_code = rest.find('`');
        let next_bold = rest.find("**");
        let pick = match (next_code, next_bold) {
            (Some(c), None) => Some((true, c)),
            (None, Some(b)) => Some((false, b)),
            (Some(c), Some(b)) => Some(if c < b { (true, c) } else { (false, b) }),
            (None, None) => None,
        };
        match pick {
            Some((true, c)) => {
                if c > 0 {
                    spans.push(InlineSpan::Plain(rest[..c].to_owned()));
                }
                let after = &rest[c + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(InlineSpan::Code(after[..end].to_owned()));
                    rest = &after[end + 1..];
                } else {
                    spans.push(InlineSpan::Plain(rest[c..].to_owned()));
                    break;
                }
            }
            Some((false, b)) => {
                if b > 0 {
                    spans.push(InlineSpan::Plain(rest[..b].to_owned()));
                }
                let after = &rest[b + 2..];
                if let Some(end) = after.find("**") {
                    spans.push(InlineSpan::Bold(after[..end].to_owned()));
                    rest = &after[end + 2..];
                } else {
                    spans.push(InlineSpan::Plain(rest[b..].to_owned()));
                    break;
                }
            }
            None => {
                spans.push(InlineSpan::Plain(rest.to_owned()));
                break;
            }
        }
    }
    spans
}

pub(crate) fn render_inline_md_row(text: &str, size_px: f32, color: u32) -> Div {
    let spans = parse_inline_spans(text);
    let mut row = div().flex().flex_wrap().items_baseline().gap_0p5();
    for span in spans {
        match span {
            InlineSpan::Plain(s) => {
                row = row.child(div().text_size(px(size_px)).text_color(rgb(color)).child(s));
            }
            InlineSpan::Bold(s) => {
                row = row.child(
                    div()
                        .text_size(px(size_px))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child(strip_inline_md(&s)),
                );
            }
            InlineSpan::Code(s) => {
                row = row.child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .bg(rgb(BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(BORDER_SUBTLE))
                        .font_family("Consolas")
                        .text_size(px((size_px - 0.5).max(9.0)))
                        .text_color(rgb(ACCENT))
                        .child(s),
                );
            }
        }
    }
    row
}

impl ControlConsole {
    pub(crate) fn open_docs_modal(&mut self, tab: Option<DocsTab>, cx: &mut Context<Self>) {
        self.scripts_modal.open = false;
        self.updates_modal.open = false;
        self.theme_popover_open = false;
        self.context_menu = None;
        self.docs_modal.open = true;
        if let Some(t) = tab {
            self.docs_modal.tab = t;
            self.docs_modal.scroll.set_offset(point(px(0.0), px(0.0)));
        }
        cx.notify();
    }

    pub(crate) fn close_docs_modal(&mut self, cx: &mut Context<Self>) {
        self.docs_modal.open = false;
        self.focus_root_needed = true;
        cx.notify();
    }

    pub(crate) fn docs_set_tab(&mut self, tab: DocsTab, cx: &mut Context<Self>) {
        self.docs_modal.tab = tab;
        self.docs_modal.scroll.set_offset(point(px(0.0), px(0.0)));
        cx.notify();
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_docs_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.docs_modal.open {
            return None;
        }

        let active_tab = self.docs_modal.tab;
        let raw_md = active_tab.raw_markdown();
        let blocks = parse_markdown_blocks(&raw_md);
        let filtered = filter_doc_blocks(&blocks, &self.docs_modal.search_query);

        let tab_pills: Vec<_> = DocsTab::ALL
            .iter()
            .enumerate()
            .map(|(i, &tab)| {
                let is_sel = tab == active_tab;
                div()
                    .id(("docs-tab-pill", i))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(if is_sel {
                        rgb(ACCENT_CTA)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .border_color(if is_sel {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .text_color(if is_sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .hover(|s| s.border_color(rgb(BORDER_STRONG)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.docs_set_tab(tab, cx);
                    }))
                    .child(tab.label())
            })
            .collect();

        let rendered_blocks: Vec<gpui::AnyElement> = if filtered.is_empty() {
            vec![
                div()
                    .p_4()
                    .rounded_md()
                    .bg(rgb(BG_INSET))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!(
                        "No matching sections for \"{}\".",
                        self.docs_modal.search_query.trim()
                    ))
                    .into_any_element(),
            ]
        } else {
            filtered
                .into_iter()
                .enumerate()
                .map(|(idx, block)| match block {
                    DocBlock::Heading { level, text } => {
                        let (size_px, color) = match level {
                            1 => (17.0, TEXT_PRIMARY),
                            2 => (13.5, ACCENT),
                            _ => (12.0, SEMANTIC_LUA),
                        };
                        div()
                            .pt(px(if level == 1 { 2.0 } else { 8.0 }))
                            .pb_0p5()
                            .when(level <= 2, |el| {
                                el.border_b_1().border_color(rgb(BORDER_SUBTLE))
                            })
                            .text_size(px(size_px))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(color))
                            .child(strip_inline_md(&text))
                            .into_any_element()
                    }
                    DocBlock::Paragraph(text) => {
                        render_inline_md_row(&text, 11.5, TEXT_SECONDARY).into_any_element()
                    }
                    DocBlock::Bullet(text) => div()
                        .pl_2()
                        .flex()
                        .items_start()
                        .gap_1p5()
                        .child(div().text_size(px(11.5)).text_color(rgb(ACCENT)).child("•"))
                        .child(div().flex_1().min_w(px(0.0)).child(render_inline_md_row(
                            &text,
                            11.0,
                            TEXT_SECONDARY,
                        )))
                        .into_any_element(),
                    DocBlock::CodeBlock { lang, code } => {
                        let copy_code = code.clone();
                        div()
                            .rounded_md()
                            .bg(rgb(BG_INSET))
                            .border_1()
                            .border_color(rgb(BORDER_STRONG))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .px_2p5()
                                    .py_1()
                                    .bg(rgb(BG_ELEVATED))
                                    .border_b_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_MUTED))
                                            .child(if lang.is_empty() {
                                                "text".to_owned()
                                            } else {
                                                lang
                                            }),
                                    )
                                    .child(
                                        action_button(("docs-copy-code", idx), "Copy", false)
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_code.clone(),
                                                ));
                                                view.set_banner(
                                                    BannerTone::Info,
                                                    "Copied code snippet to clipboard",
                                                );
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .p_2p5()
                                    .font_family("Consolas")
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(code),
                            )
                            .into_any_element()
                    }
                    DocBlock::Table { headers, rows } => {
                        let header_cells: Vec<_> = headers
                            .iter()
                            .map(|h| {
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .px_2()
                                    .py_1()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(strip_inline_md(h))
                            })
                            .collect();
                        let body_rows: Vec<_> = rows
                            .iter()
                            .enumerate()
                            .map(|(r_idx, row)| {
                                let cells: Vec<_> =
                                    row.iter()
                                        .map(|c| {
                                            div().flex_1().min_w(px(0.0)).px_2().py_1().child(
                                                render_inline_md_row(c, 10.5, TEXT_SECONDARY),
                                            )
                                        })
                                        .collect();
                                div()
                                    .w_full()
                                    .border_t_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .bg(if r_idx % 2 == 0 {
                                        rgb(BG_INSET)
                                    } else {
                                        rgba(0x161f_2c55)
                                    })
                                    .flex()
                                    .items_start()
                                    .children(cells)
                            })
                            .collect();
                        div()
                            .w_full()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .w_full()
                                    .bg(rgb(BG_ELEVATED))
                                    .flex()
                                    .items_center()
                                    .children(header_cells),
                            )
                            .children(body_rows)
                            .into_any_element()
                    }
                    DocBlock::Rule => div()
                        .my_1()
                        .h(px(1.0))
                        .w_full()
                        .bg(rgb(BORDER_SUBTLE))
                        .into_any_element(),
                })
                .collect()
        };

        let copy_tab_md = raw_md;
        let copy_tab_label = active_tab.label();
        let header =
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
                        .child(ui_icon(IconName::BookOpen, 15.0, ACCENT))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(TEXT_PRIMARY))
                                .child("OpenPlaten Reference"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(action_button("docs-copy-tab", "Copy Tab", false).on_click(
                            cx.listener(move |view, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    copy_tab_md.clone(),
                                ));
                                view.set_banner(
                                    BannerTone::Info,
                                    format!("Copied {copy_tab_label} docs to clipboard"),
                                );
                                cx.notify();
                            }),
                        ))
                        .child(
                            icon_action_btn("docs-close-btn", IconName::Close, None, true)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_docs_modal(cx);
                                })),
                        ),
                );

        Some(
            div()
                .id("docs-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x0508_0dcc))
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_docs_modal(cx);
                }))
                .child(
                    div()
                        .id("docs-modal-card")
                        .w(px(980.0))
                        .h(px(660.0))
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
                        .child(header)
                        // Tabs + live search row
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
                                        .gap_1()
                                        .children(tab_pills),
                                )
                                .child(
                                    div()
                                        .w(px(260.0))
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div().flex_1().min_w(px(0.0)).child(
                                                Input::new(&self.inputs.docs_search).xsmall(),
                                            ),
                                        )
                                        .when(!self.docs_modal.search_query.is_empty(), |row| {
                                            row.child(
                                                icon_action_btn(
                                                    "docs-search-clear",
                                                    IconName::Close,
                                                    None,
                                                    true,
                                                )
                                                .on_click(cx.listener(|view, _, window, cx| {
                                                    view.docs_modal.search_query.clear();
                                                    view.inputs.docs_search.update(cx, |s, cx| {
                                                        s.set_value(String::new(), window, cx);
                                                    });
                                                    cx.notify();
                                                })),
                                            )
                                        }),
                                ),
                        )
                        // Scrollable rendered markdown content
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
                                        .id("docs-body-scroll")
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .h_full()
                                        .overflow_y_scroll()
                                        .track_scroll(&self.docs_modal.scroll)
                                        .pr_2()
                                        .pb_3()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .children(rendered_blocks),
                                )
                                .child(render_draggable_scrollbar_rail(
                                    "rail-docs-body",
                                    self.docs_modal.scroll.clone(),
                                    self.is_scrollbar_dragging("rail-docs-body"),
                                    |drag, view: &mut Self, cx| {
                                        view.start_scrollbar_drag(drag, cx);
                                    },
                                    cx,
                                )),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_markdown_blocks_handles_headings_code_tables_bullets_and_rules() {
        let md = "\
# Title

Intro line one
line two.

---

- First bullet
- Second bullet

```lua
deck:on(\"btn\", function() end)
```

| Key | Desc |
|---|---|
| `a` | Alpha |
| `b` | Beta |
";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(
            blocks,
            vec![
                DocBlock::Heading {
                    level: 1,
                    text: "Title".to_owned(),
                },
                DocBlock::Paragraph("Intro line one line two.".to_owned()),
                DocBlock::Rule,
                DocBlock::Bullet("First bullet".to_owned()),
                DocBlock::Bullet("Second bullet".to_owned()),
                DocBlock::CodeBlock {
                    lang: "lua".to_owned(),
                    code: "deck:on(\"btn\", function() end)".to_owned(),
                },
                DocBlock::Table {
                    headers: vec!["Key".to_owned(), "Desc".to_owned()],
                    rows: vec![
                        vec!["`a`".to_owned(), "Alpha".to_owned()],
                        vec!["`b`".to_owned(), "Beta".to_owned()],
                    ],
                },
            ]
        );
    }

    #[test]
    fn filter_doc_blocks_filters_sections_and_table_rows_case_insensitively() {
        let blocks = parse_markdown_blocks(
            "# Lua API\n\nHot reload scripts.\n\n| Key | Value |\n|---|---|\n| `media.title` | Song |\n| `sys.cpu_pct` | CPU |\n",
        );
        let hit = filter_doc_blocks(&blocks, "CPU");
        assert_eq!(hit.len(), 1);
        match &hit[0] {
            DocBlock::Table { headers, rows } => {
                assert_eq!(headers, &["Key", "Value"]);
                assert_eq!(rows.len(), 1);
                assert!(rows[0][0].contains("sys.cpu_pct"));
            }
            other => panic!("expected filtered table, got {other:?}"),
        }
        assert_eq!(
            filter_doc_blocks(&blocks, "nonexistent-needle"),
            Vec::<DocBlock>::new()
        );
        assert_eq!(filter_doc_blocks(&blocks, "   ").len(), blocks.len());
    }

    #[test]
    fn embedded_docs_and_live_bindings_parse_cleanly() {
        for tab in DocsTab::ALL {
            let md = tab.raw_markdown();
            let blocks = parse_markdown_blocks(&md);
            assert!(!blocks.is_empty(), "tab {tab:?} parsed empty");
        }
        let bindings_md = build_live_bindings_markdown();
        assert!(bindings_md.contains("media.title"));
        assert!(bindings_md.contains("sys.cpu_pct"));
        assert!(bindings_md.contains("lua:<your.key>"));
    }
}
