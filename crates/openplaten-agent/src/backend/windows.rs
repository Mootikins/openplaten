//! Native Windows interactive user-session OS backend (`docs/ARCHITECTURE.md` §8.1).
//!
//! Uses Win32 APIs directly via the `windows` crate:
//! - `SendInput` with `KEYEVENTF_SCANCODE` (+ `KEYEVENTF_EXTENDEDKEY`) for game-compatible
//!   physical key injection and `VK_MEDIA_*` / `VK_VOLUME_*` for media keys.
//! - `SendInput` with `KEYEVENTF_UNICODE` for arbitrary text injection (when explicitly enabled).
//! - WASAPI `IMMDeviceEnumerator` + `IAudioEndpointVolume` for deterministic master volume control.
//! - `GetLastInputInfo` + wrapping 32-bit `GetTickCount()` subtraction for KVM follow-focus idle ms.
//! - `GetForegroundWindow` + `PROCESS_QUERY_LIMITED_INFORMATION` + `QueryFullProcessImageNameW`
//!   for foreground window/process metadata.
//! - `OpenInputDesktop` + `GetUserObjectInformationW(UOI_NAME)` for fail-closed lock-screen detection.
//! - `sysinfo` CPU/RAM/uptime collector.
//!
//! # Windows Platform Caveats
//! - Must run inside the **interactive user session** (never Session 0 service).
//! - **UIPI (User Interface Privilege Isolation):** An unelevated Agent cannot inject keystrokes
//!   into an elevated (Administrator) foreground window or a UAC secure desktop; `SendInput` may
//!   return `0` or be silently filtered by Windows.
//! - **`LASTINPUTINFO.dwTime` wraparound:** Uses a 32-bit millisecond tick counter that wraps
//!   every ~49.7 days; elapsed idle time uses `GetTickCount().wrapping_sub(dwTime)`.
//! - **Per-app volume (`VolumeTarget::App`) and non-toggle `MediaCmd::Play`/`Pause`** require
//!   WASAPI `IAudioSessionManager2` and `WinRT` SMTC respectively and currently return
//!   [`AgentError::Unsupported`] rather than silently faking behavior.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::size_of;
use std::path::Path;
use std::process::Command;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    LASTINPUTINFO, MAPVK_VK_TO_VSC_EX, MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::{PWSTR, Ref};
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

use crate::actions::{
    ForegroundAppInfo, HostStats, KeyCode, LogicalKey, MAX_NOW_PLAYING_THUMBNAIL_BYTES,
    MAX_VOLUME_LEVEL, MediaCmd, NowPlayingInfo, PhysicalKey, TargetOs, VolumeState, VolumeTarget,
    WindowsScancode,
};
use crate::backend::{OsBackend, SysinfoCollector};
use crate::capabilities::{AgentError, ApprovedApp, Capability, CapabilityMap, CapabilityState};

/// Marker value placed in `KEYBDINPUT::dwExtraInfo` so diagnostic hooks can identify
/// events injected by `openplaten-agent`.
const OPENPLATEN_AGENT_EXTRA_INFO: usize = 0x4F50_4C31; // "OPL1"

/// Maximum UTF-16 code units read for a foreground window title.
const MAX_WINDOW_TITLE_UTF16: usize = 512;

/// Maximum UTF-16 code units read for a process executable path.
const MAX_PROCESS_PATH_UTF16: usize = 1024;

/// Maximum `INPUT` events sent in a single `SendInput` batch while typing text.
const TYPE_TEXT_BATCH_INPUTS: usize = 64;

/// Shared overall wait budget across all `WinRT` SMTC async operations in a single poll so
/// slow album artwork never exceeds the Hub's 2 s deadline or loses track title/artist.
const SMTC_TOTAL_TIMEOUT: Duration = Duration::from_millis(1200);

/// Number of Windows 100-nanosecond ticks per millisecond.
const TICKS_PER_MS: i64 = 10_000;

/// Native Windows interactive user-session backend.
#[derive(Debug)]
pub struct WindowsBackend {
    sysinfo: SysinfoCollector,
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsBackend {
    /// Creates a new Windows backend with an initialized `sysinfo` telemetry collector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sysinfo: SysinfoCollector::new(),
        }
    }
}

/// RAII guard for a Win32 `HANDLE` closed with `CloseHandle`.
struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle was returned by OpenProcess and is owned exclusively by this guard.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII guard for a Win32 `HDESK` closed with `CloseDesktop`.
struct DesktopGuard(HDESK);

impl Drop for DesktopGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: Desktop handle was returned by OpenInputDesktop and is owned exclusively here.
            let _ = unsafe { CloseDesktop(self.0) };
        }
    }
}

/// Keep one lightweight background thread anchored in COM MTA for the process lifetime so
/// periodic 250ms WASAPI/SMTC polls never tear down and recreate the process-wide MTA apartment.
fn ensure_process_mta_alive() {
    static MTA_ANCHOR: OnceLock<()> = OnceLock::new();
    MTA_ANCHOR.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let spawned = thread::Builder::new()
            .name("openplaten-agent-mta-anchor".to_owned())
            .spawn(move || {
                // SAFETY: Dedicated background anchor thread initialized strictly in COM MTA
                // and parked for process lifetime; never touches UI or STA resources.
                let _hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let _ = tx.send(());
                loop {
                    thread::park();
                }
            });
        if spawned.is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    });
}

/// RAII guard for COM MTA initialization on a blocking worker thread.
///
/// Explicitly `!Send` and `!Sync` because Win32 COM apartments are thread-affine.
struct ComGuard {
    should_uninit: bool,
    _not_send: PhantomData<*const ()>,
}

enum MtaInitOutcome {
    Ready(ComGuard),
    CallerIsSta,
}

impl ComGuard {
    fn try_init_mta() -> Result<MtaInitOutcome, AgentError> {
        ensure_process_mta_alive();
        // SAFETY: Initializes COM MTA on the current blocking thread; balanced by Drop when
        // CoInitializeEx returns S_OK or S_FALSE. Because `ensure_process_mta_alive()` holds
        // a persistent MTA reference, dropping this guard never tears down the process MTA.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(MtaInitOutcome::Ready(Self {
                should_uninit: true,
                _not_send: PhantomData,
            }))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(MtaInitOutcome::CallerIsSta)
        } else {
            Err(AgentError::Platform(format!(
                "CoInitializeEx failed: {hr:?}"
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balanced with a successful CoInitializeEx call on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Executes `f` strictly inside a COM MTA thread.
///
/// If the caller thread is already initialized as STA (`RPC_E_CHANGED_MODE`), offloads `f` onto
/// a short-lived scoped MTA thread so blocking WASAPI/WinRT calls never deadlock an STA pump.
fn run_in_mta<F, R>(f: F) -> Result<R, AgentError>
where
    F: FnOnce() -> Result<R, AgentError> + Send,
    R: Send,
{
    match ComGuard::try_init_mta()? {
        MtaInitOutcome::Ready(_guard) => f(),
        MtaInitOutcome::CallerIsSta => thread::scope(|scope| {
            let handle = scope.spawn(move || match ComGuard::try_init_mta()? {
                MtaInitOutcome::Ready(_guard) => f(),
                MtaInitOutcome::CallerIsSta => Err(AgentError::Platform(
                    "fresh MTA worker unexpectedly reported RPC_E_CHANGED_MODE".to_owned(),
                )),
            });
            handle
                .join()
                .map_err(|_| AgentError::Platform("MTA worker thread panicked".to_owned()))?
        }),
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), AgentError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let expected = u32::try_from(inputs.len())
        .map_err(|_| AgentError::Platform("SendInput batch exceeds u32 length".to_owned()))?;
    let cb_size = i32::try_from(size_of::<INPUT>())
        .map_err(|_| AgentError::Platform("INPUT struct size exceeds i32".to_owned()))?;
    // SAFETY: `inputs` is a valid contiguous slice of initialized `INPUT` structs and
    // `cb_size` matches Win32 `sizeof(INPUT)`.
    let sent = unsafe { SendInput(inputs, cb_size) };
    if sent != expected {
        // SAFETY: `GetLastError` reads thread-local Win32 error state.
        let err = unsafe { GetLastError() };
        return Err(AgentError::Platform(format!(
            "SendInput sent {sent}/{expected} events (GetLastError={err:?}; UIPI or secure desktop may have blocked input)"
        )));
    }
    Ok(())
}

fn make_scancode_input(scancode: WindowsScancode, is_up: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if scancode.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if is_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scancode.scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OPENPLATEN_AGENT_EXTRA_INFO,
            },
        },
    }
}

fn make_vk_input(vk: u16, extended: bool, is_up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if is_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OPENPLATEN_AGENT_EXTRA_INFO,
            },
        },
    }
}

fn make_unicode_input(utf16_unit: u16, is_up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if is_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: utf16_unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OPENPLATEN_AGENT_EXTRA_INFO,
            },
        },
    }
}

fn send_physical_key(key: PhysicalKey, is_up: bool) -> Result<(), AgentError> {
    if let Some(vk) = key.to_windows_media_vk() {
        let input = make_vk_input(vk, true, is_up);
        return send_inputs(&[input]);
    }
    let scancode = key
        .to_windows_scancode()
        .ok_or_else(|| AgentError::Unsupported {
            capability: Capability::ArbitraryKeyboard,
            reason: format!("physical key `{key:?}` has no Windows scancode mapping"),
        })?;
    let input = make_scancode_input(scancode, is_up);
    send_inputs(&[input])
}

/// Resolves a single-code-unit BMP character without implicit Shift/AltGr modifiers to a
/// hardware Set 1 scancode using the foreground window's active keyboard layout.
fn resolve_foreground_char_scancode(ch: char) -> Option<WindowsScancode> {
    let mut utf16 = [0u16; 2];
    let encoded = ch.encode_utf16(&mut utf16);
    if encoded.len() != 1 {
        return None;
    }

    let code_unit = encoded[0];
    // SAFETY: `GetForegroundWindow`, `GetWindowThreadProcessId`, `GetKeyboardLayout`,
    // `VkKeyScanExW`, and `MapVirtualKeyExW` are pure Win32 layout queries.
    let fg_hwnd = unsafe { GetForegroundWindow() };
    let fg_thread_id = if fg_hwnd.0.is_null() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(fg_hwnd, None) }
    };
    let layout = unsafe { GetKeyboardLayout(fg_thread_id) };
    let vk_and_shift = unsafe { VkKeyScanExW(code_unit, layout) };
    if vk_and_shift == -1 {
        return None;
    }

    let vk_word = vk_and_shift as u16;
    let shift_state = (vk_word >> 8) & 0x00FF;
    if shift_state != 0 {
        return None;
    }

    let vk = u32::from(vk_word & 0x00FF);
    let mapped = unsafe { MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC_EX, Some(layout)) };
    if mapped == 0 {
        return None;
    }

    let scan = (mapped & 0x00FF) as u16;
    let prefix = (mapped >> 8) & 0x00FF;
    // Only `0xE0` maps to `KEYEVENTF_EXTENDEDKEY` (`0xE1` is Pause's 3-byte sequence).
    let extended = prefix == 0xE0;
    Some(WindowsScancode { scan, extended })
}

fn send_logical_char(ch: char, is_up: bool) -> Result<(), AgentError> {
    if let Some(scancode) = resolve_foreground_char_scancode(ch) {
        let input = make_scancode_input(scancode, is_up);
        return send_inputs(&[input]);
    }

    // Fallback for shifted/AltGr layout chars and non-layout Unicode (including surrogate pairs).
    let mut utf16 = [0u16; 2];
    let encoded = ch.encode_utf16(&mut utf16);
    let inputs: Vec<INPUT> = encoded
        .iter()
        .map(|&unit| make_unicode_input(unit, is_up))
        .collect();
    send_inputs(&inputs)
}

fn send_key_event(key: KeyCode, is_up: bool) -> Result<(), AgentError> {
    match key {
        KeyCode::Physical(pk) => send_physical_key(pk, is_up),
        KeyCode::Logical(LogicalKey::Named(named)) => {
            send_physical_key(named.to_physical_key(), is_up)
        }
        KeyCode::Logical(LogicalKey::Char(ch)) => send_logical_char(ch, is_up),
    }
}

fn with_master_endpoint<F, R>(f: F) -> Result<R, AgentError>
where
    F: FnOnce(&IAudioEndpointVolume) -> Result<R, AgentError> + Send,
    R: Send,
{
    run_in_mta(move || {
        // SAFETY: COM MTA is initialized on this thread via `run_in_mta`; all COM interface
        // pointers returned by `windows` are reference-counted smart pointers released on drop.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|err| {
                AgentError::Platform(format!(
                    "CoCreateInstance(MMDeviceEnumerator) failed: {err}"
                ))
            })?;
        let device =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|err| {
                AgentError::Platform(format!("GetDefaultAudioEndpoint failed: {err}"))
            })?;
        let endpoint: IAudioEndpointVolume =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| {
                AgentError::Platform(format!("Activate(IAudioEndpointVolume) failed: {err}"))
            })?;
        f(&endpoint)
    })
}

fn scalar_to_level(scalar: f32) -> u16 {
    if !scalar.is_finite() {
        return 0;
    }
    let clamped = scalar.clamp(0.0, 1.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rounded = (clamped * f32::from(MAX_VOLUME_LEVEL)).round() as u16;
    rounded.min(MAX_VOLUME_LEVEL)
}

fn read_desktop_locked() -> bool {
    // SAFETY: `OpenInputDesktop` opens a handle to the desktop currently receiving user input.
    // On a locked workstation or UAC secure desktop ("Winlogon"), non-SYSTEM user processes
    // typically receive ERROR_ACCESS_DENIED; we treat that as locked (fail-closed).
    let hdesk =
        match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
            Ok(handle) => DesktopGuard(handle),
            Err(err) => {
                if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    return true;
                }
                // Also check Win32 last error; fail-closed if we cannot open the input desktop.
                let last = unsafe { GetLastError() };
                if last == ERROR_ACCESS_DENIED {
                    return true;
                }
                tracing::warn!(
                    error = %err,
                    last_error = ?last,
                    "OpenInputDesktop failed; treating desktop as locked (fail-closed)"
                );
                return true;
            }
        };

    let mut name_buf = [0u16; 128];
    let mut needed_bytes = 0u32;
    let buf_bytes = (name_buf.len() * size_of::<u16>()) as u32;
    // SAFETY: `hdesk.0` is a valid open desktop handle and `name_buf` is writable for `buf_bytes`.
    let res = unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0.0),
            UOI_NAME,
            Some(name_buf.as_mut_ptr().cast::<c_void>()),
            buf_bytes,
            Some(&raw mut needed_bytes),
        )
    };
    if let Err(err) = res {
        tracing::warn!(
            error = %err,
            "GetUserObjectInformationW(UOI_NAME) failed; treating desktop as locked (fail-closed)"
        );
        return true;
    }

    let nul_pos = name_buf
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name_buf.len());
    let desktop_name = String::from_utf16_lossy(&name_buf[..nul_pos]);
    !desktop_name.eq_ignore_ascii_case("Default")
}

fn read_idle_ms() -> Result<u64, AgentError> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info.cbSize` is initialized to `size_of::<LASTINPUTINFO>()` as required by Win32.
    let ok = unsafe { GetLastInputInfo(&raw mut info) };
    if !ok.as_bool() {
        let err = unsafe { GetLastError() };
        return Err(AgentError::Platform(format!(
            "GetLastInputInfo failed: {err:?}"
        )));
    }
    // SAFETY: `GetTickCount` returns the 32-bit wraparound tick counter matching `info.dwTime`.
    let now_tick = unsafe { GetTickCount() };
    let elapsed_ms = now_tick.wrapping_sub(info.dwTime);
    Ok(u64::from(elapsed_ms))
}

fn read_window_title(hwnd: HWND) -> Option<String> {
    // SAFETY: `hwnd` is a valid HWND obtained from `GetForegroundWindow`.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let capped = (len as usize).min(MAX_WINDOW_TITLE_UTF16);
    let mut buf = vec![0u16; capped + 1];
    // SAFETY: `buf` has space for `capped + 1` UTF-16 code units including NUL terminator.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return None;
    }
    let slice = &buf[..(copied as usize).min(buf.len())];
    let title = String::from_utf16_lossy(slice);
    if title.is_empty() { None } else { Some(title) }
}

fn read_process_image_path(pid: u32) -> Option<String> {
    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` requests minimal read-only
    // process metadata and is immediately wrapped in `HandleGuard`.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let guard = HandleGuard(handle);

    let mut buf = vec![0u16; MAX_PROCESS_PATH_UTF16];
    let mut len = buf.len() as u32;
    // SAFETY: `guard.0` is a valid process handle and `buf` is writable for `len` UTF-16 units.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            guard.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    };
    if ok.is_err() || len == 0 {
        return None;
    }
    let slice = &buf[..(len as usize).min(buf.len())];
    Some(String::from_utf16_lossy(slice))
}

fn read_foreground_app() -> Option<ForegroundAppInfo> {
    // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }

    let mut pid = 0u32;
    // SAFETY: `pid` is a valid writable `u32` out-parameter.
    let _thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == 0 {
        return None;
    }

    let window_title = read_window_title(hwnd);
    let executable_path = read_process_image_path(pid);
    let process_name = executable_path
        .as_deref()
        .and_then(|path| Path::new(path).file_name())
        .map_or_else(
            || format!("pid:{pid}"),
            |name| name.to_string_lossy().into_owned(),
        );

    Some(ForegroundAppInfo {
        process_name,
        executable_path,
        window_title,
        pid,
    })
}

/// Bounded wait for a `WinRT` `IAsyncOperation<T>` using `SetCompleted` + `Condvar::wait_timeout`.
///
/// Cancels the operation on timeout so a wedged media broker or unresponsive app can never leak
/// blocking threads or stall `openplaten-agent`.
fn await_winrt_op<T>(op: &IAsyncOperation<T>, timeout: Duration) -> Result<T, AgentError>
where
    T: windows::core::RuntimeType + 'static,
{
    let state = Arc::new((Mutex::new(None::<AsyncStatus>), Condvar::new()));
    let state_cb = Arc::clone(&state);
    let handler = AsyncOperationCompletedHandler::<T>::new(
        move |_sender: Ref<'_, IAsyncOperation<T>>, status: AsyncStatus| {
            if let Ok(mut guard) = state_cb.0.lock() {
                *guard = Some(status);
                state_cb.1.notify_one();
            }
            Ok(())
        },
    );
    op.SetCompleted(&handler).map_err(|err| {
        AgentError::Platform(format!("WinRT IAsyncOperation::SetCompleted failed: {err}"))
    })?;

    let deadline = Instant::now() + timeout;
    let status = {
        let mut guard = state
            .0
            .lock()
            .map_err(|_| AgentError::Platform("WinRT wait mutex poisoned".to_owned()))?;
        loop {
            if let Some(st) = *guard {
                break Some(st);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break None;
            }
            let (next_guard, wait_res) = state
                .1
                .wait_timeout(guard, remaining)
                .map_err(|_| AgentError::Platform("WinRT wait mutex poisoned".to_owned()))?;
            guard = next_guard;
            if wait_res.timed_out() && guard.is_none() {
                break None;
            }
        }
    };

    match status {
        Some(AsyncStatus::Completed) => op.GetResults().map_err(|err| {
            AgentError::Platform(format!("WinRT IAsyncOperation::GetResults failed: {err}"))
        }),
        Some(other) => Err(AgentError::Platform(format!(
            "WinRT IAsyncOperation finished with status {other:?}"
        ))),
        None => {
            let _ = op.Cancel();
            Err(AgentError::Timeout {
                operation: "winrt_smtc".to_owned(),
            })
        }
    }
}

fn remaining_smtc_budget(deadline: std::time::Instant) -> Option<Duration> {
    let rem = deadline.saturating_duration_since(std::time::Instant::now());
    if rem.is_zero() { None } else { Some(rem) }
}

fn read_smtc_thumbnail(
    thumb_ref: &IRandomAccessStreamReference,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    let stream_op = thumb_ref.OpenReadAsync().ok()?;
    let stream = await_winrt_op(&stream_op, remaining_smtc_budget(deadline)?).ok()?;
    let size_u64 = stream.Size().ok()?;
    if size_u64 == 0 || size_u64 > MAX_NOW_PLAYING_THUMBNAIL_BYTES as u64 {
        return None;
    }
    let size_u32 = u32::try_from(size_u64).ok()?;
    let size_usize = usize::try_from(size_u32).ok()?;
    let reader = DataReader::CreateDataReader(&stream).ok()?;

    let mut buf = Vec::with_capacity(size_usize);
    let mut remaining = size_u32;
    while remaining > 0 {
        let load_op = reader.LoadAsync(remaining).ok()?;
        let loaded = await_winrt_op(&load_op, remaining_smtc_budget(deadline)?).ok()?;
        if loaded == 0 {
            return None;
        }
        let chunk_len = usize::try_from(loaded.min(remaining)).ok()?;
        if chunk_len == 0 || buf.len().saturating_add(chunk_len) > size_usize {
            return None;
        }
        let start = buf.len();
        buf.resize(start + chunk_len, 0);
        reader.ReadBytes(&mut buf[start..]).ok()?;
        remaining = remaining.saturating_sub(loaded.min(remaining));
    }
    if buf.len() == size_usize {
        Some(buf)
    } else {
        None
    }
}

/// Returns the current UTC system time in 100-nanosecond ticks since 1601-01-01, matching
/// `WinRT` `Windows.Foundation.DateTime::UniversalTime`.
fn current_system_filetime_100ns() -> i64 {
    // SAFETY: `GetSystemTimeAsFileTime` is a pure Win32 system clock read with no preconditions.
    let ft = unsafe { GetSystemTimeAsFileTime() };
    (i64::from(ft.dwHighDateTime) << 32) | i64::from(ft.dwLowDateTime)
}

/// Computes `(position_ms, duration_ms)` from `WinRT` SMTC timeline properties (100ns ticks).
///
/// Windows media apps only update `Position` on play/pause/seek/track-change, so while playing we
/// extrapolate forward from `last_updated_100ns` using `now_filetime_100ns` and clamp within
/// `[0, duration]`.
fn compute_smtc_timeline_ms(
    start_100ns: i64,
    end_100ns: i64,
    pos_100ns: i64,
    last_updated_100ns: i64,
    now_filetime_100ns: i64,
    is_playing: bool,
) -> (Option<u64>, Option<u64>) {
    let duration_100ns = end_100ns.saturating_sub(start_100ns);
    if duration_100ns <= 0 {
        return (None, None);
    }

    let mut live_pos_100ns = pos_100ns;
    if is_playing && last_updated_100ns > 0 && now_filetime_100ns > last_updated_100ns {
        let elapsed = now_filetime_100ns.saturating_sub(last_updated_100ns);
        live_pos_100ns = live_pos_100ns.saturating_add(elapsed);
    }

    let rel_100ns = live_pos_100ns
        .saturating_sub(start_100ns)
        .clamp(0, duration_100ns);

    let Ok(dur_ms) = u64::try_from(duration_100ns / TICKS_PER_MS) else {
        return (None, None);
    };
    if dur_ms == 0 {
        return (None, None);
    }
    let Ok(rel_ms) = u64::try_from(rel_100ns / TICKS_PER_MS) else {
        return (None, None);
    };
    (Some(rel_ms), Some(dur_ms))
}

fn read_now_playing_smtc() -> Result<Option<NowPlayingInfo>, AgentError> {
    run_in_mta(|| {
        // Share one overall budget across all WinRT SMTC steps so slow artwork
        // never blows the Hub's 2 s deadline or loses track title/artist.
        let deadline = std::time::Instant::now() + SMTC_TOTAL_TIMEOUT;
        let Ok(manager_op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        else {
            return Ok(None);
        };
        let Some(budget) = remaining_smtc_budget(deadline) else {
            return Ok(None);
        };
        let Ok(manager) = await_winrt_op(&manager_op, budget) else {
            return Ok(None);
        };
        let Ok(session) = manager.GetCurrentSession() else {
            return Ok(None);
        };

        let is_playing = session
            .GetPlaybackInfo()
            .and_then(|info| info.PlaybackStatus())
            .is_ok_and(|status| {
                status == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
            });

        let Ok(props_op) = session.TryGetMediaPropertiesAsync() else {
            return Ok(None);
        };
        let Some(budget) = remaining_smtc_budget(deadline) else {
            return Ok(None);
        };
        let Ok(props) = await_winrt_op(&props_op, budget) else {
            return Ok(None);
        };

        let title = props.Title().map_or_default(|s| s.to_string_lossy());
        let artist = props.Artist().map_or_default(|s| s.to_string_lossy());
        let album = props.AlbumTitle().map_or_default(|s| s.to_string_lossy());

        if title.trim().is_empty()
            && artist.trim().is_empty()
            && album.trim().is_empty()
            && !is_playing
        {
            return Ok(None);
        }

        let thumbnail_bytes = props
            .Thumbnail()
            .ok()
            .and_then(|thumb_ref| read_smtc_thumbnail(&thumb_ref, deadline));

        let (position_ms, duration_ms) = session
            .GetTimelineProperties()
            .ok()
            .and_then(|timeline| {
                let start = timeline.StartTime().ok()?.Duration;
                let end = timeline.EndTime().ok()?.Duration;
                let pos = timeline.Position().ok()?.Duration;
                let last_updated = timeline.LastUpdatedTime().map_or(0, |dt| dt.UniversalTime);
                let now_ft = current_system_filetime_100ns();
                Some(compute_smtc_timeline_ms(
                    start,
                    end,
                    pos,
                    last_updated,
                    now_ft,
                    is_playing,
                ))
            })
            .unwrap_or((None, None));

        Ok(Some(NowPlayingInfo {
            title,
            artist,
            album,
            is_playing,
            thumbnail_bytes,
            position_ms,
            duration_ms,
        }))
    })
}

impl OsBackend for WindowsBackend {
    fn target_os(&self) -> TargetOs {
        TargetOs::Windows
    }

    fn capabilities(&self) -> CapabilityMap {
        Capability::ALL
            .into_iter()
            .map(|cap| (cap, CapabilityState::Available))
            .collect()
    }

    fn is_desktop_locked(&self) -> Result<bool, AgentError> {
        Ok(read_desktop_locked())
    }

    fn resolve_key_for_hold(&self, key: &KeyCode) -> KeyCode {
        if let KeyCode::Logical(LogicalKey::Char(ch)) = key
            && let Some(sc) = resolve_foreground_char_scancode(*ch)
        {
            return KeyCode::Physical(PhysicalKey::RawScancode {
                code: sc.scan,
                extended: sc.extended,
            });
        }
        key.canonicalize()
    }

    fn key_down(&self, key: &KeyCode) -> Result<(), AgentError> {
        send_key_event(*key, false)
    }

    fn key_up(&self, key: &KeyCode) -> Result<(), AgentError> {
        send_key_event(*key, true)
    }

    fn type_text(&self, text: &str) -> Result<(), AgentError> {
        let mut batch: Vec<INPUT> = Vec::with_capacity(TYPE_TEXT_BATCH_INPUTS);
        let enter_scancode = WindowsScancode::standard(0x1C);
        let mut chars = text.chars().peekable();

        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                batch.push(make_scancode_input(enter_scancode, false));
                batch.push(make_scancode_input(enter_scancode, true));
            } else if ch == '\n' {
                batch.push(make_scancode_input(enter_scancode, false));
                batch.push(make_scancode_input(enter_scancode, true));
            } else {
                let mut utf16 = [0u16; 2];
                for &mut unit in ch.encode_utf16(&mut utf16) {
                    batch.push(make_unicode_input(unit, false));
                    batch.push(make_unicode_input(unit, true));
                }
            }

            if batch.len() >= TYPE_TEXT_BATCH_INPUTS {
                send_inputs(&batch)?;
                batch.clear();
            }
        }

        if !batch.is_empty() {
            send_inputs(&batch)?;
        }
        Ok(())
    }

    fn media_command(&self, cmd: MediaCmd) -> Result<(), AgentError> {
        let key = match cmd {
            MediaCmd::PlayPause => PhysicalKey::MediaPlayPause,
            MediaCmd::Stop => PhysicalKey::MediaStop,
            MediaCmd::Next => PhysicalKey::MediaNextTrack,
            MediaCmd::Previous => PhysicalKey::MediaPrevTrack,
            MediaCmd::MuteToggle => PhysicalKey::AudioVolumeMute,
            MediaCmd::Play | MediaCmd::Pause => {
                return Err(AgentError::Unsupported {
                    capability: Capability::MediaControl,
                    reason: format!(
                        "explicit non-toggle `{cmd:?}` requires WinRT SMTC (use `play_pause` for VK media keys)"
                    ),
                });
            }
        };
        let vk = key
            .to_windows_media_vk()
            .ok_or_else(|| AgentError::Platform("missing Windows media VK".to_owned()))?;
        let down = make_vk_input(vk, true, false);
        let up = make_vk_input(vk, true, true);
        send_inputs(&[down, up])
    }

    fn volume_set(
        &self,
        target: &VolumeTarget,
        level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        match target {
            VolumeTarget::Master => {
                let clamped = level_0_to_1000.min(MAX_VOLUME_LEVEL);
                let scalar = f32::from(clamped) / f32::from(MAX_VOLUME_LEVEL);
                with_master_endpoint(|endpoint| {
                    // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer.
                    unsafe { endpoint.SetMasterVolumeLevelScalar(scalar, ptr::null()) }.map_err(
                        |err| {
                            AgentError::Platform(format!(
                                "SetMasterVolumeLevelScalar failed: {err}"
                            ))
                        },
                    )?;
                    let actual = unsafe { endpoint.GetMasterVolumeLevelScalar() }
                        .ok()
                        .map(scalar_to_level);
                    let muted = unsafe { endpoint.GetMute() }
                        .ok()
                        .map(windows::core::BOOL::as_bool);
                    Ok(VolumeState {
                        level_0_to_1000: actual.or(Some(clamped)),
                        muted,
                    })
                })
            }
            VolumeTarget::App(app) => Err(AgentError::Unsupported {
                capability: Capability::VolumeControl,
                reason: format!(
                    "per-app WASAPI volume control for `{app}` is not yet implemented in Phase 1B"
                ),
            }),
        }
    }

    fn volume_step(&self, target: &VolumeTarget, delta: i16) -> Result<VolumeState, AgentError> {
        match target {
            VolumeTarget::Master => with_master_endpoint(|endpoint| {
                // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer.
                let current_scalar =
                    unsafe { endpoint.GetMasterVolumeLevelScalar() }.map_err(|err| {
                        AgentError::Platform(format!("GetMasterVolumeLevelScalar failed: {err}"))
                    })?;
                if !current_scalar.is_finite() {
                    return Err(AgentError::Platform(
                        "GetMasterVolumeLevelScalar returned non-finite value".to_owned(),
                    ));
                }
                let current_level = i32::from(scalar_to_level(current_scalar));
                let next_level =
                    (current_level + i32::from(delta)).clamp(0, i32::from(MAX_VOLUME_LEVEL)) as u16;
                let next_scalar = f32::from(next_level) / f32::from(MAX_VOLUME_LEVEL);
                unsafe { endpoint.SetMasterVolumeLevelScalar(next_scalar, ptr::null()) }.map_err(
                    |err| AgentError::Platform(format!("SetMasterVolumeLevelScalar failed: {err}")),
                )?;
                let actual = unsafe { endpoint.GetMasterVolumeLevelScalar() }
                    .ok()
                    .map(scalar_to_level);
                let muted = unsafe { endpoint.GetMute() }
                    .ok()
                    .map(windows::core::BOOL::as_bool);
                Ok(VolumeState {
                    level_0_to_1000: actual.or(Some(next_level)),
                    muted,
                })
            }),
            VolumeTarget::App(app) => Err(AgentError::Unsupported {
                capability: Capability::VolumeControl,
                reason: format!(
                    "per-app WASAPI volume step for `{app}` is not yet implemented in Phase 1B"
                ),
            }),
        }
    }

    fn get_master_volume(&self) -> Result<(f32, bool), AgentError> {
        with_master_endpoint(|endpoint| {
            // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer initialized on
            // this blocking thread via `ComGuard`.
            let scalar = unsafe { endpoint.GetMasterVolumeLevelScalar() }.map_err(|err| {
                AgentError::Platform(format!("GetMasterVolumeLevelScalar failed: {err}"))
            })?;
            if !scalar.is_finite() {
                return Err(AgentError::Platform(
                    "GetMasterVolumeLevelScalar returned non-finite value".to_owned(),
                ));
            }
            let muted = unsafe { endpoint.GetMute() }
                .map_err(|err| AgentError::Platform(format!("GetMute failed: {err}")))?
                .as_bool();
            Ok((scalar.clamp(0.0, 1.0), muted))
        })
    }

    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError> {
        read_now_playing_smtc()
    }

    fn launch_app(&self, app: &ApprovedApp) -> Result<(), AgentError> {
        let mut cmd = Command::new(&app.executable);
        cmd.args(&app.args);
        if let Some(dir) = &app.working_dir {
            cmd.current_dir(dir);
        }
        cmd.spawn().map_err(|err| {
            AgentError::Platform(format!(
                "failed to launch approved app `{}` ({}): {err}",
                app.id,
                app.executable.display()
            ))
        })?;
        Ok(())
    }

    fn run_process(&self, executable: &str, args: &[String]) -> Result<(), AgentError> {
        Command::new(executable).args(args).spawn().map_err(|err| {
            AgentError::Platform(format!("failed to spawn process `{executable}`: {err}"))
        })?;
        Ok(())
    }

    fn run_shell(&self, command: &str) -> Result<(), AgentError> {
        let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        Command::new(shell)
            .args(["/C", command])
            .spawn()
            .map_err(|err| {
                AgentError::Platform(format!("failed to execute shell command: {err}"))
            })?;
        Ok(())
    }

    fn collect_stats(&self) -> Result<HostStats, AgentError> {
        let locked = read_desktop_locked();
        self.sysinfo.collect(locked)
    }

    fn idle_ms(&self) -> Result<u64, AgentError> {
        read_idle_ms()
    }

    fn foreground_app(&self) -> Result<Option<ForegroundAppInfo>, AgentError> {
        Ok(read_foreground_app())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    const SEC: i64 = 10_000_000;
    const BASE_FILETIME: i64 = 134_000_000_000_000_000;

    #[test]
    fn run_in_mta_offloads_cleanly_when_called_from_sta_thread() {
        let handle = thread::spawn(|| {
            // SAFETY: Dedicated test thread initializes COM STA and balances with CoUninitialize.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            assert!(hr == S_OK || hr == S_FALSE, "expected STA init, got {hr:?}");
            let caller_tid = thread::current().id();
            let ran_tid = run_in_mta(|| Ok(thread::current().id())).expect("STA offload to MTA");
            unsafe { CoUninitialize() };
            assert_ne!(
                caller_tid, ran_tid,
                "STA caller thread must offload MTA work onto a distinct MTA thread"
            );
        });
        handle.join().expect("STA test thread must not panic");
    }

    #[test]
    fn smtc_timeline_playing_extrapolates_position() {
        let (pos, dur) = compute_smtc_timeline_ms(
            0,
            240 * SEC,
            30 * SEC,
            BASE_FILETIME,
            BASE_FILETIME + 12 * SEC + 500 * TICKS_PER_MS,
            true,
        );
        assert_eq!(pos, Some(42_500));
        assert_eq!(dur, Some(240_000));
    }

    #[test]
    fn smtc_timeline_paused_does_not_extrapolate() {
        let (pos, dur) = compute_smtc_timeline_ms(
            0,
            240 * SEC,
            30 * SEC,
            BASE_FILETIME,
            BASE_FILETIME + 60 * SEC,
            false,
        );
        assert_eq!(pos, Some(30_000));
        assert_eq!(dur, Some(240_000));
    }

    #[test]
    fn smtc_timeline_clamps_past_end_time() {
        let (pos, dur) = compute_smtc_timeline_ms(
            0,
            180 * SEC,
            170 * SEC,
            BASE_FILETIME,
            BASE_FILETIME + 45 * SEC,
            true,
        );
        assert_eq!(pos, Some(180_000));
        assert_eq!(dur, Some(180_000));
    }

    #[test]
    fn smtc_timeline_clamps_below_start_time() {
        let (pos, dur) = compute_smtc_timeline_ms(
            10 * SEC,
            130 * SEC,
            4 * SEC,
            BASE_FILETIME,
            BASE_FILETIME,
            false,
        );
        assert_eq!(pos, Some(0));
        assert_eq!(dur, Some(120_000));
    }

    #[test]
    fn smtc_timeline_handles_nonzero_start_time_offset() {
        let (pos, dur) = compute_smtc_timeline_ms(
            100 * SEC,
            300 * SEC,
            125 * SEC,
            BASE_FILETIME,
            BASE_FILETIME + 5 * SEC,
            true,
        );
        assert_eq!(pos, Some(30_000));
        assert_eq!(dur, Some(200_000));
    }

    #[test]
    fn smtc_timeline_returns_none_for_zero_negative_or_sub_ms_duration() {
        assert_eq!(
            compute_smtc_timeline_ms(0, 0, 0, BASE_FILETIME, BASE_FILETIME + SEC, true),
            (None, None)
        );
        assert_eq!(
            compute_smtc_timeline_ms(
                50 * SEC,
                20 * SEC,
                30 * SEC,
                BASE_FILETIME,
                BASE_FILETIME,
                true
            ),
            (None, None)
        );
        assert_eq!(
            compute_smtc_timeline_ms(0, TICKS_PER_MS - 1, 0, BASE_FILETIME, BASE_FILETIME, false),
            (None, None)
        );
    }

    #[test]
    fn smtc_timeline_does_not_extrapolate_when_last_updated_zero_or_negative() {
        let (pos_zero, dur_zero) =
            compute_smtc_timeline_ms(0, 120 * SEC, 15 * SEC, 0, BASE_FILETIME, true);
        assert_eq!(pos_zero, Some(15_000));
        assert_eq!(dur_zero, Some(120_000));

        let (pos_neg, dur_neg) =
            compute_smtc_timeline_ms(0, 120 * SEC, 15 * SEC, -500, BASE_FILETIME, true);
        assert_eq!(pos_neg, Some(15_000));
        assert_eq!(dur_neg, Some(120_000));
    }

    #[test]
    fn smtc_timeline_handles_clock_skew_now_before_last_updated() {
        let (pos, dur) = compute_smtc_timeline_ms(
            0,
            200 * SEC,
            45 * SEC,
            BASE_FILETIME + 10 * SEC,
            BASE_FILETIME,
            true,
        );
        assert_eq!(pos, Some(45_000));
        assert_eq!(dur, Some(200_000));
    }

    #[test]
    fn smtc_timeline_saturates_extreme_tick_values_without_panic() {
        let (pos, dur) = compute_smtc_timeline_ms(0, 60 * SEC, 10 * SEC, 1, i64::MAX, true);
        assert_eq!(pos, Some(60_000));
        assert_eq!(dur, Some(60_000));
    }

    #[test]
    fn current_system_filetime_is_positive() {
        assert!(current_system_filetime_100ns() > 0);
    }
}
