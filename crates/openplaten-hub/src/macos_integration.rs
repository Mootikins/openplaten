//! Native macOS desktop lifecycle integration:
//! - `AppKit` `NSStatusBar` / `NSStatusItem` menu bar icon rendered from our Candidate 8B isometric
//!   Bento platen silhouette/strokes as a pure-black anti-aliased `36×36 px` (`18×18 pt @2x` Retina)
//!   template image (`setTemplate(true)`), automatically adapting to Light Mode, Dark Mode, and
//!   tinted macOS menu bars.
//! - Menu bar dropdown with live connected-deck status header (refreshed every 2 seconds via
//!   `NSTimer` on `NSRunLoopCommonModes`), **Open Platen**, **Start on Login**, **Reload Lua
//!   Scripts**, and **Quit `OpenPlaten` Hub**.
//! - Pure cross-platform helpers (template rasterizer, tooltip/status formatting, `.app` bundle
//!   launch target resolution, `launchd` domain/argument builders) unit-tested on every OS.

use std::path::{Path, PathBuf};

/// Rendered pixel dimension for the Retina `@2x` macOS menu bar template icon (`36×36 px`).
pub const MACOS_MENUBAR_ICON_PX: u32 = 36;

/// Logical point dimension for the macOS menu bar template icon (`18×18 pt`).
pub const MACOS_MENUBAR_ICON_PT: f64 = 18.0;

/// Resolved macOS launch action when clicking **Open Platen** from the menu bar item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacLaunchTarget {
    /// Launch or focus the enclosing `.app` bundle via `open -a <bundle>`.
    AppBundle(PathBuf),
    /// Spawn a standalone `platen` executable directly.
    Executable(PathBuf),
}

#[allow(clippy::cast_precision_loss)]
fn blend_black_template_segment(
    pixels: &mut [u8],
    size: u32,
    p0: (f32, f32),
    p1: (f32, f32),
    half_w: f32,
    alpha_scale: f32,
) {
    let scale = 64.0 / size as f32;
    let abx = p1.0 - p0.0;
    let aby = p1.1 - p0.1;
    let len_sq = (abx * abx + aby * aby).max(1e-6);
    let aa = (scale * 0.65).max(0.85);
    let row_stride = size as usize * 4;

    for py in 0..size {
        let cy = (py as f32 + 0.5) * scale;
        let row_offset = py as usize * row_stride;
        for px in 0..size {
            let cx = (px as f32 + 0.5) * scale;
            let proj = (((cx - p0.0) * abx + (cy - p0.1) * aby) / len_sq).clamp(0.0, 1.0);
            let seg_dist = (cx - (p0.0 + proj * abx)).hypot(cy - (p0.1 + proj * aby));
            let cov = ((half_w + aa - seg_dist) / (2.0 * aa)).clamp(0.0, 1.0) * alpha_scale;
            if cov <= 0.001 {
                continue;
            }
            let idx = row_offset + px as usize * 4;
            let dst_a = f32::from(pixels[idx + 3]) / 255.0;
            let out_a = cov + dst_a * (1.0 - cov);
            // Template images encode shape strictly via alpha with pure black RGB (#000000).
            pixels[idx] = 0;
            pixels[idx + 1] = 0;
            pixels[idx + 2] = 0;
            pixels[idx + 3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

/// Paints the Candidate 8B isometric Bento platen silhouette/strokes (matching
/// `assets/branding/openplaten-dock-mono.svg`) into an RGBA byte buffer as pure opaque black
/// (`#000000`) with anti-aliased alpha on a transparent background for `NSImage.setTemplate(true)`.
pub fn paint_macos_menubar_template_rgba(pixels: &mut [u8], size: u32) {
    let Some(expected_len) = (size as usize)
        .checked_mul(size as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return;
    };
    if size == 0 || pixels.len() < expected_len {
        return;
    }
    pixels[..expected_len].fill(0);

    let draw_poly =
        |buf: &mut [u8], pts: &[(f32, f32)], closed: bool, stroke_w: f32, alpha_scale: f32| {
            let count = if closed {
                pts.len()
            } else {
                pts.len().saturating_sub(1)
            };
            let half_w = stroke_w * 0.5;
            for i in 0..count {
                blend_black_template_segment(
                    buf,
                    size,
                    pts[i],
                    pts[(i + 1) % pts.len()],
                    half_w,
                    alpha_scale,
                );
            }
        };

    let target = &mut pixels[..expected_len];
    // Outer isometric platen silhouette (64x64 viewBox)
    draw_poly(
        target,
        &[
            (32.0, 12.0),
            (58.0, 27.0),
            (58.0, 36.0),
            (32.0, 51.0),
            (6.0, 36.0),
            (6.0, 27.0),
        ],
        true,
        2.8,
        1.0,
    );
    // Lower bevel crease
    draw_poly(
        target,
        &[(6.6, 29.5), (32.0, 44.2), (57.4, 29.5)],
        false,
        2.0,
        0.55,
    );
    // Top bento tile
    draw_poly(
        target,
        &[(32.0, 16.8), (43.8, 23.6), (32.0, 30.4), (20.2, 23.6)],
        true,
        2.2,
        1.0,
    );
    // Right bento tile
    draw_poly(
        target,
        &[(47.2, 25.5), (52.0, 28.3), (40.2, 35.1), (35.4, 32.3)],
        true,
        2.2,
        1.0,
    );
    // Left bento tile
    draw_poly(
        target,
        &[(16.8, 25.5), (28.6, 32.3), (23.8, 35.1), (12.0, 28.3)],
        true,
        2.4,
        1.0,
    );
    // Front accent tile
    draw_poly(
        target,
        &[(32.0, 34.2), (36.8, 37.0), (32.0, 39.8), (27.2, 37.0)],
        true,
        2.4,
        1.0,
    );
}

/// Formats the macOS menu bar icon hover tooltip.
#[must_use]
pub fn format_macos_menubar_tooltip(connected_devices: usize) -> String {
    match connected_devices {
        0 => "OpenPlaten Hub — Ready (no decks connected)".to_owned(),
        1 => "OpenPlaten Hub — 1 deck connected".to_owned(),
        n => format!("OpenPlaten Hub — {n} decks connected"),
    }
}

/// Formats the disabled status header displayed at the top of the macOS menu bar dropdown.
#[must_use]
pub fn format_macos_menubar_status_header(connected_devices: usize) -> String {
    match connected_devices {
        1 => "OpenPlaten Hub — 1 deck connected".to_owned(),
        n => format!("OpenPlaten Hub — {n} decks connected"),
    }
}

/// Resolves whether **Open Platen** should activate an enclosing `.app` bundle via `open -a`
/// or spawn a sibling `platen` binary directly.
#[must_use]
pub fn resolve_macos_platen_launch_target(current_exe: &Path) -> MacLaunchTarget {
    if let Some(macos_dir) = current_exe.parent()
        && macos_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
        && let Some(contents_dir) = macos_dir.parent()
        && contents_dir.file_name().and_then(|n| n.to_str()) == Some("Contents")
        && let Some(app_dir) = contents_dir.parent()
        && app_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
                    && name.len() > 4
            })
    {
        return MacLaunchTarget::AppBundle(app_dir.to_path_buf());
    }

    let is_unified_platen = current_exe
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("platen"));
    if is_unified_platen {
        return MacLaunchTarget::Executable(current_exe.to_path_buf());
    }

    match current_exe.parent() {
        Some(parent) => MacLaunchTarget::Executable(parent.join("platen")),
        None => MacLaunchTarget::Executable(PathBuf::from("platen")),
    }
}

/// Formats the per-user `launchd` GUI domain target (`gui/<uid>`).
#[must_use]
pub fn parse_launchd_uid_domain(uid: u32) -> String {
    format!("gui/{uid}")
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod appkit_impl {
    use std::cell::{Cell, RefCell};
    use std::process::Command;
    use std::ptr;
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{
        AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class,
        msg_send, sel,
    };
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBitmapFormat, NSBitmapImageRep,
        NSControlStateValueOff, NSControlStateValueOn, NSDeviceRGBColorSpace, NSImage, NSMenu,
        NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSObject, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer};
    use tokio_util::sync::CancellationToken;

    use super::{
        MACOS_MENUBAR_ICON_PT, MACOS_MENUBAR_ICON_PX, MacLaunchTarget,
        format_macos_menubar_status_header, format_macos_menubar_tooltip,
        paint_macos_menubar_template_rgba, resolve_macos_platen_launch_target,
    };
    use crate::platform_integration;
    use crate::runner::{HubCliArgs, run_hub_with_menubar_state};
    use crate::session::HubState;

    const MENUBAR_REFRESH_SECS: f64 = 2.0;
    const HUB_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

    struct MenuBarIvars {
        hub: Arc<HubState>,
        cancel: CancellationToken,
        tokio_handle: tokio::runtime::Handle,
        status_header_item: Retained<NSMenuItem>,
        autostart_item: Retained<NSMenuItem>,
        status_item: Retained<NSStatusItem>,
        timer: RefCell<Option<Retained<NSTimer>>>,
        hub_done_rx: RefCell<Option<mpsc::Receiver<()>>>,
        hub_thread: RefCell<Option<JoinHandle<()>>>,
        quitting: Cell<bool>,
    }

    define_class!(
        // SAFETY:
        // - `NSObject` has no subclassing invariants.
        // - `MenuBarTarget` is marked `MainThreadOnly` and does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = MenuBarIvars]
        struct MenuBarTarget;

        impl MenuBarTarget {
            #[unsafe(method(openPlaten:))]
            fn open_platen(&self, _sender: Option<&AnyObject>) {
                open_or_focus_platen();
            }

            #[unsafe(method(toggleAutostart:))]
            fn toggle_autostart(&self, _sender: Option<&AnyObject>) {
                let current = platform_integration::is_autostart_enabled().unwrap_or(false);
                match platform_integration::set_autostart_enabled(!current) {
                    Ok(enabled) => {
                        self.ivars().autostart_item.setState(if enabled {
                            NSControlStateValueOn
                        } else {
                            NSControlStateValueOff
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed toggling macOS LaunchAgent auto-start");
                    }
                }
            }

            #[unsafe(method(reloadLua:))]
            fn reload_lua(&self, _sender: Option<&AnyObject>) {
                let hub = Arc::clone(&self.ivars().hub);
                self.ivars().tokio_handle.spawn(async move {
                    if let Err(err) = hub.reload_all_scripts().await {
                        tracing::warn!(?err, "menu bar Lua script reload failed");
                    }
                });
            }

            #[unsafe(method(quitHub:))]
            fn quit_hub(&self, _sender: Option<&AnyObject>) {
                self.perform_graceful_quit();
            }

            #[unsafe(method(refreshMenu:))]
            fn refresh_menu(&self, _timer: Option<&AnyObject>) {
                if self.ivars().cancel.is_cancelled() {
                    self.perform_graceful_quit();
                    return;
                }
                self.update_status_labels();
            }
        }
    );

    impl MenuBarTarget {
        fn new(mtm: MainThreadMarker, ivars: MenuBarIvars) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(ivars);
            // SAFETY: `NSObject -init` initializes the allocated subclass cleanly.
            unsafe { msg_send![super(this), init] }
        }

        fn update_status_labels(&self) {
            let mtm = self.mtm();
            let count = self.ivars().hub.active_device_count();
            let header = format_macos_menubar_status_header(count);
            self.ivars()
                .status_header_item
                .setTitle(&NSString::from_str(&header));

            let tooltip = format_macos_menubar_tooltip(count);
            if let Some(button) = self.ivars().status_item.button(mtm) {
                button.setToolTip(Some(&NSString::from_str(&tooltip)));
            }

            let autostart = platform_integration::is_autostart_enabled().unwrap_or(false);
            self.ivars().autostart_item.setState(if autostart {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
        }

        fn perform_graceful_quit(&self) {
            if self.ivars().quitting.replace(true) {
                return;
            }
            if let Some(timer) = self.ivars().timer.borrow_mut().take() {
                timer.invalidate();
            }
            self.ivars().cancel.cancel();

            if let Some(done_rx) = self.ivars().hub_done_rx.borrow_mut().take() {
                if done_rx.recv_timeout(HUB_SHUTDOWN_TIMEOUT).is_ok() {
                    if let Some(handle) = self.ivars().hub_thread.borrow_mut().take() {
                        let _ = handle.join();
                    }
                } else {
                    tracing::warn!(
                        timeout_secs = HUB_SHUTDOWN_TIMEOUT.as_secs(),
                        "timed out waiting for Hub background thread shutdown"
                    );
                }
            }

            NSStatusBar::systemStatusBar().removeStatusItem(&self.ivars().status_item);
            let app = NSApplication::sharedApplication(self.mtm());
            app.terminate(None);
        }
    }

    fn open_or_focus_platen() {
        let Ok(exe) = std::env::current_exe() else {
            tracing::warn!("failed to resolve current_exe path for Open Platen");
            return;
        };
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        match resolve_macos_platen_launch_target(&resolved) {
            MacLaunchTarget::AppBundle(bundle_path) => {
                if let Err(err) = Command::new("open").arg("-a").arg(&bundle_path).spawn() {
                    tracing::warn!(
                        path = %bundle_path.display(),
                        error = %err,
                        "failed to open Platen.app bundle"
                    );
                }
            }
            MacLaunchTarget::Executable(platen_bin) => {
                if !platen_bin.is_file() {
                    tracing::warn!(
                        path = %platen_bin.display(),
                        "platen executable not found for Open Platen menu action"
                    );
                    return;
                }
                if let Err(err) = Command::new(&platen_bin).spawn() {
                    tracing::warn!(
                        path = %platen_bin.display(),
                        error = %err,
                        "failed to launch platen executable"
                    );
                }
            }
        }
    }

    fn create_template_menubar_image() -> Result<Retained<NSImage>, String> {
        let size = MACOS_MENUBAR_ICON_PX;
        let byte_len = (size as usize)
            .checked_mul(size as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "template icon buffer size overflow".to_owned())?;
        let mut rgba = vec![0u8; byte_len];
        paint_macos_menubar_template_rgba(&mut rgba, size);

        let dim = isize::try_from(size).map_err(|_| "template icon dimension overflow")?;
        let bytes_per_row =
            isize::try_from(size * 4).map_err(|_| "template icon row stride overflow")?;

        // SAFETY: Passing `planes = null` asks AppKit to allocate and own the backing buffer;
        // we verify `bitmapData()` is non-null before copying `byte_len` bytes into it.
        let rep = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                ptr::null_mut(),
                dim,
                dim,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                NSBitmapFormat::AlphaNonpremultiplied,
                bytes_per_row,
                32,
            )
        }
        .ok_or_else(|| "failed to allocate NSBitmapImageRep for menu bar icon".to_owned())?;

        let dst = rep.bitmapData();
        if dst.is_null() {
            return Err("NSBitmapImageRep returned null bitmapData".to_owned());
        }
        // SAFETY: `dst` points to a newly allocated `size * size * 4` byte bitmap buffer owned by `rep`.
        unsafe {
            ptr::copy_nonoverlapping(rgba.as_ptr(), dst, byte_len);
        }

        let pt_size = NSSize::new(MACOS_MENUBAR_ICON_PT, MACOS_MENUBAR_ICON_PT);
        rep.setSize(pt_size);

        let image = NSImage::initWithSize(NSImage::alloc(), pt_size);
        image.addRepresentation(rep.as_super());
        image.setTemplate(true);
        Ok(image)
    }

    struct ReadyHub {
        hub: Arc<HubState>,
        tokio_handle: tokio::runtime::Handle,
    }

    /// Runs the macOS `NSApplication` + `NSStatusItem` menu bar event loop on the main thread
    /// while driving the Tokio Hub daemon on a background thread.
    #[allow(clippy::too_many_lines)]
    pub fn run_hub_with_macos_menubar(args: HubCliArgs) -> Result<(), String> {
        let mtm = MainThreadMarker::new().ok_or_else(|| {
            "macOS menu bar must be initialized on the process main thread".to_owned()
        })?;

        let cancel = CancellationToken::new();
        let hub_cancel = cancel.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<ReadyHub, String>>(1);
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

        let hub_thread = thread::Builder::new()
            .name("openplaten-hub-tokio".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ =
                            ready_tx.send(Err(format!("failed to create Tokio runtime: {err}")));
                        let _ = done_tx.send(());
                        return;
                    }
                };
                let handle = runtime.handle().clone();
                let (state_tx, state_rx) = mpsc::sync_channel::<Arc<HubState>>(1);
                let ready_tx_bridge = ready_tx.clone();
                let handle_for_bridge = handle.clone();
                runtime.spawn(async move {
                    if let Ok(hub) = state_rx.recv() {
                        let _ = ready_tx_bridge.send(Ok(ReadyHub {
                            hub,
                            tokio_handle: handle_for_bridge,
                        }));
                    }
                });

                if let Err(err) = runtime.block_on(run_hub_with_menubar_state(
                    args,
                    hub_cancel,
                    None,
                    Some(state_tx),
                )) {
                    let _ = ready_tx.send(Err(err));
                }
                drop(runtime);
                let _ = done_tx.send(());
            })
            .map_err(|err| format!("failed to spawn Hub Tokio thread: {err}"))?;

        let ready = match ready_rx.recv() {
            Ok(Ok(ready)) => ready,
            Ok(Err(err)) => {
                cancel.cancel();
                let _ = hub_thread.join();
                return Err(err);
            }
            Err(_) => {
                cancel.cancel();
                let _ = hub_thread.join();
                return Err("Hub background thread exited before initializing".to_owned());
            }
        };

        let app = NSApplication::sharedApplication(mtm);
        let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
        let initial_count = ready.hub.active_device_count();

        if let Some(button) = status_item.button(mtm) {
            match create_template_menubar_image() {
                Ok(image) => button.setImage(Some(&image)),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to create macOS menu bar template icon");
                }
            }
            let tip = format_macos_menubar_tooltip(initial_count);
            button.setToolTip(Some(&NSString::from_str(&tip)));
        }

        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("OpenPlaten Hub"));
        menu.setAutoenablesItems(false);

        let header_text = format_macos_menubar_status_header(initial_count);
        // SAFETY: Empty key equivalent and `None` action create a valid non-interactive header item.
        let status_header_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(&header_text),
                None,
                &NSString::from_str(""),
            )
        };
        status_header_item.setEnabled(false);

        // SAFETY: Valid menu item selectors implemented on `MenuBarTarget`.
        let open_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Open Platen"),
                Some(sel!(openPlaten:)),
                &NSString::from_str(""),
            )
        };
        let autostart_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Start on Login"),
                Some(sel!(toggleAutostart:)),
                &NSString::from_str(""),
            )
        };
        autostart_item.setState(
            if platform_integration::is_autostart_enabled().unwrap_or(false) {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            },
        );
        let reload_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Reload Lua Scripts"),
                Some(sel!(reloadLua:)),
                &NSString::from_str(""),
            )
        };
        let quit_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Quit OpenPlaten Hub"),
                Some(sel!(quitHub:)),
                &NSString::from_str("q"),
            )
        };

        let target = MenuBarTarget::new(
            mtm,
            MenuBarIvars {
                hub: ready.hub,
                cancel,
                tokio_handle: ready.tokio_handle,
                status_header_item: status_header_item.clone(),
                autostart_item: autostart_item.clone(),
                status_item: status_item.clone(),
                timer: RefCell::new(None),
                hub_done_rx: RefCell::new(Some(done_rx)),
                hub_thread: RefCell::new(Some(hub_thread)),
                quitting: Cell::new(false),
            },
        );

        let target_obj: &AnyObject = target.as_super().as_super();
        // SAFETY: `target` stays alive for the entire `app.run()` lifetime below and implements all
        // selectors attached to these menu items and timer.
        unsafe {
            open_item.setTarget(Some(target_obj));
            autostart_item.setTarget(Some(target_obj));
            reload_item.setTarget(Some(target_obj));
            quit_item.setTarget(Some(target_obj));
        }

        menu.addItem(&status_header_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&open_item);
        menu.addItem(&autostart_item);
        menu.addItem(&reload_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&quit_item);
        status_item.setMenu(Some(&menu));

        // SAFETY: `target_obj` implements `refreshMenu:` and timer is invalidated during quit.
        let timer = unsafe {
            NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                MENUBAR_REFRESH_SECS,
                target_obj,
                sel!(refreshMenu:),
                None,
                true,
            )
        };
        // SAFETY: Scheduling on the main run loop in common modes keeps updates firing while the
        // dropdown menu is open.
        unsafe {
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        }
        *target.ivars().timer.borrow_mut() = Some(timer);

        tracing::info!("macOS NSStatusItem menu bar initialized");
        app.run();

        // Fallback cleanup if `app.run()` returned without invoking `perform_graceful_quit`.
        target.perform_graceful_quit();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub use appkit_impl::run_hub_with_macos_menubar;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_icon_rasterizer_paints_pure_black_alpha_silhouette() {
        let size = MACOS_MENUBAR_ICON_PX;
        let mut rgba = vec![0u8; (size * size * 4) as usize];
        paint_macos_menubar_template_rgba(&mut rgba, size);

        let mut opaque_pixels = 0usize;
        let mut transparent_pixels = 0usize;
        for px in rgba.as_chunks::<4>().0 {
            // Pure black template RGB regardless of alpha so AppKit tints uniformly.
            assert_eq!(px[0], 0, "template R must be 0");
            assert_eq!(px[1], 0, "template G must be 0");
            assert_eq!(px[2], 0, "template B must be 0");
            if px[3] > 200 {
                opaque_pixels += 1;
            } else if px[3] == 0 {
                transparent_pixels += 1;
            }
        }
        assert!(opaque_pixels > 40, "expected crisp visible stroke pixels");
        assert!(
            transparent_pixels > 200,
            "expected transparent background around platen silhouette"
        );
        // Corners must stay completely transparent.
        assert_eq!(rgba[3], 0);
        assert_eq!(rgba[(size as usize - 1) * 4 + 3], 0);

        // Guard against undersized buffer / zero size without panicking.
        let mut tiny = [0xAAu8; 4];
        paint_macos_menubar_template_rgba(&mut tiny, 36);
        assert_eq!(tiny, [0xAAu8; 4]);
        paint_macos_menubar_template_rgba(&mut tiny, 0);
    }

    #[test]
    fn menubar_tooltip_and_status_header_pluralize_cleanly() {
        assert_eq!(
            format_macos_menubar_tooltip(0),
            "OpenPlaten Hub — Ready (no decks connected)"
        );
        assert_eq!(
            format_macos_menubar_tooltip(1),
            "OpenPlaten Hub — 1 deck connected"
        );
        assert_eq!(
            format_macos_menubar_tooltip(4),
            "OpenPlaten Hub — 4 decks connected"
        );

        assert_eq!(
            format_macos_menubar_status_header(0),
            "OpenPlaten Hub — 0 decks connected"
        );
        assert_eq!(
            format_macos_menubar_status_header(1),
            "OpenPlaten Hub — 1 deck connected"
        );
        assert_eq!(
            format_macos_menubar_status_header(2),
            "OpenPlaten Hub — 2 decks connected"
        );
    }

    #[test]
    fn resolve_launch_target_detects_app_bundle_and_standalone_binary() {
        assert_eq!(
            resolve_macos_platen_launch_target(Path::new(
                "/Applications/Platen.app/Contents/MacOS/platen"
            )),
            MacLaunchTarget::AppBundle(PathBuf::from("/Applications/Platen.app"))
        );
        assert_eq!(
            resolve_macos_platen_launch_target(Path::new(
                "/Users/alex/Applications/Platen.app/Contents/MacOS/platen-hub"
            )),
            MacLaunchTarget::AppBundle(PathBuf::from("/Users/alex/Applications/Platen.app"))
        );
        assert_eq!(
            resolve_macos_platen_launch_target(Path::new("/usr/local/bin/platen")),
            MacLaunchTarget::Executable(PathBuf::from("/usr/local/bin/platen"))
        );
        assert_eq!(
            resolve_macos_platen_launch_target(Path::new("/Users/alex/.local/bin/platen-hub")),
            MacLaunchTarget::Executable(PathBuf::from("/Users/alex/.local/bin/platen"))
        );
    }

    #[test]
    fn launchd_uid_domain_formats_gui_domain() {
        assert_eq!(parse_launchd_uid_domain(501), "gui/501");
        assert_eq!(parse_launchd_uid_domain(0), "gui/0");
    }
}
