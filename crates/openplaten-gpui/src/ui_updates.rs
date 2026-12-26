//! In-app GitHub Releases Updates modal, subtle notification banner, and 1-click handoff
//! into the native ESP32-S3 firmware flasher (`ui_updates.rs`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{Context, FontWeight, MouseButton, ScrollHandle, div, px, rgb, rgba};
use gpui_component::IconName;

use crate::icons::ui_icon;
use crate::studio::render_draggable_scrollbar_rail;
use crate::theme::{
    ACCENT, BG_ELEVATED, BG_INSET, BG_SURFACE, BORDER_STRONG, BORDER_SUBTLE, SEMANTIC_DANGER,
    SEMANTIC_LUA, SEMANTIC_SUCCESS, SEMANTIC_WARN, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::{BannerTone, ControlConsole};
use crate::ui_docs::{DocBlock, parse_markdown_blocks, render_inline_md_row, strip_inline_md};
use crate::ui_shared::{action_button, icon_action_btn, section_label};
use crate::updater::{
    CURRENT_APP_VERSION, DeviceUpdateEntry, MAX_DESKTOP_ASSET_BYTES, MAX_FIRMWARE_ASSET_BYTES,
    ReleaseUpdateInfo, UpdateError, UpdateStatus, configured_update_repo, current_platform_key,
    default_download_dir, download_verified_asset, evaluate_update_status, fetch_latest_release,
    format_size_bytes, launch_staged_windows_update, open_path_in_os_explorer,
    open_url_in_os_browser, stage_windows_desktop_update,
};

/// Download lifecycle state for a single desktop or firmware release artifact.
#[derive(Debug, Clone, Default)]
pub(crate) enum AssetDownloadState {
    #[default]
    Idle,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    Verified {
        path: PathBuf,
    },
    Failed(String),
}

/// Deferred handoff consumed in `ControlConsole::render` where `&mut Window` is available.
#[derive(Debug, Clone)]
pub(crate) struct PendingFlashHandoff {
    pub(crate) path: PathBuf,
    pub(crate) app_offset: u32,
    pub(crate) preferred_port: Option<String>,
}

/// Interactive state for the GitHub Releases Updates modal and notification banner.
pub(crate) struct UpdatesModalState {
    pub(crate) open: bool,
    pub(crate) checking: bool,
    pub(crate) repo: String,
    pub(crate) last_checked_at: Option<Instant>,
    pub(crate) release: Option<ReleaseUpdateInfo>,
    pub(crate) status: Option<UpdateStatus>,
    pub(crate) error: Option<String>,
    pub(crate) no_releases_yet: bool,
    pub(crate) dismissed_tag: Option<String>,
    pub(crate) desktop_download: AssetDownloadState,
    pub(crate) firmware_downloads: BTreeMap<String, AssetDownloadState>,
    pub(crate) pending_flash_handoff: Option<PendingFlashHandoff>,
    pub(crate) body_scroll: ScrollHandle,
}

impl UpdatesModalState {
    pub(crate) fn new() -> Self {
        Self {
            open: false,
            checking: false,
            repo: configured_update_repo(),
            last_checked_at: None,
            release: None,
            status: None,
            error: None,
            no_releases_yet: false,
            dismissed_tag: None,
            desktop_download: AssetDownloadState::Idle,
            firmware_downloads: BTreeMap::new(),
            pending_flash_handoff: None,
            body_scroll: ScrollHandle::new(),
        }
    }

    pub(crate) fn any_update_available(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(UpdateStatus::any_update_available)
    }

    pub(crate) fn should_show_banner(&self) -> bool {
        let Some(release) = self.release.as_ref() else {
            return false;
        };
        self.any_update_available() && self.dismissed_tag.as_deref() != Some(release.tag.as_str())
    }
}

fn format_checked_ago(instant: Option<Instant>) -> String {
    let Some(t) = instant else {
        return "Not checked yet".to_owned();
    };
    let secs = t.elapsed().as_secs();
    if secs < 15 {
        "Checked just now".to_owned()
    } else if secs < 60 {
        format!("Checked {secs}s ago")
    } else if secs < 3600 {
        format!("Checked {}m ago", secs / 60)
    } else {
        format!("Checked {}h ago", secs / 3600)
    }
}

fn short_published_date(raw: Option<&str>) -> String {
    raw.and_then(|s| s.get(..10))
        .filter(|s| s.len() == 10)
        .map_or_else(String::new, str::to_owned)
}

fn update_scope_label(status: &UpdateStatus) -> &'static str {
    match (
        status.app_update_available,
        status.firmware_update_available,
    ) {
        (true, true) => "App + Firmware",
        (true, false) => "App",
        (false, true) => "Firmware",
        (false, false) => "Up to date",
    }
}

struct DownloadSpec {
    url: String,
    expected_sha: String,
    dest_dir: PathBuf,
    filename: String,
    size_hint: Option<u64>,
    max_bytes: u64,
}

impl ControlConsole {
    pub(crate) fn open_updates_modal(&mut self, cx: &mut Context<Self>) {
        self.docs_modal.open = false;
        self.scripts_modal.open = false;
        self.theme_popover_open = false;
        self.context_menu = None;
        self.updates_modal.open = true;
        self.refresh_update_evaluation();
        if self.updates_modal.last_checked_at.is_none() && !self.updates_modal.checking {
            self.trigger_update_check(false, cx);
        }
        cx.notify();
    }

    pub(crate) fn close_updates_modal(&mut self, cx: &mut Context<Self>) {
        self.updates_modal.open = false;
        self.focus_root_needed = true;
        cx.notify();
    }

    pub(crate) fn dismiss_update_banner(&mut self, cx: &mut Context<Self>) {
        if let Some(release) = self.updates_modal.release.as_ref() {
            self.updates_modal.dismissed_tag = Some(release.tag.clone());
            cx.notify();
        }
    }

    /// Re-evaluate connected devices against the cached [`ReleaseUpdateInfo`].
    pub(crate) fn refresh_update_evaluation(&mut self) {
        if let Some(release) = self.updates_modal.release.as_ref() {
            self.updates_modal.status = Some(evaluate_update_status(
                CURRENT_APP_VERSION,
                &self.devices,
                release,
            ));
        }
    }

    /// Trigger a non-blocking HTTPS check against GitHub Releases.
    pub(crate) fn trigger_update_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.updates_modal.checking {
            return;
        }
        let repo = self.updates_modal.repo.clone();
        self.updates_modal.checking = true;
        if manual {
            self.updates_modal.error = None;
            self.updates_modal.no_releases_yet = false;
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { fetch_latest_release(&repo) })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.updates_modal.checking = false;
                view.updates_modal.last_checked_at = Some(Instant::now());

                match res {
                    Ok(release) => {
                        let tag_changed = view
                            .updates_modal
                            .release
                            .as_ref()
                            .is_some_and(|prev| prev.tag != release.tag);
                        if tag_changed {
                            view.updates_modal.desktop_download = AssetDownloadState::Idle;
                            view.updates_modal.firmware_downloads.clear();
                        }
                        let status =
                            evaluate_update_status(CURRENT_APP_VERSION, &view.devices, &release);
                        view.updates_modal.error = None;
                        view.updates_modal.no_releases_yet = false;
                        view.updates_modal.release = Some(release);
                        view.updates_modal.status = Some(status);
                    }
                    Err(UpdateError::NoReleasesYet) => {
                        view.updates_modal.no_releases_yet = true;
                        view.updates_modal.error = Some(UpdateError::NoReleasesYet.to_string());
                    }
                    Err(err) => {
                        view.updates_modal.no_releases_yet = false;
                        view.updates_modal.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_verified_download(
        cx: &mut Context<Self>,
        spec: DownloadSpec,
        on_progress: impl Fn(&mut Self, u64, Option<u64>) + 'static,
        on_done: impl FnOnce(&mut Self, Result<PathBuf, UpdateError>) + 'static,
    ) {
        let progress = Arc::new(Mutex::new((0u64, spec.size_hint)));
        let prog_writer = Arc::clone(&progress);
        let prog_poller = Arc::clone(&progress);
        let finished = Arc::new(Mutex::new(false));
        let fin_poller = Arc::clone(&finished);

        let dl_task = cx.background_executor().spawn(async move {
            download_verified_asset(
                &spec.url,
                &spec.expected_sha,
                &spec.dest_dir,
                &spec.filename,
                spec.max_bytes,
                move |done, total| {
                    if let Ok(mut guard) = prog_writer.lock() {
                        *guard = (done, total);
                    }
                },
            )
        });

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                if fin_poller.lock().is_ok_and(|g| *g) {
                    break;
                }
                let (downloaded, total) = prog_poller.lock().map_or((0, None), |g| *g);
                if this
                    .update(cx, |view, cx| {
                        on_progress(view, downloaded, total);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let res = dl_task.await;
            if let Ok(mut g) = finished.lock() {
                *g = true;
            }
            let _ = this.update(cx, |view, cx| {
                on_done(view, res);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_desktop_update_download(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.updates_modal.desktop_download,
            AssetDownloadState::Downloading { .. }
        ) {
            return;
        }
        let Some(release) = self.updates_modal.release.as_ref() else {
            return;
        };
        let platform_key = current_platform_key();
        let Some(asset) = release.desktop_assets.get(platform_key).cloned() else {
            self.updates_modal.desktop_download = AssetDownloadState::Failed(format!(
                "No desktop package published for {platform_key}."
            ));
            cx.notify();
            return;
        };
        let Some(expected_sha) = asset.sha256.clone() else {
            self.updates_modal.desktop_download =
                AssetDownloadState::Failed(UpdateError::MissingChecksum(asset.name).to_string());
            cx.notify();
            return;
        };
        let dest_dir = match default_download_dir(&release.tag) {
            Ok(d) => d,
            Err(err) => {
                self.updates_modal.desktop_download = AssetDownloadState::Failed(err.to_string());
                cx.notify();
                return;
            }
        };

        self.updates_modal.desktop_download = AssetDownloadState::Downloading {
            downloaded: 0,
            total: asset.size_bytes,
        };
        cx.notify();

        Self::spawn_verified_download(
            cx,
            DownloadSpec {
                url: asset.url,
                expected_sha,
                dest_dir,
                filename: asset.name,
                size_hint: asset.size_bytes,
                max_bytes: MAX_DESKTOP_ASSET_BYTES,
            },
            |view, downloaded, total| {
                if matches!(
                    view.updates_modal.desktop_download,
                    AssetDownloadState::Downloading { .. }
                ) {
                    view.updates_modal.desktop_download =
                        AssetDownloadState::Downloading { downloaded, total };
                }
            },
            |view, res| match res {
                Ok(path) => {
                    view.updates_modal.desktop_download = AssetDownloadState::Verified { path };
                    view.set_banner(
                        BannerTone::Success,
                        "Desktop update downloaded and SHA-256 verified",
                    );
                }
                Err(err) => {
                    view.updates_modal.desktop_download =
                        AssetDownloadState::Failed(err.to_string());
                }
            },
        );
    }

    fn stage_verified_firmware_flash(
        &mut self,
        board_key: &str,
        path: PathBuf,
        preferred_port: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let app_offset = self
            .updates_modal
            .release
            .as_ref()
            .and_then(|r| r.firmware_assets.get(board_key))
            .map_or(0x20000, |f| f.app_offset);
        self.updates_modal.pending_flash_handoff = Some(PendingFlashHandoff {
            path,
            app_offset,
            preferred_port,
        });
        self.updates_modal.open = false;
        cx.notify();
    }

    pub(crate) fn download_and_flash_firmware(
        &mut self,
        board_key: String,
        preferred_port: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(AssetDownloadState::Verified { path }) =
            self.updates_modal.firmware_downloads.get(&board_key)
            && path.is_file()
        {
            let verified_path = path.clone();
            self.stage_verified_firmware_flash(&board_key, verified_path, preferred_port, cx);
            return;
        }

        if matches!(
            self.updates_modal.firmware_downloads.get(&board_key),
            Some(AssetDownloadState::Downloading { .. })
        ) {
            return;
        }
        let Some(release) = self.updates_modal.release.as_ref() else {
            return;
        };
        let Some(fw) = release.firmware_assets.get(&board_key).cloned() else {
            return;
        };
        let Some(expected_sha) = fw.app.sha256.clone() else {
            self.updates_modal.firmware_downloads.insert(
                board_key,
                AssetDownloadState::Failed(UpdateError::MissingChecksum(fw.app.name).to_string()),
            );
            cx.notify();
            return;
        };
        let Ok(dest_dir) = default_download_dir(&release.tag) else {
            self.updates_modal.firmware_downloads.insert(
                board_key,
                AssetDownloadState::Failed("Could not resolve local download folder.".to_owned()),
            );
            cx.notify();
            return;
        };
        self.updates_modal.firmware_downloads.insert(
            board_key.clone(),
            AssetDownloadState::Downloading {
                downloaded: 0,
                total: fw.app.size_bytes,
            },
        );
        cx.notify();

        let poll_key = board_key.clone();
        let app_offset = fw.app_offset;
        Self::spawn_verified_download(
            cx,
            DownloadSpec {
                url: fw.app.url,
                expected_sha,
                dest_dir,
                filename: fw.app.name,
                size_hint: fw.app.size_bytes,
                max_bytes: MAX_FIRMWARE_ASSET_BYTES,
            },
            move |view, downloaded, total| {
                if matches!(
                    view.updates_modal.firmware_downloads.get(&poll_key),
                    Some(AssetDownloadState::Downloading { .. })
                ) {
                    view.updates_modal.firmware_downloads.insert(
                        poll_key.clone(),
                        AssetDownloadState::Downloading { downloaded, total },
                    );
                }
            },
            move |view, res| match res {
                Ok(path) => {
                    view.updates_modal.firmware_downloads.insert(
                        board_key,
                        AssetDownloadState::Verified { path: path.clone() },
                    );
                    view.updates_modal.pending_flash_handoff = Some(PendingFlashHandoff {
                        path,
                        app_offset,
                        preferred_port,
                    });
                    view.updates_modal.open = false;
                    view.set_banner(
                        BannerTone::Success,
                        format!(
                            "Firmware verified (SHA-256 OK) — staged at 0x{app_offset:x} to preserve NVS & Wi-Fi"
                        ),
                    );
                }
                Err(err) => {
                    view.updates_modal
                        .firmware_downloads
                        .insert(board_key, AssetDownloadState::Failed(err.to_string()));
                }
            },
        );
    }

    pub(crate) fn apply_and_relaunch_windows_update(&mut self, cx: &mut Context<Self>) {
        let AssetDownloadState::Verified { ref path } = self.updates_modal.desktop_download else {
            return;
        };
        let target_exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                self.set_banner(
                    BannerTone::Error,
                    format!("Could not locate current executable: {err}"),
                );
                cx.notify();
                return;
            }
        };
        match stage_windows_desktop_update(path, &target_exe)
            .and_then(|script| launch_staged_windows_update(&script))
        {
            Ok(()) => {
                cx.quit();
            }
            Err(err) => {
                self.updates_modal.desktop_download = AssetDownloadState::Failed(err.to_string());
                cx.notify();
            }
        }
    }

    pub(crate) fn render_update_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.updates_modal.should_show_banner() {
            return None;
        }
        let release = self.updates_modal.release.as_ref()?;
        let status = self.updates_modal.status.as_ref()?;
        let scope = update_scope_label(status);
        let msg = format!("OpenPlaten {} available ({scope})", release.tag);

        Some(
            div()
                .flex_shrink_0()
                .px_2p5()
                .py_1()
                .rounded_md()
                .bg(rgba(0x38bd_f816))
                .border_1()
                .border_color(rgb(ACCENT))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_size(px(11.0))
                .text_color(rgb(TEXT_PRIMARY))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.0))
                        .child(div().size(px(6.0)).rounded_full().bg(rgb(SEMANTIC_SUCCESS)))
                        .child(ui_icon(IconName::ArrowDown, 12.5, ACCENT))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(msg))
                        .child(div().text_color(rgb(TEXT_MUTED)).child("—"))
                        .child(
                            div()
                                .id("update-banner-view-btn")
                                .cursor_pointer()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(ACCENT))
                                .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.open_updates_modal(cx);
                                }))
                                .child("View Updates"),
                        ),
                )
                .child(
                    div()
                        .id("update-banner-dismiss")
                        .p_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0x3344_5c55)))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.dismiss_update_banner(cx);
                        }))
                        .child(ui_icon(IconName::Close, 11.0, TEXT_MUTED)),
                ),
        )
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render_updates_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.updates_modal.open {
            return None;
        }

        let release = self.updates_modal.release.as_ref();
        let status = self.updates_modal.status.as_ref();
        let checking = self.updates_modal.checking;
        let checked_label = if checking {
            "Checking GitHub...".to_owned()
        } else {
            format_checked_ago(self.updates_modal.last_checked_at)
        };
        let github_url = release.map_or_else(
            || format!("https://github.com/{}/releases", self.updates_modal.repo),
            |r| r.html_url.clone(),
        );

        let header = div()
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
                    .min_w(px(0.0))
                    .child(ui_icon(IconName::ArrowDown, 15.0, ACCENT))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("OpenPlaten Updates"),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .font_family("Consolas")
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(format!("App v{CURRENT_APP_VERSION}")),
                    )
                    .when_some(release, |el, rel| {
                        let date = short_published_date(rel.published_at.as_deref());
                        let tag_text = if date.is_empty() {
                            format!("Latest {}", rel.tag)
                        } else {
                            format!("Latest {} · {date}", rel.tag)
                        };
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(if status.is_some_and(UpdateStatus::any_update_available) {
                                    rgba(0x22c5_5e18)
                                } else {
                                    rgb(BG_INSET)
                                })
                                .border_1()
                                .border_color(
                                    if status.is_some_and(UpdateStatus::any_update_available) {
                                        rgb(SEMANTIC_SUCCESS)
                                    } else {
                                        rgb(BORDER_SUBTLE)
                                    },
                                )
                                .font_family("Consolas")
                                .text_size(px(10.0))
                                .text_color(
                                    if status.is_some_and(UpdateStatus::any_update_available) {
                                        rgb(SEMANTIC_SUCCESS)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    },
                                )
                                .child(tag_text),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(checked_label),
                    )
                    .child(
                        action_button(
                            "updates-check-now-btn",
                            if checking { "Checking..." } else { "Check Now" },
                            false,
                        )
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.trigger_update_check(true, cx);
                        })),
                    )
                    .child(
                        action_button("updates-open-github-btn", "Open on GitHub ↗", false)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if let Err(err) = open_url_in_os_browser(&github_url) {
                                    view.set_banner(BannerTone::Error, err.to_string());
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        icon_action_btn("updates-close-btn", IconName::Close, None, true).on_click(
                            cx.listener(|view, _, _, cx| {
                                view.close_updates_modal(cx);
                            }),
                        ),
                    ),
            );

        let notice_card = self.updates_modal.error.as_ref().map(|msg| {
            let is_info = self.updates_modal.no_releases_yet;
            let (border, fg, bg, icon) = if is_info {
                (BORDER_STRONG, TEXT_SECONDARY, 0x161f_2caa, IconName::Info)
            } else {
                (
                    SEMANTIC_WARN,
                    SEMANTIC_WARN,
                    0xf59e_0b14,
                    IconName::TriangleAlert,
                )
            };
            div()
                .p_3()
                .rounded_md()
                .bg(rgba(bg))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(11.0))
                .text_color(rgb(fg))
                .child(ui_icon(icon, 14.0, fg))
                .child(div().flex_1().min_w(px(0.0)).child(msg.clone()))
        });

        let desktop_card = self.render_desktop_update_card(cx);
        let firmware_card = self.render_firmware_update_card(cx);
        let release_notes_card = release.map(render_release_notes_card);

        Some(
            div()
                .id("updates-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x0508_0dcc))
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_updates_modal(cx);
                }))
                .child(
                    div()
                        .id("updates-modal-card")
                        .w(px(880.0))
                        .h(px(640.0))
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
                                        .id("updates-body-scroll")
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .h_full()
                                        .overflow_y_scroll()
                                        .track_scroll(&self.updates_modal.body_scroll)
                                        .pr_2()
                                        .pb_3()
                                        .flex()
                                        .flex_col()
                                        .gap_2p5()
                                        .children(notice_card)
                                        .child(desktop_card)
                                        .child(firmware_card)
                                        .children(release_notes_card),
                                )
                                .child(render_draggable_scrollbar_rail(
                                    "rail-updates-body",
                                    self.updates_modal.body_scroll.clone(),
                                    self.is_scrollbar_dragging("rail-updates-body"),
                                    |drag, view: &mut Self, cx| {
                                        view.start_scrollbar_drag(drag, cx);
                                    },
                                    cx,
                                )),
                        ),
                ),
        )
    }

    #[allow(clippy::too_many_lines)]
    fn render_desktop_update_card(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let release = self.updates_modal.release.as_ref();
        let status = self.updates_modal.status.as_ref();
        let platform_key = current_platform_key();
        let asset = release.and_then(|r| r.desktop_assets.get(platform_key));
        let app_outdated = status.is_some_and(|s| s.app_update_available);

        let badge = if app_outdated {
            div()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(rgba(0x22c5_5e18))
                .border_1()
                .border_color(rgb(SEMANTIC_SUCCESS))
                .text_size(px(9.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(SEMANTIC_SUCCESS))
                .child("Update Available")
        } else if release.is_some() {
            div()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(rgb(BG_INSET))
                .border_1()
                .border_color(rgb(BORDER_SUBTLE))
                .text_size(px(9.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT_MUTED))
                .child("Up to date")
        } else {
            div()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(rgb(BG_INSET))
                .border_1()
                .border_color(rgb(BORDER_SUBTLE))
                .text_size(px(9.5))
                .text_color(rgb(TEXT_MUTED))
                .child("Unchecked")
        };

        let meta_row = if let Some(a) = asset {
            let size_label = a
                .size_bytes
                .map_or_else(|| "Unknown size".to_owned(), format_size_bytes);
            let sha_label = a.sha256.as_deref().map_or_else(
                || "Missing SHA-256 checksum".to_owned(),
                |h| format!("SHA-256 {}…{}", &h[..8], &h[h.len() - 8..]),
            );
            let sha_color = if a.sha256.is_some() {
                SEMANTIC_SUCCESS
            } else {
                SEMANTIC_WARN
            };
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .font_family("Consolas")
                .text_size(px(10.0))
                .text_color(rgb(TEXT_SECONDARY))
                .child(format!("{platform_key} · {}", a.name))
                .child(div().text_color(rgb(TEXT_MUTED)).child(size_label))
                .child(div().text_color(rgb(sha_color)).child(sha_label))
                .into_any_element()
        } else {
            div()
                .text_size(px(10.5))
                .text_color(rgb(TEXT_MUTED))
                .child(if release.is_some() {
                    format!("No desktop asset listed for {platform_key} in this release.")
                } else {
                    format!("Platform: {platform_key} · Click Check Now to query GitHub Releases.")
                })
                .into_any_element()
        };

        let action_area = match &self.updates_modal.desktop_download {
            AssetDownloadState::Idle => {
                let can_download = asset.is_some_and(|a| a.sha256.is_some());
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .when(can_download, |el| {
                        el.child(
                            action_button(
                                "updates-download-desktop-btn",
                                "Download Update",
                                app_outdated,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.start_desktop_update_download(cx);
                            })),
                        )
                    })
                    .into_any_element()
            }
            AssetDownloadState::Downloading { downloaded, total } => {
                let frac = total.map_or(0.0, |t| {
                    if t == 0 {
                        0.0
                    } else {
                        (*downloaded as f32 / t as f32).clamp(0.0, 1.0)
                    }
                });
                let text = total.map_or_else(
                    || format!("Downloading… {}", format_size_bytes(*downloaded)),
                    |t| {
                        format!(
                            "Downloading… {} / {}",
                            format_size_bytes(*downloaded),
                            format_size_bytes(t)
                        )
                    },
                );
                div()
                    .w(px(220.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .h(px(6.0))
                            .w_full()
                            .rounded_full()
                            .bg(rgb(BG_INSET))
                            .overflow_hidden()
                            .child(div().h_full().w(gpui::relative(frac)).bg(rgb(ACCENT))),
                    )
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(text),
                    )
                    .into_any_element()
            }
            AssetDownloadState::Verified { path } => {
                let open_path = path.clone();
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0x22c5_5e18))
                            .border_1()
                            .border_color(rgb(SEMANTIC_SUCCESS))
                            .text_size(px(9.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(SEMANTIC_SUCCESS))
                            .child(ui_icon(IconName::CircleCheck, 11.0, SEMANTIC_SUCCESS))
                            .child("SHA-256 Verified"),
                    )
                    .child(
                        action_button("updates-open-folder-btn", "Open Folder", false).on_click(
                            cx.listener(move |view, _, _, cx| {
                                if let Err(err) = open_path_in_os_explorer(&open_path) {
                                    view.set_banner(BannerTone::Error, err.to_string());
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .when(cfg!(target_os = "windows"), |el| {
                        el.child(
                            action_button("updates-apply-relaunch-btn", "Apply & Relaunch", true)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.apply_and_relaunch_windows_update(cx);
                                })),
                        )
                    })
                    .into_any_element()
            }
            AssetDownloadState::Failed(err) => div()
                .flex()
                .flex_col()
                .items_end()
                .gap_1()
                .child(
                    div()
                        .max_w(px(300.0))
                        .text_size(px(9.5))
                        .text_color(rgb(SEMANTIC_DANGER))
                        .child(err.clone()),
                )
                .child(
                    action_button("updates-retry-desktop-btn", "Retry Download", false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.start_desktop_update_download(cx);
                        }),
                    ),
                )
                .into_any_element(),
        };

        div()
            .p_3()
            .rounded_md()
            .bg(rgb(BG_ELEVATED))
            .border_1()
            .border_color(if app_outdated {
                rgb(ACCENT)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(section_label("Desktop App (Platen)"))
                            .child(badge)
                            .when_some(release, |el, rel| {
                                el.child(
                                    div()
                                        .font_family("Consolas")
                                        .text_size(px(10.0))
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .child(format!(
                                            "v{CURRENT_APP_VERSION} → v{}",
                                            rel.version_raw
                                        )),
                                )
                            }),
                    )
                    .child(action_area),
            )
            .child(meta_row)
    }

    fn render_firmware_update_card(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let entries: Vec<DeviceUpdateEntry> = self
            .updates_modal
            .status
            .as_ref()
            .map_or_default(|s| s.device_entries.clone());

        let rows: Vec<gpui::AnyElement> = if entries.is_empty() {
            let msg = if self.devices.iter().any(|d| d.connected) {
                "Run Check Now to compare connected deck firmware against GitHub Releases."
            } else {
                "No decks currently connected. Connect an ESP32-S3 deck via USB or Wi-Fi to check firmware updates."
            };
            vec![
                div()
                    .p_2p5()
                    .rounded_sm()
                    .bg(rgb(BG_INSET))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .text_size(px(10.5))
                    .text_color(rgb(TEXT_MUTED))
                    .child(msg)
                    .into_any_element(),
            ]
        } else {
            entries
                .into_iter()
                .enumerate()
                .map(|(idx, entry)| self.render_device_fw_row(idx, entry, cx))
                .collect()
        };

        div()
            .p_3()
            .rounded_md()
            .bg(rgb(BG_ELEVATED))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(ui_icon(IconName::Cpu, 13.0, ACCENT))
                            .child(section_label("Connected Deck Firmware")),
                    )
                    .when_some(self.updates_modal.release.as_ref(), |el, rel| {
                        el.child(div().text_size(px(9.5)).text_color(rgb(TEXT_MUTED)).child(
                            format!(
                                "Source: {} · App-only offset 0x20000 preserves NVS/Wi-Fi",
                                rel.manifest_source.label()
                            ),
                        ))
                    }),
            )
            .child(div().flex().flex_col().gap_1p5().children(rows))
    }

    fn render_device_fw_action(
        idx: usize,
        board_key: Option<String>,
        has_verified_app: bool,
        update_available: bool,
        preferred_port: Option<String>,
        dl_state: AssetDownloadState,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match (board_key, has_verified_app, dl_state) {
            (Some(_), true, AssetDownloadState::Downloading { downloaded, total }) => {
                let text = total.map_or_else(
                    || format!("Downloading {}…", format_size_bytes(downloaded)),
                    |t| {
                        format!(
                            "{} / {}",
                            format_size_bytes(downloaded),
                            format_size_bytes(t)
                        )
                    },
                );
                div()
                    .font_family("Consolas")
                    .text_size(px(9.5))
                    .text_color(rgb(ACCENT))
                    .child(text)
                    .into_any_element()
            }
            (Some(key), true, AssetDownloadState::Verified { .. }) => action_button(
                ("updates-flash-verified-fw", idx),
                "Flash Firmware",
                update_available,
            )
            .on_click(cx.listener(move |view, _, _, cx| {
                view.download_and_flash_firmware(key.clone(), preferred_port.clone(), cx);
            }))
            .into_any_element(),
            (Some(key), true, AssetDownloadState::Failed(err)) => div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .max_w(px(180.0))
                        .text_size(px(9.5))
                        .text_color(rgb(SEMANTIC_DANGER))
                        .child(err),
                )
                .child(
                    action_button(("updates-retry-fw", idx), "Retry", false).on_click(cx.listener(
                        move |view, _, _, cx| {
                            view.download_and_flash_firmware(
                                key.clone(),
                                preferred_port.clone(),
                                cx,
                            );
                        },
                    )),
                )
                .into_any_element(),
            (Some(key), true, AssetDownloadState::Idle) => action_button(
                ("updates-dl-flash-fw", idx),
                "Download & Flash Firmware",
                update_available,
            )
            .on_click(cx.listener(move |view, _, _, cx| {
                view.download_and_flash_firmware(key.clone(), preferred_port.clone(), cx);
            }))
            .into_any_element(),
            _ => div()
                .text_size(px(9.5))
                .text_color(rgb(TEXT_MUTED))
                .child("Unavailable")
                .into_any_element(),
        }
    }

    fn render_device_fw_row(
        &self,
        idx: usize,
        entry: DeviceUpdateEntry,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let cur_fw = entry.current_fw_version.as_deref().unwrap_or("unknown");
        let latest_fw = entry.latest_fw_version.as_deref().unwrap_or("—");
        let board_key = entry.board_profile.map(str::to_owned);
        let dl_state = board_key
            .as_deref()
            .and_then(|k| self.updates_modal.firmware_downloads.get(k))
            .cloned()
            .unwrap_or_default();
        let status_pill =
            render_device_fw_status_pill(entry.update_available, entry.latest_fw_version.is_some());
        let right_control = Self::render_device_fw_action(
            idx,
            board_key,
            entry.has_verified_app_asset,
            entry.update_available,
            entry.port_name,
            dl_state,
            cx,
        );

        div()
            .p_2()
            .rounded_sm()
            .bg(rgb(BG_INSET))
            .border_1()
            .border_color(if entry.update_available {
                rgb(ACCENT)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(entry.name),
                            )
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(entry.device_id),
                            )
                            .child(status_pill),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .font_family("Consolas")
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(entry.board_label)
                            .child(format!("fw {cur_fw} → {latest_fw}"))
                            .child(format!("@ 0x{:x}", entry.app_offset)),
                    ),
            )
            .child(right_control)
            .into_any_element()
    }
}

fn render_device_fw_status_pill(update_available: bool, has_latest: bool) -> gpui::Div {
    let (label, bg, border, text_color) = if update_available {
        (
            "Update",
            rgba(0x22c5_5e18),
            rgb(SEMANTIC_SUCCESS),
            rgb(SEMANTIC_SUCCESS),
        )
    } else if has_latest {
        (
            "Up to date",
            rgb(BG_SURFACE),
            rgb(BORDER_SUBTLE),
            rgb(TEXT_MUTED),
        )
    } else {
        (
            "No match",
            rgb(BG_SURFACE),
            rgb(BORDER_SUBTLE),
            rgb(TEXT_MUTED),
        )
    };
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(9.5))
        .font_weight(if update_available {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(text_color)
        .child(label)
}

fn render_release_note_block(block: DocBlock) -> gpui::AnyElement {
    match block {
        DocBlock::Heading { level, text } => {
            let (size_px, color) = match level {
                1 => (14.5, TEXT_PRIMARY),
                2 => (12.5, ACCENT),
                _ => (11.5, SEMANTIC_LUA),
            };
            div()
                .pt(px(if level == 1 { 0.0 } else { 5.0 }))
                .pb_0p5()
                .text_size(px(size_px))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(color))
                .child(strip_inline_md(&text))
                .into_any_element()
        }
        DocBlock::Paragraph(text) => {
            render_inline_md_row(&text, 11.0, TEXT_SECONDARY).into_any_element()
        }
        DocBlock::Bullet(text) => div()
            .pl_2()
            .flex()
            .items_start()
            .gap_1p5()
            .child(div().text_size(px(11.0)).text_color(rgb(ACCENT)).child("•"))
            .child(div().flex_1().min_w(px(0.0)).child(render_inline_md_row(
                &text,
                10.5,
                TEXT_SECONDARY,
            )))
            .into_any_element(),
        DocBlock::CodeBlock { lang, code } => div()
            .p_2()
            .rounded_sm()
            .bg(rgb(BG_INSET))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap_0p5()
            .when(!lang.is_empty(), |el| {
                el.child(
                    div()
                        .font_family("Consolas")
                        .text_size(px(9.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(lang),
                )
            })
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(code),
            )
            .into_any_element(),
        DocBlock::Table { headers, rows } => render_release_note_table(headers, rows),
        DocBlock::Rule => div()
            .my_1()
            .h(px(1.0))
            .w_full()
            .bg(rgb(BORDER_SUBTLE))
            .into_any_element(),
    }
}

fn render_release_note_table(headers: Vec<String>, rows: Vec<Vec<String>>) -> gpui::AnyElement {
    div()
        .w_full()
        .rounded_sm()
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .bg(rgb(BG_SURFACE))
                .flex()
                .items_center()
                .children(headers.into_iter().map(|h| {
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(TEXT_PRIMARY))
                        .child(strip_inline_md(&h))
                })),
        )
        .children(rows.into_iter().enumerate().map(|(i, row)| {
            div()
                .w_full()
                .border_t_1()
                .border_color(rgb(BORDER_SUBTLE))
                .bg(if i % 2 == 0 {
                    rgb(BG_INSET)
                } else {
                    rgba(0x161f_2c55)
                })
                .flex()
                .items_start()
                .children(row.into_iter().map(|c| {
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .child(render_inline_md_row(&c, 10.0, TEXT_SECONDARY))
                }))
        }))
        .into_any_element()
}

fn render_release_notes_card(release: &ReleaseUpdateInfo) -> impl IntoElement {
    let md = release.body_markdown.trim();
    let rendered: Vec<gpui::AnyElement> = if md.is_empty() {
        vec![
            div()
                .text_size(px(10.5))
                .text_color(rgb(TEXT_MUTED))
                .child("No release notes published for this tag.")
                .into_any_element(),
        ]
    } else {
        parse_markdown_blocks(md)
            .into_iter()
            .map(render_release_note_block)
            .collect()
    };

    div()
        .p_3()
        .rounded_md()
        .bg(rgb(BG_ELEVATED))
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(section_label("Release Notes"))
                .child(
                    div()
                        .font_family("Consolas")
                        .text_size(px(9.5))
                        .text_color(rgb(TEXT_MUTED))
                        .child(release.tag.clone()),
                ),
        )
        .child(
            div()
                .p_2p5()
                .rounded_sm()
                .bg(rgb(BG_INSET))
                .border_1()
                .border_color(rgb(BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap_1p5()
                .children(rendered),
        )
}
