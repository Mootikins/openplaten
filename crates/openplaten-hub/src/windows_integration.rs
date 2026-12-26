//! Native Windows desktop lifecycle integration:
//! - Login auto-start management via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//!   (direct Win32 Registry API — zero shell calls).
//! - Lightweight pure-Win32 `Shell_NotifyIconW` system tray with generated icon, dynamic
//!   connected-deck tooltip, and right-click context menu (**Open Platen**, **Start on Login**,
//!   **Reload Lua Scripts**, **Quit `OpenPlaten` Hub**).
//! - Pure cross-platform command-line quoting & tooltip formatting helpers unit-tested on all OSes.

use std::path::Path;

/// `HKCU` Registry subkey controlling per-user login auto-start applications.
pub const AUTOSTART_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Registry value name under [`AUTOSTART_RUN_KEY`] owned by `platen-hub`.
pub const AUTOSTART_VALUE_NAME: &str = "OpenPlatenHub";

/// Default CLI flags persisted when registering login auto-start for `exe_name`.
///
/// - Unified `platen` / `platen.exe`: launches `hub --standalone-preset [--tray] --wss-bind 0.0.0.0:4171`.
/// - Standalone `platen-hub` / `platen-hub.exe`: launches `--standalone-preset [--tray]`.
#[must_use]
pub fn default_autostart_args_for_exe_name(exe_name: &str, with_tray: bool) -> Vec<&'static str> {
    let is_unified_platen = Path::new(exe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("platen"));

    if is_unified_platen {
        if with_tray {
            vec![
                "hub",
                "--standalone-preset",
                "--tray",
                "--wss-bind",
                "0.0.0.0:4171",
            ]
        } else {
            vec!["hub", "--standalone-preset", "--wss-bind", "0.0.0.0:4171"]
        }
    } else if with_tray {
        vec!["--standalone-preset", "--tray"]
    } else {
        vec!["--standalone-preset"]
    }
}

/// Default CLI flags persisted when registering login auto-start for the current executable.
#[must_use]
pub fn default_autostart_args(with_tray: bool) -> Vec<&'static str> {
    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    default_autostart_args_for_exe_name(exe_name.as_deref().unwrap_or("platen-hub"), with_tray)
}

/// Quotes a single Windows command-line argument using standard `CommandLineToArgvW` rules.
fn quote_windows_arg(arg: &str) -> Result<String, String> {
    if arg.contains('\0') || arg.chars().any(char::is_control) {
        return Err("auto-start argument contains NUL or control character".to_owned());
    }
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return Ok(arg.to_owned());
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(ch);
                backslashes = 0;
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

/// Formats a properly quoted `HKCU\...\Run` command line for `exe_path` and `args`.
pub fn format_autostart_command(exe_path: &Path, args: &[&str]) -> Result<String, String> {
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;
    if exe_str.is_empty() || exe_str.contains('\0') || exe_str.chars().any(char::is_control) {
        return Err("executable path is empty or contains invalid characters".to_owned());
    }
    // Always quote the executable path so spaces in `%LOCALAPPDATA%` or user profile directories
    // cannot trigger Windows unquoted-service-path ambiguity.
    let mut out = String::with_capacity(exe_str.len() + 32);
    out.push('"');
    if exe_str.contains('"') {
        return Err("executable path cannot contain double quotes".to_owned());
    }
    out.push_str(exe_str);
    out.push('"');

    for arg in args {
        out.push(' ');
        out.push_str(&quote_windows_arg(arg)?);
    }
    Ok(out)
}

/// Formats the system tray hover tooltip (truncated safely within Win32 `szTip` 127 UTF-16 units).
#[must_use]
pub fn format_tray_tooltip(connected_decks: usize) -> String {
    let raw = match connected_decks {
        0 => "OpenPlaten Hub — Ready (no decks connected)".to_owned(),
        1 => "OpenPlaten Hub — 1 deck connected".to_owned(),
        n => format!("OpenPlaten Hub — {n} decks connected"),
    };
    raw.chars().take(127).collect()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32_impl {
    use std::mem::size_of;
    use std::path::PathBuf;
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;
    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, HBITMAP, HGDIOBJ, RGBQUAD,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CW_USEDEFAULT, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
        DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW,
        GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, HICON, HMENU, ICONINFO,
        IsIconic, KillTimer, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PostMessageW,
        PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SW_RESTORE, SW_SHOW,
        SetForegroundWindow, SetTimer, SetWindowLongPtrW, ShowWindow, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, UnregisterClassW,
        WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL,
        WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
    };
    use windows::core::{PCWSTR, w};

    use super::{
        AUTOSTART_RUN_KEY, AUTOSTART_VALUE_NAME, default_autostart_args, format_autostart_command,
        format_tray_tooltip,
    };
    use crate::session::HubState;

    const WM_TRAY_ICON: u32 = WM_APP + 0x41;
    const TRAY_ICON_ID: u32 = 1;
    const TRAY_TIMER_ID: usize = 1;
    const TRAY_TOOLTIP_INTERVAL_MS: u32 = 2_000;

    const MENU_OPEN_PLATEN: usize = 1001;
    const MENU_TOGGLE_AUTOSTART: usize = 1002;
    const MENU_RELOAD_LUA: usize = 1003;
    const MENU_QUIT_HUB: usize = 1004;

    const TRAY_CLASS_NAME: PCWSTR = w!("OpenPlatenHubTrayWindow");

    struct HkeyGuard(HKEY);

    impl Drop for HkeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was opened/created via Win32 Registry APIs and is owned here.
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    fn copy_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (idx, unit) in text.encode_utf16().enumerate() {
            if idx + 1 >= dst.len() {
                break;
            }
            dst[idx] = unit;
        }
    }

    pub fn autostart_command_value() -> Result<Option<String>, String> {
        let subkey = to_wide_null(AUTOSTART_RUN_KEY);
        let value_name = to_wide_null(AUTOSTART_VALUE_NAME);
        let mut hkey = HKEY::default();
        // SAFETY: Read-only registry lookup for the current user's Run key.
        let open_err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_READ,
                &raw mut hkey,
            )
        };
        if open_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open_err != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW failed: {open_err:?}"));
        }
        let guard = HkeyGuard(hkey);

        let mut val_type = REG_VALUE_TYPE(0);
        let mut byte_len = 0u32;
        let query_err = unsafe {
            RegQueryValueExW(
                guard.0,
                PCWSTR(value_name.as_ptr()),
                None,
                Some(&raw mut val_type),
                None,
                Some(&raw mut byte_len),
            )
        };
        if query_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if query_err != ERROR_SUCCESS {
            return Err(format!("RegQueryValueExW (size) failed: {query_err:?}"));
        }
        if val_type != REG_SZ || byte_len == 0 {
            return Ok(None);
        }

        let capped = (byte_len as usize).min(16 * 1024);
        let mut buf = vec![0u8; capped];
        let mut read_len = capped as u32;
        let read_err = unsafe {
            RegQueryValueExW(
                guard.0,
                PCWSTR(value_name.as_ptr()),
                None,
                Some(&raw mut val_type),
                Some(buf.as_mut_ptr()),
                Some(&raw mut read_len),
            )
        };
        if read_err != ERROR_SUCCESS {
            return Err(format!("RegQueryValueExW (data) failed: {read_err:?}"));
        }
        let unit_count = (read_len as usize) / 2;
        let units: Vec<u16> = buf[..unit_count * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        Ok(Some(String::from_utf16_lossy(&units)))
    }

    pub fn is_autostart_enabled() -> Result<bool, String> {
        Ok(autostart_command_value()?.is_some_and(|v| !v.trim().is_empty()))
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<bool, String> {
        let subkey = to_wide_null(AUTOSTART_RUN_KEY);
        let value_name = to_wide_null(AUTOSTART_VALUE_NAME);
        let mut hkey = HKEY::default();
        // SAFETY: Opens/creates per-user `HKCU\...\Run` key with `KEY_SET_VALUE` only.
        let create_err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &raw mut hkey,
                None,
            )
        };
        if create_err != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW failed: {create_err:?}"));
        }
        let guard = HkeyGuard(hkey);

        if enabled {
            let exe = std::env::current_exe()
                .map_err(|err| format!("failed to resolve current_exe path: {err}"))?;
            let cmd = format_autostart_command(&exe, &default_autostart_args(true))?;
            let wide = to_wide_null(&cmd);
            let bytes: &[u8] =
                unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
            let set_err = unsafe {
                RegSetValueExW(
                    guard.0,
                    PCWSTR(value_name.as_ptr()),
                    None,
                    REG_SZ,
                    Some(bytes),
                )
            };
            if set_err != ERROR_SUCCESS {
                return Err(format!("RegSetValueExW failed: {set_err:?}"));
            }
            Ok(true)
        } else {
            let del_err = unsafe { RegDeleteValueW(guard.0, PCWSTR(value_name.as_ptr())) };
            if del_err != ERROR_SUCCESS && del_err != ERROR_FILE_NOT_FOUND {
                return Err(format!("RegDeleteValueW failed: {del_err:?}"));
            }
            Ok(false)
        }
    }

    struct TrayWindowState {
        hub: Arc<HubState>,
        cancel: CancellationToken,
        tokio_handle: tokio::runtime::Handle,
        icon: HICON,
        taskbar_created_msg: u32,
        tooltip_cache: String,
    }

    fn blend_tray_segment(
        buf: &mut [u32],
        p0: (f32, f32),
        p1: (f32, f32),
        half_w: f32,
        rgb: (u8, u8, u8),
        alpha_scale: f32,
    ) {
        const DIM: u8 = 32;
        let abx = p1.0 - p0.0;
        let aby = p1.1 - p0.1;
        let len_sq = (abx * abx + aby * aby).max(1e-6);
        for py in 0..DIM {
            let cy = (f32::from(py) + 0.5) * 2.0;
            for px in 0..DIM {
                let cx = (f32::from(px) + 0.5) * 2.0;
                let proj = (((cx - p0.0) * abx + (cy - p0.1) * aby) / len_sq).clamp(0.0, 1.0);
                let seg_dist = (cx - (p0.0 + proj * abx)).hypot(cy - (p0.1 + proj * aby));
                let cov = ((half_w + 1.1 - seg_dist) / 2.2).clamp(0.0, 1.0) * alpha_scale;
                if cov <= 0.001 {
                    continue;
                }
                let idx = usize::from(py) * usize::from(DIM) + usize::from(px);
                let prev = buf[idx];
                let da = f32::from(((prev >> 24) & 0xFF) as u8) / 255.0;
                let dr = f32::from(((prev >> 16) & 0xFF) as u8) / 255.0;
                let dg = f32::from(((prev >> 8) & 0xFF) as u8) / 255.0;
                let db = f32::from((prev & 0xFF) as u8) / 255.0;
                let out_a = cov + da * (1.0 - cov);
                if out_a <= 1e-5 {
                    continue;
                }
                let blend = |sc: u8, dc: f32| -> u32 {
                    let src_f = f32::from(sc) / 255.0;
                    let out = (src_f * cov + dc * da * (1.0 - cov)) / out_a;
                    (out.clamp(0.0, 1.0) * 255.0).round() as u32
                };
                let oa = (out_a.clamp(0.0, 1.0) * 255.0).round() as u32;
                buf[idx] = (oa << 24)
                    | (blend(rgb.0, dr) << 16)
                    | (blend(rgb.1, dg) << 8)
                    | blend(rgb.2, db);
            }
        }
    }

    fn paint_tray_icon_bgra(pixels: &mut [u32]) {
        pixels.fill(0);
        let draw_poly = |buf: &mut [u32],
                         pts: &[(f32, f32)],
                         closed: bool,
                         half_w: f32,
                         rgb: (u8, u8, u8),
                         alpha_scale: f32| {
            let count = if closed {
                pts.len()
            } else {
                pts.len().saturating_sub(1)
            };
            for i in 0..count {
                blend_tray_segment(
                    buf,
                    pts[i],
                    pts[(i + 1) % pts.len()],
                    half_w,
                    rgb,
                    alpha_scale,
                );
            }
        };

        // Candidate 8B isometric Bento platen silhouette/strokes (64x64 viewBox)
        draw_poly(
            pixels,
            &[
                (32.0, 12.0),
                (58.0, 27.0),
                (58.0, 36.0),
                (32.0, 51.0),
                (6.0, 36.0),
                (6.0, 27.0),
            ],
            true,
            1.6,
            (203, 213, 225),
            1.0,
        );
        draw_poly(
            pixels,
            &[(6.6, 29.5), (32.0, 44.2), (57.4, 29.5)],
            false,
            1.25,
            (100, 116, 139),
            0.88,
        );
        draw_poly(
            pixels,
            &[(32.0, 16.8), (43.8, 23.6), (32.0, 30.4), (20.2, 23.6)],
            true,
            1.35,
            (226, 232, 240),
            0.96,
        );
        draw_poly(
            pixels,
            &[(47.2, 25.5), (52.0, 28.3), (40.2, 35.1), (35.4, 32.3)],
            true,
            1.35,
            (226, 232, 240),
            0.96,
        );
        draw_poly(
            pixels,
            &[(16.8, 25.5), (28.6, 32.3), (23.8, 35.1), (12.0, 28.3)],
            true,
            1.5,
            (56, 189, 248),
            1.0,
        );
        draw_poly(
            pixels,
            &[(32.0, 34.2), (36.8, 37.0), (32.0, 39.8), (27.2, 37.0)],
            true,
            1.5,
            (245, 158, 11),
            1.0,
        );
    }

    fn create_openplaten_tray_icon() -> Result<HICON, String> {
        const SIZE: i32 = 32;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE,
                biHeight: -SIZE, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default(); 1],
        };

        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        // SAFETY: Valid `BITMAPINFO` describing a 32x32 32-bpp BGRA top-down DIB section.
        let color_bmp: HBITMAP = unsafe {
            CreateDIBSection(None, &raw const bmi, DIB_RGB_COLORS, &raw mut bits, None, 0)
        }
        .map_err(|err| format!("CreateDIBSection failed: {err}"))?;
        if bits.is_null() {
            let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
            return Err("CreateDIBSection returned null pixel buffer".to_owned());
        }

        let pixels =
            unsafe { std::slice::from_raw_parts_mut(bits.cast::<u32>(), (SIZE * SIZE) as usize) };
        paint_tray_icon_bgra(pixels);

        let mask_bytes = [0u8; (SIZE * SIZE / 8) as usize];
        let mask_bmp = unsafe { CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bytes.as_ptr().cast())) };
        if mask_bmp.is_invalid() {
            let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
            return Err("CreateBitmap failed for tray icon mask".to_owned());
        }

        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon_res = unsafe { CreateIconIndirect(&raw const info) };
        let _ = unsafe { DeleteObject(HGDIOBJ(mask_bmp.0)) };
        let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };

        icon_res.map_err(|err| format!("CreateIconIndirect failed: {err}"))
    }

    fn build_notify_data(hwnd: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: icon,
            ..Default::default()
        };
        copy_tip(&mut nid.szTip, tooltip);
        nid
    }

    fn sibling_platen_exe() -> Option<PathBuf> {
        let current = std::env::current_exe().ok()?;
        let candidate = current.parent()?.join("platen.exe");
        candidate.is_file().then_some(candidate)
    }

    fn current_exe_if_unified_platen() -> Option<PathBuf> {
        let current = std::env::current_exe().ok()?;
        let is_platen = current
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("platen"));
        is_platen.then_some(current)
    }

    fn open_or_focus_platen() {
        // SAFETY: Pure window title lookup to focus an existing Platen window if running.
        let existing = unsafe { FindWindowW(None, w!("Platen")) }.ok();
        if let Some(hwnd) = existing
            && !hwnd.0.is_null()
        {
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                } else {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            return;
        }
        if let Some(exe) = current_exe_if_unified_platen().or_else(sibling_platen_exe) {
            if let Err(err) = Command::new(&exe).spawn() {
                tracing::warn!(path = %exe.display(), error = %err, "failed to launch platen.exe");
            }
        } else {
            tracing::warn!("platen.exe not found next to platen-hub.exe");
        }
    }

    fn show_context_menu(hwnd: HWND) {
        let Ok(menu): Result<HMENU, _> = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let autostart = is_autostart_enabled().unwrap_or(false);
        let autostart_flags = MF_STRING | if autostart { MF_CHECKED } else { MF_UNCHECKED };

        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_PLATEN, w!("Open Platen"));
            let _ = AppendMenuW(
                menu,
                autostart_flags,
                MENU_TOGGLE_AUTOSTART,
                w!("Start on Login"),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_RELOAD_LUA, w!("Reload Lua Scripts"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT_HUB, w!("Quit OpenPlaten Hub"));

            let mut pt = POINT::default();
            let _ = GetCursorPos(&raw mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }

    fn refresh_tooltip(hwnd: HWND, st: &mut TrayWindowState) {
        let next = format_tray_tooltip(st.hub.active_device_count());
        if next != st.tooltip_cache {
            let nid = build_notify_data(hwnd, st.icon, &next);
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const nid) };
            st.tooltip_cache = next;
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWindowState;
        if let Some(st) = unsafe { ptr.as_mut() } {
            if st.taskbar_created_msg != 0 && msg == st.taskbar_created_msg {
                let nid = build_notify_data(hwnd, st.icon, &st.tooltip_cache);
                let _ = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const nid) };
                return LRESULT(0);
            }
            match msg {
                WM_TRAY_ICON => {
                    let event = (lparam.0 as u32) & 0xFFFF;
                    if event == WM_RBUTTONUP {
                        show_context_menu(hwnd);
                    } else if event == WM_LBUTTONDBLCLK {
                        open_or_focus_platen();
                    }
                    return LRESULT(0);
                }
                WM_TIMER => {
                    refresh_tooltip(hwnd, st);
                    return LRESULT(0);
                }
                WM_COMMAND => {
                    let cmd = wparam.0 & 0xFFFF;
                    match cmd {
                        MENU_OPEN_PLATEN => open_or_focus_platen(),
                        MENU_TOGGLE_AUTOSTART => {
                            let cur = is_autostart_enabled().unwrap_or(false);
                            if let Err(err) = set_autostart_enabled(!cur) {
                                tracing::warn!(error = %err, "failed toggling Windows auto-start");
                            }
                        }
                        MENU_RELOAD_LUA => {
                            let hub = Arc::clone(&st.hub);
                            st.tokio_handle.spawn(async move {
                                if let Err(err) = hub.reload_all_scripts().await {
                                    tracing::warn!(?err, "tray Lua script reload failed");
                                }
                            });
                        }
                        MENU_QUIT_HUB => {
                            st.cancel.cancel();
                            let _ = unsafe { DestroyWindow(hwnd) };
                        }
                        _ => {}
                    }
                    return LRESULT(0);
                }
                WM_CLOSE => {
                    let _ = unsafe { DestroyWindow(hwnd) };
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    let _ = unsafe { KillTimer(Some(hwnd), TRAY_TIMER_ID) };
                    let nid = NOTIFYICONDATAW {
                        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                        hWnd: hwnd,
                        uID: TRAY_ICON_ID,
                        ..Default::default()
                    };
                    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const nid) };
                    unsafe { PostQuitMessage(0) };
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// RAII handle owning the dedicated Win32 system tray UI thread.
    pub struct TrayHandle {
        hwnd: AtomicIsize,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayHandle {
        /// Posts `WM_CLOSE` to the hidden tray window and joins the tray thread cleanly.
        pub fn shutdown(&mut self) {
            let raw = self.hwnd.swap(0, Ordering::AcqRel);
            if raw != 0 {
                let hwnd = HWND(raw as *mut std::ffi::c_void);
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    pub fn spawn_system_tray(
        hub: Arc<HubState>,
        cancel: CancellationToken,
        tokio_handle: tokio::runtime::Handle,
    ) -> Result<TrayHandle, String> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);

        let handle = thread::Builder::new()
            .name("openplaten-hub-tray".to_owned())
            .spawn(move || {
                let hinstance = match unsafe { GetModuleHandleW(None) } {
                    Ok(h) => h,
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("GetModuleHandleW failed: {err}")));
                        return;
                    }
                };
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: TRAY_CLASS_NAME,
                    ..Default::default()
                };
                let atom = unsafe { RegisterClassExW(&raw const wc) };
                if atom == 0 {
                    // May already be registered within the same process; continue cautiously.
                    tracing::debug!("RegisterClassExW returned 0 for tray class");
                }

                let hwnd = match unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        TRAY_CLASS_NAME,
                        w!("OpenPlaten Hub Tray"),
                        WS_OVERLAPPED,
                        CW_USEDEFAULT,
                        CW_USEDEFAULT,
                        0,
                        0,
                        None,
                        None,
                        Some(hinstance.into()),
                        None,
                    )
                } {
                    Ok(h) => h,
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {err}")));
                        return;
                    }
                };

                let icon = match create_openplaten_tray_icon() {
                    Ok(ic) => ic,
                    Err(err) => {
                        let _ = unsafe { DestroyWindow(hwnd) };
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
                let initial_tip = format_tray_tooltip(hub.active_device_count());
                let state = Box::new(TrayWindowState {
                    hub,
                    cancel,
                    tokio_handle,
                    icon,
                    taskbar_created_msg,
                    tooltip_cache: initial_tip.clone(),
                });
                let state_ptr = Box::into_raw(state);
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize) };

                let nid = build_notify_data(hwnd, icon, &initial_tip);
                if !unsafe { Shell_NotifyIconW(NIM_ADD, &raw const nid) }.as_bool() {
                    tracing::warn!("Shell_NotifyIconW(NIM_ADD) returned false");
                }
                let _ =
                    unsafe { SetTimer(Some(hwnd), TRAY_TIMER_ID, TRAY_TOOLTIP_INTERVAL_MS, None) };

                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
                    let _ = unsafe { TranslateMessage(&raw const msg) };
                    unsafe { DispatchMessageW(&raw const msg) };
                }

                // Clear GWLP_USERDATA before freeing state so late messages cannot dereference it.
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
                let owned = unsafe { Box::from_raw(state_ptr) };
                let _ = unsafe { DestroyIcon(owned.icon) };
                let _ = unsafe { UnregisterClassW(TRAY_CLASS_NAME, Some(hinstance.into())) };
            })
            .map_err(|err| format!("failed to spawn system tray thread: {err}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(hwnd_raw)) => Ok(TrayHandle {
                hwnd: AtomicIsize::new(hwnd_raw),
                thread: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err("timed out waiting for Windows system tray initialization".to_owned())
            }
        }
    }
}

#[cfg(not(windows))]
mod win32_impl {
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    use crate::session::HubState;

    /// No-op RAII tray handle placeholder on non-Windows targets.
    pub struct TrayHandle;

    impl TrayHandle {
        pub fn shutdown(&mut self) {}
    }

    pub fn autostart_command_value() -> Result<Option<String>, String> {
        Ok(None)
    }

    pub fn is_autostart_enabled() -> Result<bool, String> {
        Ok(false)
    }

    pub fn set_autostart_enabled(_enabled: bool) -> Result<bool, String> {
        Err("Windows login auto-start is only supported on Windows".to_owned())
    }

    pub fn spawn_system_tray(
        _hub: Arc<HubState>,
        _cancel: CancellationToken,
        _tokio_handle: tokio::runtime::Handle,
    ) -> Result<TrayHandle, String> {
        Err("Windows system tray is only supported on Windows".to_owned())
    }
}

pub use win32_impl::{
    TrayHandle, autostart_command_value, is_autostart_enabled, set_autostart_enabled,
    spawn_system_tray,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn autostart_args_detect_unified_platen_vs_standalone_hub() {
        assert_eq!(
            default_autostart_args_for_exe_name("platen.exe", true),
            vec![
                "hub",
                "--standalone-preset",
                "--tray",
                "--wss-bind",
                "0.0.0.0:4171"
            ]
        );
        assert_eq!(
            default_autostart_args_for_exe_name("PLATEN.EXE", false),
            vec!["hub", "--standalone-preset", "--wss-bind", "0.0.0.0:4171"]
        );
        assert_eq!(
            default_autostart_args_for_exe_name("platen", true),
            vec![
                "hub",
                "--standalone-preset",
                "--tray",
                "--wss-bind",
                "0.0.0.0:4171"
            ]
        );
        assert_eq!(
            default_autostart_args_for_exe_name("platen-hub.exe", true),
            vec!["--standalone-preset", "--tray"]
        );
        assert_eq!(
            default_autostart_args_for_exe_name("platen-hub", false),
            vec!["--standalone-preset"]
        );
    }

    #[test]
    fn autostart_command_quotes_spaces_and_special_args_safely() {
        let exe =
            PathBuf::from(r"C:\Users\Jane Doe\AppData\Local\Programs\OpenPlaten\platen-hub.exe");
        let cmd = format_autostart_command(
            &exe,
            &default_autostart_args_for_exe_name("platen-hub.exe", true),
        )
        .expect("format autostart cmd");
        assert_eq!(
            cmd,
            r#""C:\Users\Jane Doe\AppData\Local\Programs\OpenPlaten\platen-hub.exe" --standalone-preset --tray"#
        );

        let cmd_with_space_arg = format_autostart_command(
            &exe,
            &["--data-dir", r"C:\My Data\OpenPlaten\", "--note", r#"a"b"#],
        )
        .expect("format spaced args");
        assert_eq!(
            cmd_with_space_arg,
            r#""C:\Users\Jane Doe\AppData\Local\Programs\OpenPlaten\platen-hub.exe" --data-dir "C:\My Data\OpenPlaten\\" --note "a\"b""#
        );

        assert!(format_autostart_command(Path::new(r#"C:\bad"path.exe"#), &[]).is_err());
        assert!(format_autostart_command(Path::new("C:\\bad\0.exe"), &[]).is_err());
        assert!(format_autostart_command(&exe, &["--bad\nflag"]).is_err());
    }

    #[test]
    fn tray_tooltip_handles_pluralization_and_length_cap() {
        assert_eq!(
            format_tray_tooltip(0),
            "OpenPlaten Hub — Ready (no decks connected)"
        );
        assert_eq!(format_tray_tooltip(1), "OpenPlaten Hub — 1 deck connected");
        assert_eq!(format_tray_tooltip(3), "OpenPlaten Hub — 3 decks connected");
        assert!(format_tray_tooltip(usize::MAX).chars().count() <= 127);
    }
}
