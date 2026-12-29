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
//! - **Per-app volume (`VolumeTarget::App`)** uses WASAPI `IAudioSessionManager2` /
//!   `IAudioSessionEnumerator` / `ISimpleAudioVolume`.
//! - **Default microphone volume/mute (`VolumeTarget::Mic`, `MediaCmd::MicMuteToggle`)** uses
//!   WASAPI `eCapture` `IAudioEndpointVolume`.
//! - **Non-toggle `MediaCmd::Play`/`Pause`** require `WinRT` SMTC transport controls and currently
//!   return [`AgentError::Unsupported`] rather than silently faking behavior.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::Command;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionMediaProperties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, LPARAM, RPC_E_CHANGED_MODE,
    S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AudioSessionStateExpired, DEVICE_STATE_ACTIVE, EDataFlow, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eCapture,
    eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    LASTINPUTINFO, MAPVK_VK_TO_VSC_EX, MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetForegroundWindow, GetWindow, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
    SetForegroundWindow, ShowWindow,
};
use windows::core::{BOOL, IUnknown, Interface as _, PCWSTR, PWSTR, Ref, w};
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

use crate::actions::{
    AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, HostStats, KeyCode, LogicalKey,
    MAX_NOW_PLAYING_THUMBNAIL_BYTES, MAX_VOLUME_LEVEL, MediaCmd, MediaSessionInfo, NowPlayingInfo,
    PhysicalKey, TargetOs, VolumeState, VolumeTarget, WindowsScancode,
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

/// Maximum UTF-8 bytes kept for sanitized foreground app names.
const MAX_FOREGROUND_APP_BYTES: usize = 128;

/// Maximum UTF-8 bytes kept for sanitized foreground window titles.
const MAX_FOREGROUND_TITLE_BYTES: usize = 512;

/// Win32 process creation flag suppressing console flashes.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum `INPUT` events sent in a single `SendInput` batch while typing text.
const TYPE_TEXT_BATCH_INPUTS: usize = 64;

/// Shared overall wait budget across all `WinRT` SMTC async operations in a single poll so
/// slow album artwork never exceeds the Hub's 2 s deadline or loses track title/artist.
const SMTC_TOTAL_TIMEOUT: Duration = Duration::from_millis(1200);

/// Bounded wait budget for a direct per-session `WinRT` SMTC transport command.
const SMTC_CONTROL_TIMEOUT: Duration = Duration::from_millis(600);

/// Per-session metadata budget while enumerating non-selected sessions so a single stalled
/// browser tab can never starve the selected session's metadata or album art.
const SMTC_ENUM_PER_SESSION_TIMEOUT: Duration = Duration::from_millis(150);

/// Defensive cap on enumerated SMTC sessions in a single poll.
const MAX_SMTC_SESSIONS: usize = 16;

/// Maximum byte length of a normalized SMTC `source_id` base before any `#N` disambiguator so
/// full IDs always fit inside `openplaten_protocol::MAX_OVERLAY_ID_LEN` (`64` bytes).
const MAX_SMTC_SOURCE_BASE_BYTES: usize = 56;

/// Number of Windows 100-nanosecond ticks per millisecond.
const TICKS_PER_MS: i64 = 10_000;

/// Native Windows interactive user-session backend.
#[derive(Debug)]
pub struct WindowsBackend {
    sysinfo: SysinfoCollector,
    selected_source_id: Mutex<Option<String>>,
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
            selected_source_id: Mutex::new(None),
        }
    }

    fn selected_source_snapshot(&self) -> Option<String> {
        self.selected_source_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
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

/// RAII guard for a COM `PROPVARIANT` cleared with `PropVariantClear`.
struct PropVariantGuard(PROPVARIANT);

impl Drop for PropVariantGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was populated by COM `IPropertyStore::GetValue`.
        let _ = unsafe { PropVariantClear(&raw mut self.0) };
    }
}

/// RAII guard for a COM heap-allocated wide string freed with `CoTaskMemFree`.
struct CoTaskPwstrGuard(PWSTR);

impl Drop for CoTaskPwstrGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer was returned by a COM API (e.g. `IMMDevice::GetId`).
            unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast::<c_void>())) };
        }
    }
}

fn pwstr_to_string_lossy(pwstr: PWSTR) -> Option<String> {
    if pwstr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `pwstr` is a valid NUL-terminated UTF-16 string.
    let mut len = 0usize;
    unsafe {
        while *pwstr.0.add(len) != 0 {
            len += 1;
            if len >= MAX_PROCESS_PATH_UTF16 {
                break;
            }
        }
        let slice = std::slice::from_raw_parts(pwstr.0, len);
        Some(String::from_utf16_lossy(slice))
    }
}

fn to_wide_null(s: &str) -> Result<Vec<u16>, AgentError> {
    if s.contains('\0') {
        return Err(AgentError::Platform(
            "Windows string argument contains embedded NUL byte".to_owned(),
        ));
    }
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

fn path_to_wide_null(path: &Path) -> Result<Vec<u16>, AgentError> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(AgentError::Platform(
            "Windows path contains embedded NUL unit".to_owned(),
        ));
    }
    let mut out = wide;
    out.push(0);
    Ok(out)
}

/// Normalizes a Windows executable path or process/app query into a lowercase stem
/// (e.g. `"C:\\Apps\\Spotify.EXE"` -> `"spotify"`, `"discord"` -> `"discord"`).
pub(crate) fn normalize_process_match_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    let lower = base.to_lowercase();
    lower
        .strip_suffix(".exe")
        .map_or(lower.as_str(), str::trim)
        .to_owned()
}

/// Returns `true` when `target` (e.g. `"spotify"` or `"Spotify.exe"`) matches `process_name`
/// case-insensitively on the normalized executable stem.
pub(crate) fn audio_app_matches(target: &str, process_name: &str) -> bool {
    let norm_target = normalize_process_match_name(target);
    if norm_target.is_empty() {
        return false;
    }
    norm_target == normalize_process_match_name(process_name)
}

/// Produces a clean display app name from an executable filename, stripping a trailing `.exe`
/// while preserving original letter casing (e.g. `"Code.exe"` -> `"Code"`).
pub(crate) fn display_app_name_from_exe(exe_name: &str) -> String {
    let trimmed = exe_name.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        base[..base.len() - 4].to_owned()
    } else {
        base.to_owned()
    }
}

/// Strips control characters, trims whitespace, and truncates safely on a UTF-8 char boundary.
pub(crate) fn sanitize_window_text(raw: &str, max_bytes: usize) -> Option<String> {
    let mut cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
    }
    let trimmed = cleaned.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Compact summary of the active foreground window suitable for live UI bindings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForegroundWindowSummary {
    pub(crate) app_name: String,
    pub(crate) exe_name: String,
    pub(crate) window_title: Option<String>,
}

pub(crate) fn foreground_window_summary(info: &ForegroundAppInfo) -> ForegroundWindowSummary {
    let exe_name = sanitize_window_text(&info.process_name, MAX_FOREGROUND_APP_BYTES)
        .unwrap_or_else(|| format!("pid:{}", info.pid));
    let app_name = sanitize_window_text(
        &display_app_name_from_exe(&exe_name),
        MAX_FOREGROUND_APP_BYTES,
    )
    .unwrap_or_else(|| exe_name.clone());
    let window_title = info
        .window_title
        .as_deref()
        .and_then(|t| sanitize_window_text(t, MAX_FOREGROUND_TITLE_BYTES));
    ForegroundWindowSummary {
        app_name,
        exe_name,
        window_title,
    }
}

/// Returns `true` if an allowlisted [`ApprovedApp`] executable string represents a Windows
/// shell shortcut (`.lnk`) or custom protocol URI (e.g. `ms-settings:`, `spotify:`) that should
/// be launched via `ShellExecuteW` rather than `Command::new`.
pub(crate) fn is_shell_launch_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return false;
    }
    if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".lnk") {
        return true;
    }
    if let Some((scheme, rest)) = trimmed.split_once(':') {
        // Ignore Windows drive letters like `C:\...`
        if scheme.len() <= 1 || rest.is_empty() {
            return false;
        }
        let mut chars = scheme.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
        let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        return first_ok && rest_ok;
    }
    false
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

fn with_audio_endpoint<F, R>(data_flow: EDataFlow, f: F) -> Result<R, AgentError>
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
            unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }.map_err(|err| {
                AgentError::Platform(format!("GetDefaultAudioEndpoint failed: {err}"))
            })?;
        let endpoint: IAudioEndpointVolume =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| {
                AgentError::Platform(format!("Activate(IAudioEndpointVolume) failed: {err}"))
            })?;
        f(&endpoint)
    })
}

fn with_master_endpoint<F, R>(f: F) -> Result<R, AgentError>
where
    F: FnOnce(&IAudioEndpointVolume) -> Result<R, AgentError> + Send,
    R: Send,
{
    with_audio_endpoint(eRender, f)
}

fn with_capture_endpoint<F, R>(f: F) -> Result<R, AgentError>
where
    F: FnOnce(&IAudioEndpointVolume) -> Result<R, AgentError> + Send,
    R: Send,
{
    with_audio_endpoint(eCapture, f)
}

fn endpoint_set_level(
    endpoint: &IAudioEndpointVolume,
    level_0_to_1000: u16,
) -> Result<VolumeState, AgentError> {
    let clamped = level_0_to_1000.min(MAX_VOLUME_LEVEL);
    let scalar = f32::from(clamped) / f32::from(MAX_VOLUME_LEVEL);
    // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer.
    unsafe { endpoint.SetMasterVolumeLevelScalar(scalar, ptr::null()) }
        .map_err(|err| AgentError::Platform(format!("SetMasterVolumeLevelScalar failed: {err}")))?;
    let actual = unsafe { endpoint.GetMasterVolumeLevelScalar() }
        .ok()
        .map(scalar_to_level);
    let muted = unsafe { endpoint.GetMute() }.ok().map(BOOL::as_bool);
    Ok(VolumeState {
        level_0_to_1000: actual.or(Some(clamped)),
        muted,
    })
}

fn endpoint_step_level(
    endpoint: &IAudioEndpointVolume,
    delta: i16,
) -> Result<VolumeState, AgentError> {
    // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer.
    let current_scalar = unsafe { endpoint.GetMasterVolumeLevelScalar() }
        .map_err(|err| AgentError::Platform(format!("GetMasterVolumeLevelScalar failed: {err}")))?;
    if !current_scalar.is_finite() {
        return Err(AgentError::Platform(
            "GetMasterVolumeLevelScalar returned non-finite value".to_owned(),
        ));
    }
    let current_level = i32::from(scalar_to_level(current_scalar));
    let next_level =
        (current_level + i32::from(delta)).clamp(0, i32::from(MAX_VOLUME_LEVEL)) as u16;
    endpoint_set_level(endpoint, next_level)
}

fn with_render_session_manager<F, R>(f: F) -> Result<R, AgentError>
where
    F: FnOnce(&IAudioSessionManager2) -> Result<R, AgentError> + Send,
    R: Send,
{
    run_in_mta(move || {
        // SAFETY: COM MTA is initialized on this thread via `run_in_mta`.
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
        let manager: IAudioSessionManager2 =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| {
                AgentError::Platform(format!("Activate(IAudioSessionManager2) failed: {err}"))
            })?;
        f(&manager)
    })
}

fn session_process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let exe_path = read_process_image_path(pid)?;
    let name = Path::new(&exe_path).file_name()?.to_string_lossy();
    sanitize_window_text(&name, MAX_FOREGROUND_APP_BYTES)
}

fn set_app_session_volume(app: &str, level_0_to_1000: u16) -> Result<VolumeState, AgentError> {
    let target = app.to_owned();
    let clamped = level_0_to_1000.min(MAX_VOLUME_LEVEL);
    let scalar = f32::from(clamped) / f32::from(MAX_VOLUME_LEVEL);
    with_render_session_manager(move |manager| {
        // SAFETY: `manager` is a live COM `IAudioSessionManager2` pointer.
        let sessions = unsafe { manager.GetSessionEnumerator() }
            .map_err(|err| AgentError::Platform(format!("GetSessionEnumerator failed: {err}")))?;
        let count = unsafe { sessions.GetCount() }
            .map_err(|err| AgentError::Platform(format!("GetCount failed: {err}")))?;
        let mut matched = 0usize;
        let mut last_state: Option<VolumeState> = None;
        for idx in 0..count {
            let Ok(control) = (unsafe { sessions.GetSession(idx) }) else {
                continue;
            };
            if unsafe { control.GetState() }.ok() == Some(AudioSessionStateExpired) {
                continue;
            }
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = (unsafe { control2.GetProcessId() }) else {
                continue;
            };
            let Some(proc_name) = session_process_name(pid) else {
                continue;
            };
            if !audio_app_matches(&target, &proc_name) {
                continue;
            }
            let Ok(simple) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            if let Err(err) = unsafe { simple.SetMasterVolume(scalar, ptr::null()) } {
                tracing::debug!(app = %target, pid, error = %err, "ISimpleAudioVolume::SetMasterVolume failed");
                continue;
            }
            matched += 1;
            let actual = unsafe { simple.GetMasterVolume() }
                .ok()
                .map(scalar_to_level);
            let muted = unsafe { simple.GetMute() }.ok().map(BOOL::as_bool);
            last_state = Some(VolumeState {
                level_0_to_1000: actual.or(Some(clamped)),
                muted,
            });
        }
        if matched == 0 {
            return Err(AgentError::Platform(format!(
                "no active WASAPI audio session matching `{target}`"
            )));
        }
        Ok(last_state.unwrap_or(VolumeState {
            level_0_to_1000: Some(clamped),
            muted: None,
        }))
    })
}

fn step_app_session_volume(app: &str, delta: i16) -> Result<VolumeState, AgentError> {
    let target = app.to_owned();
    with_render_session_manager(move |manager| {
        // SAFETY: `manager` is a live COM `IAudioSessionManager2` pointer.
        let sessions = unsafe { manager.GetSessionEnumerator() }
            .map_err(|err| AgentError::Platform(format!("GetSessionEnumerator failed: {err}")))?;
        let count = unsafe { sessions.GetCount() }
            .map_err(|err| AgentError::Platform(format!("GetCount failed: {err}")))?;
        let mut matched = 0usize;
        let mut last_state: Option<VolumeState> = None;
        for idx in 0..count {
            let Ok(control) = (unsafe { sessions.GetSession(idx) }) else {
                continue;
            };
            if unsafe { control.GetState() }.ok() == Some(AudioSessionStateExpired) {
                continue;
            }
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = (unsafe { control2.GetProcessId() }) else {
                continue;
            };
            let Some(proc_name) = session_process_name(pid) else {
                continue;
            };
            if !audio_app_matches(&target, &proc_name) {
                continue;
            }
            let Ok(simple) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let Ok(current_scalar) = (unsafe { simple.GetMasterVolume() }) else {
                continue;
            };
            if !current_scalar.is_finite() {
                continue;
            }
            let current_level = i32::from(scalar_to_level(current_scalar));
            let next_level =
                (current_level + i32::from(delta)).clamp(0, i32::from(MAX_VOLUME_LEVEL)) as u16;
            let next_scalar = f32::from(next_level) / f32::from(MAX_VOLUME_LEVEL);
            if let Err(err) = unsafe { simple.SetMasterVolume(next_scalar, ptr::null()) } {
                tracing::debug!(app = %target, pid, error = %err, "ISimpleAudioVolume::SetMasterVolume failed");
                continue;
            }
            matched += 1;
            let actual = unsafe { simple.GetMasterVolume() }
                .ok()
                .map(scalar_to_level);
            let muted = unsafe { simple.GetMute() }.ok().map(BOOL::as_bool);
            last_state = Some(VolumeState {
                level_0_to_1000: actual.or(Some(next_level)),
                muted,
            });
        }
        if matched == 0 {
            return Err(AgentError::Platform(format!(
                "no active WASAPI audio session matching `{target}`"
            )));
        }
        Ok(last_state.unwrap_or(VolumeState {
            level_0_to_1000: None,
            muted: None,
        }))
    })
}

fn read_audio_apps() -> Result<Vec<AudioAppInfo>, AgentError> {
    with_render_session_manager(|manager| {
        // SAFETY: `manager` is a live COM `IAudioSessionManager2` pointer.
        let sessions = unsafe { manager.GetSessionEnumerator() }
            .map_err(|err| AgentError::Platform(format!("GetSessionEnumerator failed: {err}")))?;
        let count = unsafe { sessions.GetCount() }
            .map_err(|err| AgentError::Platform(format!("GetCount failed: {err}")))?;
        let mut out = Vec::new();
        for idx in 0..count {
            let Ok(control) = (unsafe { sessions.GetSession(idx) }) else {
                continue;
            };
            if unsafe { control.GetState() }.ok() == Some(AudioSessionStateExpired) {
                continue;
            }
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = (unsafe { control2.GetProcessId() }) else {
                continue;
            };
            let Some(app_name) = session_process_name(pid) else {
                continue;
            };
            let Ok(simple) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let level = unsafe { simple.GetMasterVolume() }.map_or(0, scalar_to_level);
            let muted = unsafe { simple.GetMute() }.is_ok_and(BOOL::as_bool);
            out.push(AudioAppInfo {
                app_name,
                pid,
                level_0_to_1000: level,
                muted,
            });
        }
        out.sort_by(|a, b| {
            a.app_name
                .to_lowercase()
                .cmp(&b.app_name.to_lowercase())
                .then_with(|| a.pid.cmp(&b.pid))
        });
        Ok(out)
    })
}

fn collect_devices_for_flow(
    enumerator: &IMMDeviceEnumerator,
    data_flow: EDataFlow,
    is_capture: bool,
    out: &mut Vec<AudioDeviceInfo>,
) {
    // SAFETY: `enumerator` is a live COM `IMMDeviceEnumerator` initialized on an MTA thread.
    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }
        .ok()
        .and_then(|dev| {
            let id_ptr = unsafe { dev.GetId() }.ok()?;
            let _guard = CoTaskPwstrGuard(id_ptr);
            pwstr_to_string_lossy(id_ptr)
        });
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE) })
    else {
        return;
    };
    let Ok(count) = (unsafe { collection.GetCount() }) else {
        return;
    };
    for idx in 0..count {
        let Ok(device) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Some(id) = (unsafe { device.GetId() }).ok().and_then(|ptr| {
            let _guard = CoTaskPwstrGuard(ptr);
            pwstr_to_string_lossy(ptr)
        }) else {
            continue;
        };
        let friendly = (unsafe { device.OpenPropertyStore(STGM_READ) })
            .ok()
            .and_then(|store| {
                let pv = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
                let guard = PropVariantGuard(pv);
                // SAFETY: Reading union field only when discriminant equals `VT_LPWSTR`.
                let inner = unsafe { &guard.0.Anonymous.Anonymous };
                if inner.vt == VT_LPWSTR {
                    let ptr = unsafe { inner.Anonymous.pwszVal };
                    pwstr_to_string_lossy(ptr)
                } else {
                    None
                }
            })
            .and_then(|s| sanitize_window_text(&s, MAX_FOREGROUND_APP_BYTES))
            .unwrap_or_else(|| id.clone());
        let is_default = default_id.as_deref() == Some(id.as_str());
        out.push(AudioDeviceInfo {
            id,
            name: friendly,
            is_default,
            is_capture,
        });
    }
}

fn read_audio_devices() -> Result<Vec<AudioDeviceInfo>, AgentError> {
    run_in_mta(|| {
        // SAFETY: COM MTA is initialized on this thread via `run_in_mta`.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|err| {
                AgentError::Platform(format!(
                    "CoCreateInstance(MMDeviceEnumerator) failed: {err}"
                ))
            })?;
        let mut out = Vec::new();
        collect_devices_for_flow(&enumerator, eRender, false, &mut out);
        collect_devices_for_flow(&enumerator, eCapture, true, &mut out);
        Ok(out)
    })
}

struct FocusSearchState {
    target_norm: String,
    matched_hwnd: Option<HWND>,
}

unsafe extern "system" fn enum_windows_focus_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to a stack-allocated `FocusSearchState` valid for the entire
    // synchronous `EnumWindows` invocation.
    let state = unsafe { &mut *(lparam.0 as *mut FocusSearchState) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    if unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| !owner.0.is_null()) {
        return BOOL(1);
    }
    if unsafe { GetWindowTextLengthW(hwnd) } <= 0 {
        return BOOL(1);
    }
    let mut pid = 0u32;
    let _tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == 0 {
        return BOOL(1);
    }
    if let Some(exe_name) = session_process_name(pid)
        && audio_app_matches(&state.target_norm, &exe_name)
    {
        state.matched_hwnd = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

fn try_focus_running_app(target_exe: &Path) -> bool {
    let raw = target_exe.to_string_lossy();
    let target_norm = normalize_process_match_name(&raw);
    if target_norm.is_empty() {
        return false;
    }
    let mut state = FocusSearchState {
        target_norm,
        matched_hwnd: None,
    };
    let lparam = LPARAM((&raw mut state) as isize);
    // SAFETY: `enum_windows_focus_proc` only accesses `state` synchronously during `EnumWindows`.
    let _ = unsafe { EnumWindows(Some(enum_windows_focus_proc), lparam) };
    let Some(hwnd) = state.matched_hwnd else {
        return false;
    };
    // SAFETY: `hwnd` is a visible top-level window discovered by `EnumWindows`.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

fn launch_via_shell_execute(app: &ApprovedApp) -> Result<(), AgentError> {
    let target_wide = path_to_wide_null(&app.executable)?;
    let args_joined = app.args.join(" ");
    let args_wide = (!args_joined.is_empty())
        .then(|| to_wide_null(&args_joined))
        .transpose()?;
    let dir_wide = app
        .working_dir
        .as_deref()
        .map(path_to_wide_null)
        .transpose()?;
    // SAFETY: All wide buffers remain alive across `ShellExecuteW` and are NUL-terminated.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target_wide.as_ptr()),
            args_wide
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            dir_wide
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            SW_SHOWNORMAL,
        )
    };
    if (result.0 as isize) <= 32 {
        return Err(AgentError::Platform(format!(
            "ShellExecuteW failed for approved app `{}` (code={})",
            app.id, result.0 as isize
        )));
    }
    Ok(())
}

/// Sends a Windows toast notification via PowerShell `WinRT` APIs without shell interpolation.
/// Both `title` and `body` are passed solely through environment variables and XML-escaped.
fn send_windows_toast(title: &str, body: &str) -> Result<(), AgentError> {
    const TOAST_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
$t = [System.Security.SecurityElement]::Escape($env:OPENPLATEN_TOAST_TITLE)
$b = [System.Security.SecurityElement]::Escape($env:OPENPLATEN_TOAST_BODY)
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml("<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>")
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('OpenPlaten').Show($toast)"#;

    let clean_title = sanitize_window_text(title, 128).unwrap_or_else(|| "OpenPlaten".to_owned());
    let clean_body = sanitize_window_text(body, 512).unwrap_or_default();

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        TOAST_SCRIPT,
    ])
    .env("OPENPLATEN_TOAST_TITLE", clean_title)
    .env("OPENPLATEN_TOAST_BODY", clean_body)
    .creation_flags(CREATE_NO_WINDOW);

    cmd.spawn().map_err(|err| {
        AgentError::Platform(format!("failed spawning toast notification: {err}"))
    })?;
    Ok(())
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

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    &raw[..end]
}

fn title_case_word(word: &str) -> String {
    if word.is_empty() {
        return String::new();
    }
    if word.len() <= 4
        && word
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return word.to_owned();
    }
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(word.len());
    out.extend(first.to_uppercase());
    out.extend(chars.flat_map(char::to_lowercase));
    out
}

/// Strips UWP publisher hash suffixes such as `_8wekyb3d8bbwe` from package family names.
fn strip_uwp_publisher_suffix(raw: &str) -> &str {
    let Some((prefix, suffix)) = raw.rsplit_once('_') else {
        return raw;
    };
    if !prefix.is_empty()
        && suffix.len() >= 8
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        && suffix.bytes().any(|b| b.is_ascii_digit())
    {
        prefix
    } else {
        raw
    }
}

/// Converts a raw Windows SMTC `SourceAppUserModelId` or executable name into a crisp,
/// human-readable application label (e.g. `"SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"` ->
/// `"Spotify"`, `"msedge.exe"` -> `"Edge"`, `"vlc.exe"` -> `"VLC"`).
#[must_use]
pub fn format_smtc_app_name(aumid: &str) -> String {
    let cleaned = sanitize_window_text(aumid, 256).unwrap_or_default();
    if cleaned.is_empty() {
        return "Media".to_owned();
    }
    let base = cleaned
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&cleaned)
        .trim();
    let lower = base.to_ascii_lowercase();

    if lower.contains("spotify") {
        return "Spotify".to_owned();
    }
    if lower.contains("tidal") {
        return "Tidal".to_owned();
    }
    if lower.contains("applemusic") || lower.contains("apple.music") {
        return "Apple Music".to_owned();
    }
    if lower.contains("amazonmusic") || lower.contains("amazon music") {
        return "Amazon Music".to_owned();
    }
    if lower.contains("msedge") || lower.contains("microsoftedge") {
        return "Edge".to_owned();
    }
    if lower.contains("chrome") {
        return "Chrome".to_owned();
    }
    if lower.contains("firefox") {
        return "Firefox".to_owned();
    }
    if lower.contains("brave") {
        return "Brave".to_owned();
    }
    if lower.contains("vivaldi") {
        return "Vivaldi".to_owned();
    }
    if lower.contains("opera") {
        return "Opera".to_owned();
    }
    if lower.contains("youtube") {
        return "YouTube".to_owned();
    }
    if lower.contains("soundcloud") {
        return "SoundCloud".to_owned();
    }
    if lower.contains("deezer") {
        return "Deezer".to_owned();
    }
    if lower.contains("foobar") {
        return "Foobar2000".to_owned();
    }
    if lower.contains("musicbee") {
        return "MusicBee".to_owned();
    }
    if lower.contains("plex") {
        return "Plex".to_owned();
    }
    if lower.contains("discord") {
        return "Discord".to_owned();
    }
    if lower.contains("zunemusic")
        || lower.contains("windowsmediaplayer")
        || lower.contains("mediaplayer")
    {
        return "Media Player".to_owned();
    }

    let without_bang = base.split('!').next().unwrap_or(base).trim();
    let without_pub = strip_uwp_publisher_suffix(without_bang);
    let stem = display_app_name_from_exe(without_pub);
    let stem_lower = stem.to_ascii_lowercase();
    if stem_lower == "vlc" {
        return "VLC".to_owned();
    }
    if stem_lower == "edge" {
        return "Edge".to_owned();
    }

    let segment = stem
        .rsplit('.')
        .find(|s| !s.trim().is_empty())
        .unwrap_or(&stem)
        .trim();
    let formatted: Vec<String> = segment
        .split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(title_case_word)
        .collect();
    let joined = formatted.join(" ");
    if joined.is_empty() {
        "Media".to_owned()
    } else {
        truncate_utf8_bytes(&joined, 32).trim_end().to_owned()
    }
}

fn normalize_smtc_source_base(aumid: &str) -> String {
    let cleaned = sanitize_window_text(aumid, 256).unwrap_or_default();
    let base = cleaned
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&cleaned)
        .trim();
    if base.is_empty() {
        return "media".to_owned();
    }
    truncate_utf8_bytes(base, MAX_SMTC_SOURCE_BASE_BYTES)
        .trim_end()
        .to_owned()
}

/// Assigns deterministic, unique `source_id` strings (`<= 64` bytes) for an ordered slice of
/// Windows SMTC AUMIDs: unique entries keep their normalized AUMID, while duplicates receive
/// `#1`, `#2`, ... suffixes in session order.
fn assign_smtc_source_ids(aumids: &[String]) -> Vec<String> {
    let bases: Vec<String> = aumids
        .iter()
        .map(|a| normalize_smtc_source_base(a))
        .collect();
    let mut totals = std::collections::HashMap::<&str, usize>::with_capacity(bases.len());
    for base in &bases {
        *totals.entry(base.as_str()).or_insert(0) += 1;
    }
    let mut seen = std::collections::HashMap::<&str, usize>::with_capacity(bases.len());
    bases
        .iter()
        .map(|base| {
            let total = totals.get(base.as_str()).copied().unwrap_or(1);
            if total <= 1 {
                base.clone()
            } else {
                let ord = seen.entry(base.as_str()).or_insert(0);
                *ord += 1;
                format!("{base}#{ord}")
            }
        })
        .collect()
}

fn select_smtc_session_index(
    source_ids: &[String],
    selected_source_id: Option<&str>,
    current_idx: Option<usize>,
    playing_flags: &[bool],
) -> Option<usize> {
    if source_ids.is_empty() {
        return None;
    }
    if let Some(sel) = selected_source_id
        && let Some(idx) = source_ids.iter().position(|id| id == sel)
    {
        return Some(idx);
    }
    if let Some(idx) = current_idx
        && idx < source_ids.len()
    {
        return Some(idx);
    }
    playing_flags
        .iter()
        .position(|&playing| playing)
        .or(Some(0))
}

fn collect_smtc_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
) -> Vec<(GlobalSystemMediaTransportControlsSession, String)> {
    let Ok(list) = manager.GetSessions() else {
        return Vec::new();
    };
    let Ok(size) = list.Size() else {
        return Vec::new();
    };
    let count = usize::try_from(size)
        .unwrap_or(MAX_SMTC_SESSIONS)
        .min(MAX_SMTC_SESSIONS);
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let Ok(idx_u32) = u32::try_from(idx) else {
            break;
        };
        let Ok(session) = list.GetAt(idx_u32) else {
            continue;
        };
        let aumid = session
            .SourceAppUserModelId()
            .map_or_default(|s| s.to_string_lossy());
        out.push((session, aumid));
    }
    out
}

fn find_current_session_index(
    sessions: &[(GlobalSystemMediaTransportControlsSession, String)],
    current: &GlobalSystemMediaTransportControlsSession,
) -> Option<usize> {
    if let Ok(cur_unk) = current.cast::<IUnknown>() {
        let cur_ptr = cur_unk.as_raw();
        if let Some(idx) = sessions
            .iter()
            .position(|(s, _)| s.cast::<IUnknown>().is_ok_and(|u| u.as_raw() == cur_ptr))
        {
            return Some(idx);
        }
    }
    let cur_aumid = current
        .SourceAppUserModelId()
        .map_or_default(|s| s.to_string_lossy());
    if cur_aumid.is_empty() {
        return None;
    }
    sessions
        .iter()
        .position(|(_, aumid)| aumid.eq_ignore_ascii_case(&cur_aumid))
}

fn session_is_playing(session: &GlobalSystemMediaTransportControlsSession) -> bool {
    session
        .GetPlaybackInfo()
        .and_then(|info| info.PlaybackStatus())
        .is_ok_and(|status| {
            status == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
        })
}

fn fetch_session_props(
    session: &GlobalSystemMediaTransportControlsSession,
    deadline: Instant,
    max_wait: Duration,
) -> Option<GlobalSystemMediaTransportControlsSessionMediaProperties> {
    let props_op = session.TryGetMediaPropertiesAsync().ok()?;
    let budget = remaining_smtc_budget(deadline)?.min(max_wait);
    await_winrt_op(&props_op, budget).ok()
}

#[allow(clippy::too_many_lines)]
fn read_now_playing_smtc(
    selected_source_id: Option<&str>,
) -> Result<Option<NowPlayingInfo>, AgentError> {
    let selected_owned = selected_source_id.map(str::to_owned);
    run_in_mta(move || {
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

        let mut sessions_raw = collect_smtc_sessions(&manager);
        let current_session = manager.GetCurrentSession().ok();
        if sessions_raw.is_empty() {
            let Some(ref cur) = current_session else {
                return Ok(None);
            };
            let aumid = cur
                .SourceAppUserModelId()
                .map_or_default(|s| s.to_string_lossy());
            sessions_raw.push((cur.clone(), aumid));
        }

        let aumids: Vec<String> = sessions_raw.iter().map(|(_, a)| a.clone()).collect();
        let source_ids = assign_smtc_source_ids(&aumids);
        let app_names: Vec<String> = aumids.iter().map(|a| format_smtc_app_name(a)).collect();
        let playing_flags: Vec<bool> = sessions_raw
            .iter()
            .map(|(s, _)| session_is_playing(s))
            .collect();
        let current_idx = current_session
            .as_ref()
            .and_then(|cur| find_current_session_index(&sessions_raw, cur));

        let Some(active_idx) = select_smtc_session_index(
            &source_ids,
            selected_owned.as_deref(),
            current_idx,
            &playing_flags,
        ) else {
            return Ok(None);
        };

        let mut active_props: Option<GlobalSystemMediaTransportControlsSessionMediaProperties> =
            None;
        let mut session_infos = Vec::with_capacity(sessions_raw.len());
        let mut any_non_empty = false;

        for (idx, (session, _)) in sessions_raw.iter().enumerate() {
            let is_active = idx == active_idx;
            let max_wait = if is_active {
                SMTC_TOTAL_TIMEOUT
            } else {
                SMTC_ENUM_PER_SESSION_TIMEOUT
            };
            let props = fetch_session_props(session, deadline, max_wait);
            let title = props
                .as_ref()
                .and_then(|p| p.Title().ok())
                .map_or_default(|s| s.to_string_lossy());
            let artist = props
                .as_ref()
                .and_then(|p| p.Artist().ok())
                .map_or_default(|s| s.to_string_lossy());
            let is_playing = playing_flags[idx];
            if !title.trim().is_empty() || !artist.trim().is_empty() || is_playing {
                any_non_empty = true;
            }
            if is_active {
                active_props = props;
            }
            session_infos.push(MediaSessionInfo {
                source_id: source_ids[idx].clone(),
                app_name: app_names[idx].clone(),
                title,
                artist,
                is_playing,
                is_selected: is_active,
            });
        }

        let active_session = &sessions_raw[active_idx].0;
        let active_info = &session_infos[active_idx];
        let album = active_props
            .as_ref()
            .and_then(|p| p.AlbumTitle().ok())
            .map_or_default(|s| s.to_string_lossy());

        if !any_non_empty && album.trim().is_empty() {
            return Ok(None);
        }

        let thumbnail_bytes = active_props
            .as_ref()
            .and_then(|p| p.Thumbnail().ok())
            .and_then(|thumb_ref| read_smtc_thumbnail(&thumb_ref, deadline));

        let (position_ms, duration_ms) = active_session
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
                    active_info.is_playing,
                ))
            })
            .unwrap_or((None, None));

        Ok(Some(NowPlayingInfo {
            title: active_info.title.clone(),
            artist: active_info.artist.clone(),
            album,
            is_playing: active_info.is_playing,
            thumbnail_bytes,
            position_ms,
            duration_ms,
            source_id: Some(active_info.source_id.clone()),
            source_app: Some(active_info.app_name.clone()),
            sessions: session_infos,
            selected_source_id: selected_owned,
        }))
    })
}

fn try_send_smtc_media_command(source_id: &str, cmd: MediaCmd) -> bool {
    let target_id = source_id.to_owned();
    run_in_mta(move || {
        let deadline = Instant::now() + SMTC_CONTROL_TIMEOUT;
        let Ok(manager_op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        else {
            return Ok(false);
        };
        let Some(budget) = remaining_smtc_budget(deadline) else {
            return Ok(false);
        };
        let Ok(manager) = await_winrt_op(&manager_op, budget) else {
            return Ok(false);
        };
        let sessions_raw = collect_smtc_sessions(&manager);
        let aumids: Vec<String> = sessions_raw.iter().map(|(_, a)| a.clone()).collect();
        let source_ids = assign_smtc_source_ids(&aumids);
        let Some(idx) = source_ids.iter().position(|id| id == &target_id) else {
            return Ok(false);
        };
        let session = &sessions_raw[idx].0;
        let Some(budget) = remaining_smtc_budget(deadline) else {
            return Ok(false);
        };
        let op = match cmd {
            MediaCmd::PlayPause => session.TryTogglePlayPauseAsync(),
            MediaCmd::Play => session.TryPlayAsync(),
            MediaCmd::Pause => session.TryPauseAsync(),
            MediaCmd::Stop => session.TryStopAsync(),
            MediaCmd::Next => session.TrySkipNextAsync(),
            MediaCmd::Previous => session.TrySkipPreviousAsync(),
            MediaCmd::MuteToggle | MediaCmd::MicMuteToggle => return Ok(false),
        };
        let Ok(op) = op else {
            return Ok(false);
        };
        Ok(await_winrt_op(&op, budget).unwrap_or(false))
    })
    .unwrap_or(false)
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
        if cmd == MediaCmd::MicMuteToggle {
            return with_capture_endpoint(|endpoint| {
                // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer on `eCapture`.
                let muted = unsafe { endpoint.GetMute() }
                    .map_err(|err| AgentError::Platform(format!("mic GetMute failed: {err}")))?
                    .as_bool();
                unsafe { endpoint.SetMute(!muted, ptr::null()) }
                    .map_err(|err| AgentError::Platform(format!("mic SetMute failed: {err}")))?;
                Ok(())
            });
        }
        if cmd != MediaCmd::MuteToggle
            && let Some(selected_id) = self.selected_source_snapshot()
            && try_send_smtc_media_command(&selected_id, cmd)
        {
            return Ok(());
        }
        let key = match cmd {
            MediaCmd::PlayPause => PhysicalKey::MediaPlayPause,
            MediaCmd::Stop => PhysicalKey::MediaStop,
            MediaCmd::Next => PhysicalKey::MediaNextTrack,
            MediaCmd::Previous => PhysicalKey::MediaPrevTrack,
            MediaCmd::MuteToggle => PhysicalKey::AudioVolumeMute,
            MediaCmd::MicMuteToggle => unreachable!("handled above"),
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
                with_master_endpoint(move |endpoint| endpoint_set_level(endpoint, level_0_to_1000))
            }
            VolumeTarget::Mic => {
                with_capture_endpoint(move |endpoint| endpoint_set_level(endpoint, level_0_to_1000))
            }
            VolumeTarget::App(app) => set_app_session_volume(app, level_0_to_1000),
        }
    }

    fn volume_step(&self, target: &VolumeTarget, delta: i16) -> Result<VolumeState, AgentError> {
        match target {
            VolumeTarget::Master => {
                with_master_endpoint(move |endpoint| endpoint_step_level(endpoint, delta))
            }
            VolumeTarget::Mic => {
                with_capture_endpoint(move |endpoint| endpoint_step_level(endpoint, delta))
            }
            VolumeTarget::App(app) => step_app_session_volume(app, delta),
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

    fn get_mic_volume(&self) -> Result<(f32, bool), AgentError> {
        with_capture_endpoint(|endpoint| {
            // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer on `eCapture`.
            let scalar = unsafe { endpoint.GetMasterVolumeLevelScalar() }.map_err(|err| {
                AgentError::Platform(format!("mic GetMasterVolumeLevelScalar failed: {err}"))
            })?;
            if !scalar.is_finite() {
                return Err(AgentError::Platform(
                    "mic GetMasterVolumeLevelScalar returned non-finite value".to_owned(),
                ));
            }
            let muted = unsafe { endpoint.GetMute() }
                .map_err(|err| AgentError::Platform(format!("mic GetMute failed: {err}")))?
                .as_bool();
            Ok((scalar.clamp(0.0, 1.0), muted))
        })
    }

    fn set_mic_muted(&self, muted: bool) -> Result<bool, AgentError> {
        with_capture_endpoint(move |endpoint| {
            // SAFETY: `endpoint` is a live COM `IAudioEndpointVolume` pointer on `eCapture`.
            unsafe { endpoint.SetMute(muted, ptr::null()) }
                .map_err(|err| AgentError::Platform(format!("mic SetMute failed: {err}")))?;
            let actual = unsafe { endpoint.GetMute() }
                .ok()
                .map_or(muted, BOOL::as_bool);
            Ok(actual)
        })
    }

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>, AgentError> {
        read_audio_apps()
    }

    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceInfo>, AgentError> {
        read_audio_devices()
    }

    fn show_notification(&self, title: &str, body: &str) -> Result<(), AgentError> {
        send_windows_toast(title, body)
    }

    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError> {
        let selected = self.selected_source_snapshot();
        read_now_playing_smtc(selected.as_deref())
    }

    fn select_media_source(&self, source_id: Option<&str>) -> Result<(), AgentError> {
        let normalized = source_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut guard = self
            .selected_source_id
            .lock()
            .map_err(|_| AgentError::Platform("selected_source_id mutex poisoned".to_owned()))?;
        *guard = normalized;
        Ok(())
    }

    fn launch_app(&self, app: &ApprovedApp) -> Result<(), AgentError> {
        let exe_text = app.executable.to_string_lossy();
        if is_shell_launch_target(&exe_text) {
            return launch_via_shell_execute(app);
        }
        if app.args.is_empty() && try_focus_running_app(&app.executable) {
            return Ok(());
        }
        let mut cmd = Command::new(&app.executable);
        cmd.args(&app.args).creation_flags(CREATE_NO_WINDOW);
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
        Command::new(executable)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|err| {
                AgentError::Platform(format!("failed to spawn process `{executable}`: {err}"))
            })?;
        Ok(())
    }

    fn run_shell(&self, command: &str) -> Result<(), AgentError> {
        let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        Command::new(shell)
            .args(["/C", command])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|err| {
                AgentError::Platform(format!("failed to execute shell command: {err}"))
            })?;
        Ok(())
    }

    fn collect_stats(&self) -> Result<HostStats, AgentError> {
        let locked = read_desktop_locked();
        let mut stats = self.sysinfo.collect(locked)?;
        stats.mic_muted = self.get_mic_volume().ok().map(|(_, muted)| muted);
        if let Some(fg) = read_foreground_app() {
            let summary = foreground_window_summary(&fg);
            stats.foreground_app = Some(summary.app_name);
            stats.foreground_title = summary.window_title;
        }
        Ok(stats)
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

    #[test]
    fn process_name_normalization_and_wasapi_matching() {
        assert_eq!(normalize_process_match_name("Spotify.exe"), "spotify");
        assert_eq!(normalize_process_match_name("  DISCORD.EXE  "), "discord");
        assert_eq!(
            normalize_process_match_name(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            "chrome"
        );
        assert_eq!(normalize_process_match_name("firefox"), "firefox");
        assert_eq!(normalize_process_match_name(""), "");
        assert_eq!(normalize_process_match_name(".exe"), "");

        assert!(audio_app_matches("spotify", "Spotify.exe"));
        assert!(audio_app_matches("DISCORD.EXE", "discord"));
        assert!(audio_app_matches("chrome", r"C:\Chrome\chrome.exe"));
        assert!(!audio_app_matches("code", "codec.exe"));
        assert!(!audio_app_matches("", "Spotify.exe"));
        assert!(!audio_app_matches(".exe", "Spotify.exe"));
    }

    #[test]
    fn foreground_summary_and_sanitization_strip_controls_and_truncate_utf8() {
        assert_eq!(display_app_name_from_exe("Code.exe"), "Code");
        assert_eq!(display_app_name_from_exe("obs64.EXE"), "obs64");
        assert_eq!(display_app_name_from_exe("spotify"), "spotify");
        assert_eq!(sanitize_window_text("  \n\t\r  ", 64), None);
        assert_eq!(
            sanitize_window_text("Hello\u{0000}\nWorld\u{0007}", 64),
            Some("HelloWorld".to_owned())
        );
        assert_eq!(sanitize_window_text("éééé", 5), Some("éé".to_owned()));

        let info = ForegroundAppInfo {
            process_name: "Code.exe".to_owned(),
            executable_path: Some(r"C:\VSCode\Code.exe".to_owned()),
            window_title: Some("  main.rs — OpenPlaten\n".to_owned()),
            pid: 1234,
        };
        let summary = foreground_window_summary(&info);
        assert_eq!(summary.app_name, "Code");
        assert_eq!(summary.exe_name, "Code.exe");
        assert_eq!(
            summary.window_title.as_deref(),
            Some("main.rs — OpenPlaten")
        );
    }

    #[test]
    fn shell_launch_target_distinguishes_shortcuts_and_uwp_uris_from_exe_paths() {
        assert!(is_shell_launch_target(r"C:\Users\me\Desktop\OBS.lnk"));
        assert!(is_shell_launch_target("spotify:playlist:123"));
        assert!(is_shell_launch_target("ms-settings:sound"));
        assert!(!is_shell_launch_target(r"C:\Windows\System32\notepad.exe"));
        assert!(!is_shell_launch_target("spotify:\0bad"));
        assert!(!is_shell_launch_target(""));
    }

    #[test]
    fn host_stats_serde_round_trip_with_windows_fields_and_backcompat() {
        let stats = HostStats {
            cpu_usage_percent: 42.5,
            memory_used_bytes: 4_096,
            memory_total_bytes: 8_192,
            uptime_secs: 999,
            hostname: Some("winbox".to_owned()),
            os_name: Some("Windows 11".to_owned()),
            desktop_locked: false,
            mic_muted: Some(true),
            foreground_app: Some("Code".to_owned()),
            foreground_title: Some("OpenPlaten".to_owned()),
        };
        let json = serde_json::to_string(&stats).expect("serialize HostStats");
        let parsed: HostStats = serde_json::from_str(&json).expect("deserialize HostStats");
        assert_eq!(parsed, stats);

        let legacy_json = r#"{
            "cpu_usage_percent": 10.0,
            "memory_used_bytes": 100,
            "memory_total_bytes": 200,
            "uptime_secs": 5,
            "hostname": null,
            "os_name": null,
            "desktop_locked": false
        }"#;
        let legacy: HostStats = serde_json::from_str(legacy_json).expect("legacy HostStats");
        assert_eq!(legacy.mic_muted, None);
        assert_eq!(legacy.foreground_app, None);
        assert_eq!(legacy.foreground_title, None);
    }

    #[test]
    fn format_smtc_app_name_maps_known_players_and_cleans_generic_aumids() {
        assert_eq!(
            format_smtc_app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(format_smtc_app_name("Spotify.exe"), "Spotify");
        assert_eq!(format_smtc_app_name("TIDAL.exe"), "Tidal");
        assert_eq!(format_smtc_app_name("com.squirrel.TIDAL.TIDAL"), "Tidal");
        assert_eq!(format_smtc_app_name("chrome.exe"), "Chrome");
        assert_eq!(format_smtc_app_name("Chrome"), "Chrome");
        assert_eq!(format_smtc_app_name("msedge.exe"), "Edge");
        assert_eq!(format_smtc_app_name("MSEdge"), "Edge");
        assert_eq!(format_smtc_app_name("firefox.exe"), "Firefox");
        assert_eq!(format_smtc_app_name("vlc.exe"), "VLC");
        assert_eq!(
            format_smtc_app_name("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"),
            "Apple Music"
        );
        assert_eq!(
            format_smtc_app_name("AcmeCorp.pocket_player_8wekyb3d8bbwe!App"),
            "Pocket Player"
        );
        assert_eq!(format_smtc_app_name("  \n  "), "Media");
    }

    #[test]
    fn assign_smtc_source_ids_disambiguates_duplicates_and_caps_length() {
        let aumids = vec![
            "Spotify.exe".to_owned(),
            "chrome.exe".to_owned(),
            "chrome.exe".to_owned(),
            format!("{}_8wekyb3d8bbwe!App", "VeryLongAppName".repeat(5)),
            format!("{}_8wekyb3d8bbwe!App", "VeryLongAppName".repeat(5)),
        ];
        let ids = assign_smtc_source_ids(&aumids);
        assert_eq!(ids[0], "Spotify.exe");
        assert_eq!(ids[1], "chrome.exe#1");
        assert_eq!(ids[2], "chrome.exe#2");
        assert_ne!(ids[3], ids[4]);
        assert!(ids[3].ends_with("#1"));
        assert!(ids[4].ends_with("#2"));
        assert!(ids.iter().all(|id| id.len() <= 64));
    }

    #[test]
    fn select_smtc_session_index_honors_pin_and_fallbacks() {
        let ids = vec![
            "Spotify.exe".to_owned(),
            "chrome.exe#1".to_owned(),
            "chrome.exe#2".to_owned(),
        ];
        let flags = [false, true, false];
        // Pinned session found
        assert_eq!(
            select_smtc_session_index(&ids, Some("chrome.exe#2"), Some(0), &flags),
            Some(2)
        );
        // Pinned session gone -> falls back to system current_idx
        assert_eq!(
            select_smtc_session_index(&ids, Some("missing.exe"), Some(0), &flags),
            Some(0)
        );
        // Auto without current_idx -> first playing session
        assert_eq!(select_smtc_session_index(&ids, None, None, &flags), Some(1));
        // Auto without current_idx or playing -> first session
        assert_eq!(
            select_smtc_session_index(&ids, None, None, &[false, false, false]),
            Some(0)
        );
        // Empty
        assert_eq!(select_smtc_session_index(&[], None, None, &[]), None);
    }
}
