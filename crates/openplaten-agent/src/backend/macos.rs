//! Native macOS interactive user-session OS backend (`docs/ARCHITECTURE.md` §8.1).
//!
//! Uses direct C FFI to Apple system frameworks (zero subprocesses for audio/window/input,
//! zero heavy third-party crates):
//! - **`CoreAudio` HAL** (`CoreAudio.framework`) + `CoreFoundation.framework` for default output
//!   volume/mute, default input microphone volume/mute, and audio endpoint enumeration.
//! - **`CoreGraphics`** (`CoreGraphics.framework`) for `CGWindowListCopyWindowInfo` foreground
//!   application & optional window title metadata (owner name works without Screen Recording;
//!   window title is included when Screen Recording TCC permission is granted), idle duration
//!   (`CGEventSourceSecondsSinceLastEventType`), lock state (`CGSessionCopyCurrentDictionary`),
//!   and `CGEvent` keyboard/Unicode injection.
//! - **`ApplicationServices`** (`ApplicationServices.framework`) for `AXIsProcessTrusted()` TCC checks
//!   before posting synthetic keyboard events.
//! - **`AppKit`** (`NSEvent` system-defined media keys via `libobjc`) -> `CGEventPost` for native
//!   media keys (`NX_KEYTYPE_PLAY`, `NX_KEYTYPE_NEXT`, `NX_KEYTYPE_PREVIOUS`), with a guarded
//!   `/usr/bin/osascript` fallback (checks `is running` so Apple Music is never launched
//!   unexpectedly) when Accessibility permission is not yet granted or HID posting fails.
//! - **`/usr/bin/open`** (strict `argv`, zero shell) for smart focus-or-launch of bundle IDs,
//!   `.app` paths, app names, and allowlisted URLs.
//! - **`/usr/bin/osascript`** with `on run argv` (strict `argv`, zero `AppleScript` interpolation)
//!   for native desktop notifications.
//!
//! Pure cross-platform helpers (key mapping, `CoreAudio` scalar conversions, text sanitization,
//! `/usr/bin/open` argv construction, and `osascript` notification argv construction) are
//! compiled and unit-tested on all targets (Windows, Linux, and macOS).

#[cfg(target_os = "macos")]
use std::collections::HashSet;
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(target_os = "macos")]
use crate::actions::{
    AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, HostStats, KeyCode, LogicalKey,
    NowPlayingInfo, VolumeState, VolumeTarget,
};
use crate::actions::{MAX_VOLUME_LEVEL, MediaCmd, Modifier, PhysicalKey, TargetOs};
#[cfg(target_os = "macos")]
use crate::backend::{OsBackend, SysinfoCollector};
use crate::capabilities::{AgentError, ApprovedApp, Capability};
#[cfg(target_os = "macos")]
use crate::capabilities::{CapabilityMap, CapabilityState};

/// Maximum UTF-8 bytes kept for sanitized foreground app names and audio device names.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAX_MACOS_APP_BYTES: usize = 128;

/// Maximum UTF-8 bytes kept for sanitized foreground window titles.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAX_MACOS_TITLE_BYTES: usize = 512;

/// Maximum UTF-8 bytes kept for notification titles.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAX_NOTIFICATION_TITLE_BYTES: usize = 128;

/// Maximum UTF-8 bytes kept for notification bodies.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAX_NOTIFICATION_BODY_BYTES: usize = 512;

/// Explicit allowlist of URL schemes permitted by `build_open_app_args`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const ALLOWLISTED_URL_SCHEMES: &[&str] = &["https", "http", "mailto", "spotify"];

/// Actionable error message returned when macOS Accessibility TCC trust is missing.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const ACCESSIBILITY_REQUIRED_MSG: &str = "macOS Accessibility permission required: enable Platen in System Settings -> Privacy & Security -> Accessibility";

/// Zero-injection `AppleScript` notification program reading title & body strictly from `argv`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const NOTIFICATION_APPLESCRIPT: &str =
    "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run";

/// macOS `CGEventFlags` bitmask for Shift (`kCGEventFlagMaskShift`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const CG_EVENT_FLAG_SHIFT: u64 = 1 << 17;
/// macOS `CGEventFlags` bitmask for Control (`kCGEventFlagMaskControl`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const CG_EVENT_FLAG_CONTROL: u64 = 1 << 18;
/// macOS `CGEventFlags` bitmask for Option/Alt (`kCGEventFlagMaskAlternate`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const CG_EVENT_FLAG_ALTERNATE: u64 = 1 << 19;
/// macOS `CGEventFlags` bitmask for Command/Super/Meta (`kCGEventFlagMaskCommand`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const CG_EVENT_FLAG_COMMAND: u64 = 1 << 20;

/// Returns `Some(true)` / `Some(false)` reflecting macOS `AXIsProcessTrusted()` when running on
/// macOS, or `None` on non-macOS operating systems.
#[must_use]
pub fn is_accessibility_trusted() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        Some(ffi::is_accessibility_trusted())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Converts a 4-byte ASCII `FourCC` literal (e.g. `*b"vmvc"`) to a `CoreAudio` `u32` selector.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) const fn fourcc(bytes: [u8; 4]) -> u32 {
    u32::from_be_bytes(bytes)
}

/// Converts a `CoreAudio` normalized scalar (`0.0..=1.0`) to the `0..=1000` per-mille scale.
#[must_use]
pub(crate) fn scalar_to_permille(scalar: f32) -> u16 {
    if !scalar.is_finite() {
        return 0;
    }
    let clamped = scalar.clamp(0.0, 1.0);
    let rounded = (clamped * f32::from(MAX_VOLUME_LEVEL)).round() as u16;
    rounded.min(MAX_VOLUME_LEVEL)
}

/// Converts a `0..=1000` per-mille volume level to a `CoreAudio` scalar (`0.0..=1.0`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) fn permille_to_scalar(level_0_to_1000: u16) -> f32 {
    f32::from(level_0_to_1000.min(MAX_VOLUME_LEVEL)) / f32::from(MAX_VOLUME_LEVEL)
}

/// Computes the next clamped `0..=1000` volume level for a relative step delta.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn step_permille(current_scalar: f32, delta: i16) -> Result<u16, AgentError> {
    if !current_scalar.is_finite() {
        return Err(AgentError::Platform(
            "CoreAudio returned non-finite volume scalar".to_owned(),
        ));
    }
    let current = i32::from(scalar_to_permille(current_scalar));
    Ok((current + i32::from(delta)).clamp(0, i32::from(MAX_VOLUME_LEVEL)) as u16)
}

/// Maps a [`PhysicalKey`] to its macOS Carbon/CoreGraphics virtual keycode (`kVK_*`).
///
/// Returns `None` for media transport keys (dispatched as system-defined `NX_KEYTYPE_*` events)
/// and PC-only keys without a standard macOS virtual keycode (`F21..=F24`, `PrintScreen`,
/// `ScrollLock`, `Pause`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
#[allow(clippy::too_many_lines)]
pub(crate) const fn physical_key_to_macos_vk(key: PhysicalKey) -> Option<u16> {
    let code = match key {
        // Letters (ANSI virtual keycodes from HIToolbox/Events.h)
        PhysicalKey::KeyA => 0x00,
        PhysicalKey::KeyS => 0x01,
        PhysicalKey::KeyD => 0x02,
        PhysicalKey::KeyF => 0x03,
        PhysicalKey::KeyH => 0x04,
        PhysicalKey::KeyG => 0x05,
        PhysicalKey::KeyZ => 0x06,
        PhysicalKey::KeyX => 0x07,
        PhysicalKey::KeyC => 0x08,
        PhysicalKey::KeyV => 0x09,
        PhysicalKey::KeyB => 0x0B,
        PhysicalKey::KeyQ => 0x0C,
        PhysicalKey::KeyW => 0x0D,
        PhysicalKey::KeyE => 0x0E,
        PhysicalKey::KeyR => 0x0F,
        PhysicalKey::KeyY => 0x10,
        PhysicalKey::KeyT => 0x11,
        PhysicalKey::KeyO => 0x1F,
        PhysicalKey::KeyU => 0x20,
        PhysicalKey::KeyI => 0x22,
        PhysicalKey::KeyP => 0x23,
        PhysicalKey::KeyL => 0x25,
        PhysicalKey::KeyJ => 0x26,
        PhysicalKey::KeyK => 0x28,
        PhysicalKey::KeyN => 0x2D,
        PhysicalKey::KeyM => 0x2E,

        // Top-row digits
        PhysicalKey::Digit1 => 0x12,
        PhysicalKey::Digit2 => 0x13,
        PhysicalKey::Digit3 => 0x14,
        PhysicalKey::Digit4 => 0x15,
        PhysicalKey::Digit6 => 0x16,
        PhysicalKey::Digit5 => 0x17,
        PhysicalKey::Digit9 => 0x19,
        PhysicalKey::Digit7 => 0x1A,
        PhysicalKey::Digit8 => 0x1C,
        PhysicalKey::Digit0 => 0x1D,

        // Punctuation (US ANSI)
        PhysicalKey::Equal => 0x18,
        PhysicalKey::Minus => 0x1B,
        PhysicalKey::BracketRight => 0x1E,
        PhysicalKey::BracketLeft => 0x21,
        PhysicalKey::Quote => 0x27,
        PhysicalKey::Semicolon => 0x29,
        PhysicalKey::Backslash => 0x2A,
        PhysicalKey::Comma => 0x2B,
        PhysicalKey::Slash => 0x2C,
        PhysicalKey::Period => 0x2F,
        PhysicalKey::Backquote => 0x32,

        // Editing & navigation
        PhysicalKey::Enter => 0x24,
        PhysicalKey::Tab => 0x30,
        PhysicalKey::Space => 0x31,
        PhysicalKey::Backspace => 0x33,
        PhysicalKey::Escape => 0x35,
        PhysicalKey::CapsLock => 0x39,
        PhysicalKey::Insert => 0x72, // kVK_Help
        PhysicalKey::Home => 0x73,
        PhysicalKey::PageUp => 0x74,
        PhysicalKey::Delete => 0x75, // kVK_ForwardDelete
        PhysicalKey::End => 0x77,
        PhysicalKey::PageDown => 0x79,
        PhysicalKey::ArrowLeft => 0x7B,
        PhysicalKey::ArrowRight => 0x7C,
        PhysicalKey::ArrowDown => 0x7D,
        PhysicalKey::ArrowUp => 0x7E,

        // Modifiers
        PhysicalKey::RightMeta => 0x36, // kVK_RightCommand
        PhysicalKey::LeftMeta => 0x37,  // kVK_Command
        PhysicalKey::LeftShift => 0x38,
        PhysicalKey::LeftAlt => 0x3A, // kVK_Option
        PhysicalKey::LeftControl => 0x3B,
        PhysicalKey::RightShift => 0x3C,
        PhysicalKey::RightAlt => 0x3D, // kVK_RightOption
        PhysicalKey::RightControl => 0x3E,

        // Function keys (F1..=F20)
        PhysicalKey::F1 => 0x7A,
        PhysicalKey::F2 => 0x78,
        PhysicalKey::F3 => 0x63,
        PhysicalKey::F4 => 0x76,
        PhysicalKey::F5 => 0x60,
        PhysicalKey::F6 => 0x61,
        PhysicalKey::F7 => 0x62,
        PhysicalKey::F8 => 0x64,
        PhysicalKey::F9 => 0x65,
        PhysicalKey::F10 => 0x6D,
        PhysicalKey::F11 => 0x67,
        PhysicalKey::F12 => 0x6F,
        PhysicalKey::F13 => 0x69,
        PhysicalKey::F14 => 0x6B,
        PhysicalKey::F15 => 0x71,
        PhysicalKey::F16 => 0x6A,
        PhysicalKey::F17 => 0x40,
        PhysicalKey::F18 => 0x4F,
        PhysicalKey::F19 => 0x50,
        PhysicalKey::F20 => 0x5A,

        // Numpad
        PhysicalKey::NumpadDecimal => 0x41,
        PhysicalKey::NumpadMultiply => 0x43,
        PhysicalKey::NumpadAdd => 0x45,
        PhysicalKey::NumLock => 0x47, // kVK_ANSI_KeypadClear
        PhysicalKey::NumpadDivide => 0x4B,
        PhysicalKey::NumpadEnter => 0x4C,
        PhysicalKey::NumpadSubtract => 0x4E,
        PhysicalKey::Numpad0 => 0x52,
        PhysicalKey::Numpad1 => 0x53,
        PhysicalKey::Numpad2 => 0x54,
        PhysicalKey::Numpad3 => 0x55,
        PhysicalKey::Numpad4 => 0x56,
        PhysicalKey::Numpad5 => 0x57,
        PhysicalKey::Numpad6 => 0x58,
        PhysicalKey::Numpad7 => 0x59,
        PhysicalKey::Numpad8 => 0x5B,
        PhysicalKey::Numpad9 => 0x5C,

        // Hardware volume keys
        PhysicalKey::AudioVolumeUp => 0x48,
        PhysicalKey::AudioVolumeDown => 0x49,
        PhysicalKey::AudioVolumeMute => 0x4A,

        // Media transport keys use system-defined NX_KEYTYPE_* events; PC-only keys unmapped.
        PhysicalKey::MediaPlayPause
        | PhysicalKey::MediaStop
        | PhysicalKey::MediaNextTrack
        | PhysicalKey::MediaPrevTrack
        | PhysicalKey::F21
        | PhysicalKey::F22
        | PhysicalKey::F23
        | PhysicalKey::F24
        | PhysicalKey::PrintScreen
        | PhysicalKey::ScrollLock
        | PhysicalKey::Pause => return None,

        PhysicalKey::RawScancode { code, .. } => code,
    };
    Some(code)
}

/// Maps an unshifted US-ANSI printable character to its [`PhysicalKey`] so logical hotkey
/// shortcuts (e.g. `LogicalKey::Char('c')` + `Modifier::Mod`) map to real macOS virtual keycodes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) const fn char_to_macos_physical_key(ch: char) -> Option<PhysicalKey> {
    let pk = match ch.to_ascii_lowercase() {
        'a' => PhysicalKey::KeyA,
        'b' => PhysicalKey::KeyB,
        'c' => PhysicalKey::KeyC,
        'd' => PhysicalKey::KeyD,
        'e' => PhysicalKey::KeyE,
        'f' => PhysicalKey::KeyF,
        'g' => PhysicalKey::KeyG,
        'h' => PhysicalKey::KeyH,
        'i' => PhysicalKey::KeyI,
        'j' => PhysicalKey::KeyJ,
        'k' => PhysicalKey::KeyK,
        'l' => PhysicalKey::KeyL,
        'm' => PhysicalKey::KeyM,
        'n' => PhysicalKey::KeyN,
        'o' => PhysicalKey::KeyO,
        'p' => PhysicalKey::KeyP,
        'q' => PhysicalKey::KeyQ,
        'r' => PhysicalKey::KeyR,
        's' => PhysicalKey::KeyS,
        't' => PhysicalKey::KeyT,
        'u' => PhysicalKey::KeyU,
        'v' => PhysicalKey::KeyV,
        'w' => PhysicalKey::KeyW,
        'x' => PhysicalKey::KeyX,
        'y' => PhysicalKey::KeyY,
        'z' => PhysicalKey::KeyZ,
        '0' => PhysicalKey::Digit0,
        '1' => PhysicalKey::Digit1,
        '2' => PhysicalKey::Digit2,
        '3' => PhysicalKey::Digit3,
        '4' => PhysicalKey::Digit4,
        '5' => PhysicalKey::Digit5,
        '6' => PhysicalKey::Digit6,
        '7' => PhysicalKey::Digit7,
        '8' => PhysicalKey::Digit8,
        '9' => PhysicalKey::Digit9,
        ' ' => PhysicalKey::Space,
        '-' => PhysicalKey::Minus,
        '=' => PhysicalKey::Equal,
        '[' => PhysicalKey::BracketLeft,
        ']' => PhysicalKey::BracketRight,
        '\\' => PhysicalKey::Backslash,
        ';' => PhysicalKey::Semicolon,
        '\'' => PhysicalKey::Quote,
        '`' => PhysicalKey::Backquote,
        ',' => PhysicalKey::Comma,
        '.' => PhysicalKey::Period,
        '/' => PhysicalKey::Slash,
        _ => return None,
    };
    Some(pk)
}

/// Returns the CoreGraphics `CGEventFlags` bitmask for a modifier [`PhysicalKey`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) const fn physical_modifier_cg_flag(key: PhysicalKey) -> u64 {
    match key {
        PhysicalKey::LeftShift | PhysicalKey::RightShift => CG_EVENT_FLAG_SHIFT,
        PhysicalKey::LeftControl | PhysicalKey::RightControl => CG_EVENT_FLAG_CONTROL,
        PhysicalKey::LeftAlt | PhysicalKey::RightAlt => CG_EVENT_FLAG_ALTERNATE,
        PhysicalKey::LeftMeta | PhysicalKey::RightMeta => CG_EVENT_FLAG_COMMAND,
        _ => 0,
    }
}

/// Converts a slice of [`Modifier`] values into a macOS `CGEventFlags` bitmask.
///
/// Resolves [`Modifier::Mod`] against [`TargetOs::MacOs`] (`Command` / `kCGEventFlagMaskCommand`).
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub(crate) fn modifiers_to_cg_flags(mods: &[Modifier]) -> u64 {
    mods.iter().fold(0u64, |acc, modifier| {
        acc | physical_modifier_cg_flag(modifier.to_physical_key(TargetOs::MacOs))
    })
}

/// Strips control characters, trims surrounding whitespace, and truncates safely on a UTF-8
/// character boundary.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) fn sanitize_macos_text(raw: &str, max_bytes: usize) -> Option<String> {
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

/// Returns `true` if `raw` is a clean URL using one of [`ALLOWLISTED_URL_SCHEMES`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) fn is_allowlisted_url(raw: &str) -> bool {
    let Some((scheme, rest)) = raw.split_once(':') else {
        return false;
    };
    if rest.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = scheme.to_ascii_lowercase();
    if !ALLOWLISTED_URL_SCHEMES.contains(&lower.as_str()) {
        return false;
    }
    if matches!(lower.as_str(), "http" | "https") {
        return rest.starts_with("//") && rest.len() > 2;
    }
    true
}

/// Returns `true` if `raw` syntactically looks like a URL/URI scheme (e.g. `file://...`,
/// `javascript:...`) rather than an app name, filesystem path, or reverse-DNS bundle ID.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn looks_like_uri_scheme(raw: &str) -> bool {
    if raw.starts_with('/') {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || rest.is_empty() {
        return false;
    }
    let mut chars = scheme.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    first_ok && rest_ok
}

/// Returns `true` if `raw` looks like a macOS reverse-DNS bundle identifier (e.g.
/// `com.apple.Terminal`, `org.mozilla.firefox`) rather than an `.app` path or plain app name.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) fn is_bundle_id(raw: &str) -> bool {
    if raw.is_empty()
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.starts_with('-')
        || raw.contains('/')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    if raw.len() >= 4 && raw[raw.len() - 4..].eq_ignore_ascii_case(".app") {
        return false;
    }
    let parts: Vec<&str> = raw.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|seg| {
            !seg.is_empty()
                && !seg.starts_with('-')
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_open_arg(value: &str, label: &str) -> Result<(), AgentError> {
    if value.contains('\0') || value.chars().any(char::is_control) {
        return Err(AgentError::Platform(format!(
            "macOS launch {label} contains control or NUL characters"
        )));
    }
    Ok(())
}

/// Builds strict `argv` arguments for `/usr/bin/open` (zero shell) to smart focus-or-launch an
/// [`ApprovedApp`]:
/// - `bundle:<id>` or reverse-DNS bundle ID (e.g. `com.apple.Terminal`) -> `["-b", <id>, ...]`
/// - Allowlisted URL (`https://...`, `http://...`, `mailto:...`, `spotify:...`) -> `[<url>]`
/// - `.app` bundle path or app display name (e.g. `Spotify`) -> `["-a", <name>, ...]`
///
/// Rejects empty strings, control/NUL characters, leading `-` option flags, and disallowed URL
/// schemes (`file://`, `javascript:`, `data:`, etc.).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn build_open_app_args(app: &ApprovedApp) -> Result<Vec<String>, AgentError> {
    let raw = app.executable.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgentError::Platform(format!(
            "approved app `{}` has an empty macOS launch target",
            app.id
        )));
    }
    validate_open_arg(trimmed, "target")?;

    let mut args = if let Some(bundle_raw) = trimmed.strip_prefix("bundle:") {
        let bundle = bundle_raw.trim();
        if !is_bundle_id(bundle) {
            return Err(AgentError::Platform(format!(
                "approved app `{}` has invalid macOS bundle id `{bundle}`",
                app.id
            )));
        }
        vec!["-b".to_owned(), bundle.to_owned()]
    } else if is_allowlisted_url(trimmed) {
        return Ok(vec![trimmed.to_owned()]);
    } else if looks_like_uri_scheme(trimmed) {
        return Err(AgentError::PermissionDenied {
            capability: Capability::ApprovedAppLaunch,
            reason: format!("disallowed URL scheme in approved app `{}`", app.id),
        });
    } else if is_bundle_id(trimmed) {
        vec!["-b".to_owned(), trimmed.to_owned()]
    } else {
        if trimmed.starts_with('-') {
            return Err(AgentError::Platform(format!(
                "approved app `{}` target must not start with `-`",
                app.id
            )));
        }
        vec!["-a".to_owned(), trimmed.to_owned()]
    };

    if !app.args.is_empty() {
        args.push("--args".to_owned());
        for arg in &app.args {
            validate_open_arg(arg, "argument")?;
            args.push(arg.clone());
        }
    }
    Ok(args)
}

/// Builds zero-injection `argv` arguments for `/usr/bin/osascript` to display a native macOS
/// desktop notification. Title and body are passed strictly as separate `argv` entries after `--`,
/// never interpolated into the `AppleScript` source string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) fn osascript_notification_args(title: &str, body: &str) -> Vec<String> {
    let clean_title = sanitize_macos_text(title, MAX_NOTIFICATION_TITLE_BYTES)
        .unwrap_or_else(|| "OpenPlaten".to_owned());
    let clean_body = sanitize_macos_text(body, MAX_NOTIFICATION_BODY_BYTES).unwrap_or_default();
    vec![
        "-e".to_owned(),
        NOTIFICATION_APPLESCRIPT.to_owned(),
        "--".to_owned(),
        clean_title,
        clean_body,
    ]
}

/// Returns the guarded `osascript` fallback snippet for a [`MediaCmd`], checking `is running`
/// so Apple Music / Spotify are never launched unexpectedly.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(crate) const fn media_osascript_fallback(cmd: MediaCmd) -> Option<&'static str> {
    match cmd {
        MediaCmd::PlayPause => Some(
            "if application \"Spotify\" is running then\n\
             tell application \"Spotify\" to playpause\n\
             else if application \"Music\" is running then\n\
             tell application \"Music\" to playpause\n\
             end if",
        ),
        MediaCmd::Next => Some(
            "if application \"Spotify\" is running then\n\
             tell application \"Spotify\" to next track\n\
             else if application \"Music\" is running then\n\
             tell application \"Music\" to next track\n\
             end if",
        ),
        MediaCmd::Previous => Some(
            "if application \"Spotify\" is running then\n\
             tell application \"Spotify\" to previous track\n\
             else if application \"Music\" is running then\n\
             tell application \"Music\" to previous track\n\
             end if",
        ),
        MediaCmd::Stop => Some(
            "if application \"Music\" is running then\n\
             tell application \"Music\" to stop\n\
             end if",
        ),
        MediaCmd::Play | MediaCmd::Pause | MediaCmd::MuteToggle | MediaCmd::MicMuteToggle => None,
    }
}

/// Direct C FFI bindings to macOS `CoreFoundation`, `CoreAudio`, `CoreGraphics`,
/// `ApplicationServices`, `AppKit`, and `libobjc`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod ffi {
    use std::ffi::{c_char, c_void};
    use std::mem::{size_of, transmute};
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    use crate::actions::{AudioDeviceInfo, ForegroundAppInfo, MediaCmd};
    use crate::capabilities::AgentError;

    use super::{
        ACCESSIBILITY_REQUIRED_MSG, MAX_MACOS_APP_BYTES, MAX_MACOS_TITLE_BYTES, fourcc,
        permille_to_scalar, sanitize_macos_text, step_permille,
    };

    type Boolean = u8;
    type OSStatus = i32;
    type CFIndex = isize;
    type CFTypeID = usize;
    type CFStringEncoding = u32;
    type CFNumberType = isize;
    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFBooleanRef = *const c_void;

    type AudioObjectID = u32;
    type AudioDeviceID = u32;
    type AudioObjectPropertySelector = u32;
    type AudioObjectPropertyScope = u32;
    type AudioObjectPropertyElement = u32;

    type CGEventRef = *mut c_void;
    type CGEventSourceRef = *mut c_void;
    type CGKeyCode = u16;
    type CGEventFlags = u64;
    type CGEventTapLocation = u32;
    type CGEventType = u32;
    type CGEventSourceStateID = i32;
    type CGWindowListOption = u32;
    type CGWindowID = u32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(clippy::struct_field_names)]
    struct AudioObjectPropertyAddress {
        m_selector: AudioObjectPropertySelector,
        m_scope: AudioObjectPropertyScope,
        m_element: AudioObjectPropertyElement,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const NO_ERR: OSStatus = 0;
    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: CFNumberType = 4;

    const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;
    const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: AudioObjectPropertyScope = fourcc(*b"glob");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT: AudioObjectPropertyScope = fourcc(*b"inpt");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: AudioObjectPropertyScope = fourcc(*b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: AudioObjectPropertyElement = 0;

    const K_AUDIO_HARDWARE_PROPERTY_DEVICES: AudioObjectPropertySelector = fourcc(*b"dev#");
    const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: AudioObjectPropertySelector =
        fourcc(*b"dOut");
    const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE: AudioObjectPropertySelector =
        fourcc(*b"dIn ");
    const K_AUDIO_HARDWARE_SERVICE_DEVICE_PROPERTY_VIRTUAL_MAIN_VOLUME:
        AudioObjectPropertySelector = fourcc(*b"vmvc");
    const K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR: AudioObjectPropertySelector = fourcc(*b"volm");
    const K_AUDIO_DEVICE_PROPERTY_MUTE: AudioObjectPropertySelector = fourcc(*b"mute");
    const K_AUDIO_DEVICE_PROPERTY_STREAMS: AudioObjectPropertySelector = fourcc(*b"stm#");
    const K_AUDIO_OBJECT_PROPERTY_NAME: AudioObjectPropertySelector = fourcc(*b"lnam");
    const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: AudioObjectPropertySelector = fourcc(*b"uid ");

    const K_CG_HID_EVENT_TAP: CGEventTapLocation = 0;
    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: CGEventSourceStateID = 0;
    const K_CG_ANY_INPUT_EVENT_TYPE: CGEventType = u32::MAX;
    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: CGWindowListOption = 1 << 0;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: CGWindowListOption = 1 << 4;
    const K_CG_NULL_WINDOW_ID: CGWindowID = 0;

    const NS_EVENT_TYPE_SYSTEM_DEFINED: usize = 14;
    const NX_SUBTYPE_AUX_CONTROL_BUTTONS: i16 = 8;
    const NX_KEYTYPE_PLAY: isize = 16;
    const NX_KEYTYPE_NEXT: isize = 17;
    const NX_KEYTYPE_PREVIOUS: isize = 18;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFStringGetTypeID() -> CFTypeID;
        fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(
            length: CFIndex,
            encoding: CFStringEncoding,
        ) -> CFIndex;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: CFStringEncoding,
        ) -> Boolean;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: CFStringEncoding,
            is_external_representation: Boolean,
        ) -> CFStringRef;
        fn CFNumberGetTypeID() -> CFTypeID;
        fn CFNumberGetValue(
            number: CFNumberRef,
            the_type: CFNumberType,
            value_ptr: *mut c_void,
        ) -> Boolean;
        fn CFBooleanGetTypeID() -> CFTypeID;
        fn CFBooleanGetValue(boolean: CFBooleanRef) -> Boolean;
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectHasProperty(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
        ) -> Boolean;
        fn AudioObjectIsPropertySettable(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            out_is_settable: *mut Boolean,
        ) -> OSStatus;
        fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;
        fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OSStatus;
        fn AudioObjectSetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> OSStatus;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    #[allow(non_upper_case_globals)]
    unsafe extern "C" {
        static kCGWindowLayer: CFStringRef;
        static kCGWindowOwnerName: CFStringRef;
        static kCGWindowName: CFStringRef;
        static kCGWindowOwnerPID: CFStringRef;

        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: CGKeyCode,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventPost(tap: CGEventTapLocation, event: CGEventRef);
        fn CGEventSourceSecondsSinceLastEventType(
            state_id: CGEventSourceStateID,
            event_type: CGEventType,
        ) -> f64;
        fn CGWindowListCopyWindowInfo(
            option: CGWindowListOption,
            relative_to_window: CGWindowID,
        ) -> CFArrayRef;
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> Boolean;
    }

    // Link AppKit so the Objective-C runtime always has the `NSEvent` class loaded even in a
    // headless CLI agent binary (`platen-agent`).
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn objc_msgSend();
    }

    /// RAII guard releasing an owned CoreFoundation object (Create/Copy rule).
    struct CfGuard(CFTypeRef);

    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was obtained from a CF Create/Copy API (or CoreAudio CFString
                // getter obeying the Copy rule) and is owned exclusively by this guard.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    /// RAII guard balancing `objc_autoreleasePoolPush` / `objc_autoreleasePoolPop`.
    struct AutoreleasePoolGuard(*mut c_void);

    impl Drop for AutoreleasePoolGuard {
        fn drop(&mut self) {
            // SAFETY: Paired strictly with `objc_autoreleasePoolPush` on the same thread.
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }

    fn cf_string_to_rust(ptr: CFTypeRef) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Validated non-null and exact CoreFoundation type ID before reading as CFString.
        unsafe {
            if CFGetTypeID(ptr) != CFStringGetTypeID() {
                return None;
            }
            let len = CFStringGetLength(ptr);
            if len < 0 {
                return None;
            }
            let max_bytes = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8);
            if !(0..=65_536).contains(&max_bytes) {
                return None;
            }
            let mut buf = vec![0u8; (max_bytes as usize) + 1];
            let ok = CFStringGetCString(
                ptr,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len().cast_signed(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if ok == 0 {
                return None;
            }
            let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
        }
    }

    fn cf_number_to_i64(ptr: CFTypeRef) -> Option<i64> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Validated non-null and exact CFNumber type ID before calling CFNumberGetValue.
        unsafe {
            if CFGetTypeID(ptr) != CFNumberGetTypeID() {
                return None;
            }
            let mut value = 0i64;
            let ok = CFNumberGetValue(
                ptr,
                K_CF_NUMBER_SINT64_TYPE,
                (&raw mut value).cast::<c_void>(),
            );
            if ok == 0 { None } else { Some(value) }
        }
    }

    fn cf_bool_to_bool(ptr: CFTypeRef) -> Option<bool> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Validated non-null and exact CFBoolean type ID before calling CFBooleanGetValue.
        unsafe {
            if CFGetTypeID(ptr) != CFBooleanGetTypeID() {
                return None;
            }
            Some(CFBooleanGetValue(ptr) != 0)
        }
    }

    pub(super) fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` is a pure read-only TCC status query with no preconditions.
        unsafe { AXIsProcessTrusted() != 0 }
    }

    fn ensure_accessibility() -> Result<(), AgentError> {
        if is_accessibility_trusted() {
            Ok(())
        } else {
            Err(AgentError::Platform(ACCESSIBILITY_REQUIRED_MSG.to_owned()))
        }
    }

    pub(super) fn is_desktop_locked() -> bool {
        // SAFETY: `CGSessionCopyCurrentDictionary` returns an owned CFDictionaryRef (or null)
        // released by `CfGuard`; `CFStringCreateWithBytes` returns an owned CFStringRef.
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return false;
            }
            let _dict_guard = CfGuard(dict);
            let key_bytes = b"CGSSessionScreenIsLocked";
            let key = CFStringCreateWithBytes(
                ptr::null(),
                key_bytes.as_ptr(),
                key_bytes.len().cast_signed(),
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            if key.is_null() {
                return false;
            }
            let _key_guard = CfGuard(key);
            let val = CFDictionaryGetValue(dict, key);
            cf_bool_to_bool(val).unwrap_or(false)
        }
    }

    pub(super) fn idle_ms() -> Result<u64, AgentError> {
        // SAFETY: Pure CoreGraphics session idle query with no pointer arguments.
        let secs = unsafe {
            CGEventSourceSecondsSinceLastEventType(
                K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
                K_CG_ANY_INPUT_EVENT_TYPE,
            )
        };
        if !secs.is_finite() || secs < 0.0 {
            return Err(AgentError::Platform(
                "CGEventSourceSecondsSinceLastEventType returned invalid duration".to_owned(),
            ));
        }
        Ok((secs * 1000.0).round() as u64)
    }

    pub(super) fn foreground_app() -> Option<ForegroundAppInfo> {
        let options =
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
        // SAFETY: `CGWindowListCopyWindowInfo` returns an owned CFArrayRef released by `CfGuard`.
        // Borrowed values returned by `CFArrayGetValueAtIndex` and `CFDictionaryGetValue` remain
        // valid for the lifetime of `_list_guard`.
        unsafe {
            let list = CGWindowListCopyWindowInfo(options, K_CG_NULL_WINDOW_ID);
            if list.is_null() {
                return None;
            }
            let _list_guard = CfGuard(list);
            let count = CFArrayGetCount(list);
            for idx in 0..count {
                let dict = CFArrayGetValueAtIndex(list, idx);
                if dict.is_null() {
                    continue;
                }
                let layer = cf_number_to_i64(CFDictionaryGetValue(dict, kCGWindowLayer));
                if layer != Some(0) {
                    continue;
                }
                let Some(raw_owner) =
                    cf_string_to_rust(CFDictionaryGetValue(dict, kCGWindowOwnerName))
                else {
                    continue;
                };
                let Some(owner) = sanitize_macos_text(&raw_owner, MAX_MACOS_APP_BYTES) else {
                    continue;
                };
                if owner == "Window Server" {
                    continue;
                }
                // `kCGWindowName` is omitted or empty when Screen Recording TCC is not granted.
                let window_title = cf_string_to_rust(CFDictionaryGetValue(dict, kCGWindowName))
                    .and_then(|t| sanitize_macos_text(&t, MAX_MACOS_TITLE_BYTES));
                let pid = cf_number_to_i64(CFDictionaryGetValue(dict, kCGWindowOwnerPID))
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                return Some(ForegroundAppInfo {
                    process_name: owner,
                    executable_path: None,
                    window_title,
                    pid,
                });
            }
            None
        }
    }

    pub(super) fn post_virtual_key(vk: u16, is_down: bool, flags: u64) -> Result<(), AgentError> {
        ensure_accessibility()?;
        // SAFETY: `CGEventCreateKeyboardEvent` returns an owned CGEventRef (or null) freed by
        // `CfGuard`; `CGEventSetFlags` and `CGEventPost` consume a valid non-null event.
        unsafe {
            let event = CGEventCreateKeyboardEvent(ptr::null_mut(), vk, is_down);
            if event.is_null() {
                return Err(AgentError::Platform(format!(
                    "CGEventCreateKeyboardEvent failed for macOS vk=0x{vk:02x}"
                )));
            }
            let _guard = CfGuard(event);
            CGEventSetFlags(event, flags);
            CGEventPost(K_CG_HID_EVENT_TAP, event);
        }
        Ok(())
    }

    pub(super) fn post_unicode_units(
        units: &[u16],
        is_down: bool,
        flags: u64,
    ) -> Result<(), AgentError> {
        ensure_accessibility()?;
        if units.is_empty() {
            return Ok(());
        }
        // SAFETY: `event` is a valid non-null CGEventRef freed by `CfGuard`, and `units` points
        // to `units.len()` initialized UTF-16 code units valid across the call.
        unsafe {
            let event = CGEventCreateKeyboardEvent(ptr::null_mut(), 0, is_down);
            if event.is_null() {
                return Err(AgentError::Platform(
                    "CGEventCreateKeyboardEvent failed for Unicode event".to_owned(),
                ));
            }
            let _guard = CfGuard(event);
            CGEventSetFlags(event, flags);
            CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
            CGEventPost(K_CG_HID_EVENT_TAP, event);
        }
        Ok(())
    }

    pub(super) fn post_system_media_key(cmd: MediaCmd) -> Result<(), AgentError> {
        type CreateOtherEventFn = unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            usize,
            CGPoint,
            usize,
            f64,
            isize,
            *mut c_void,
            i16,
            isize,
            isize,
        ) -> *mut c_void;
        type GetCgEventFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> CGEventRef;

        let nx_key = match cmd {
            MediaCmd::PlayPause => NX_KEYTYPE_PLAY,
            MediaCmd::Next => NX_KEYTYPE_NEXT,
            MediaCmd::Previous => NX_KEYTYPE_PREVIOUS,
            _ => {
                return Err(AgentError::Platform(format!(
                    "media command `{cmd:?}` has no NX_KEYTYPE mapping"
                )));
            }
        };
        ensure_accessibility()?;

        let send_edge = |is_down: bool| -> Result<(), AgentError> {
            // SAFETY: Pushes an Objective-C autorelease pool for this thread, invokes
            // `+[NSEvent otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:]`
            // with the exact 64-bit AppKit ABI signature, reads its interior `CGEventRef`, and
            // posts it via `CGEventPost` before popping the pool.
            unsafe {
                let _pool = AutoreleasePoolGuard(objc_autoreleasePoolPush());
                let cls = objc_getClass(c"NSEvent".as_ptr());
                if cls.is_null() {
                    return Err(AgentError::Platform(
                        "AppKit NSEvent class unavailable".to_owned(),
                    ));
                }
                let sel_create = sel_registerName(
                    c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:".as_ptr(),
                );
                let sel_cgevent = sel_registerName(c"CGEvent".as_ptr());

                let msg_create: CreateOtherEventFn =
                    transmute::<*const (), CreateOtherEventFn>(objc_msgSend as *const ());
                let msg_cgevent: GetCgEventFn =
                    transmute::<*const (), GetCgEventFn>(objc_msgSend as *const ());

                let edge_flag: isize = if is_down { 0x0a } else { 0x0b };
                let mod_flags: usize = if is_down { 0x0a00 } else { 0x0b00 };
                let data1: isize = (nx_key << 16) | (edge_flag << 8);
                let ns_event = msg_create(
                    cls,
                    sel_create,
                    NS_EVENT_TYPE_SYSTEM_DEFINED,
                    CGPoint { x: 0.0, y: 0.0 },
                    mod_flags,
                    0.0,
                    0,
                    ptr::null_mut(),
                    NX_SUBTYPE_AUX_CONTROL_BUTTONS,
                    data1,
                    -1,
                );
                if ns_event.is_null() {
                    return Err(AgentError::Platform(
                        "NSEvent otherEventWithType returned null".to_owned(),
                    ));
                }
                let cg_event = msg_cgevent(ns_event, sel_cgevent);
                if cg_event.is_null() {
                    return Err(AgentError::Platform(
                        "NSEvent CGEvent returned null".to_owned(),
                    ));
                }
                CGEventPost(K_CG_HID_EVENT_TAP, cg_event);
                Ok(())
            }
        };

        send_edge(true)?;
        thread::sleep(Duration::from_millis(12));
        send_edge(false)
    }

    fn prop_addr(
        selector: AudioObjectPropertySelector,
        scope: AudioObjectPropertyScope,
        element: AudioObjectPropertyElement,
    ) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            m_selector: selector,
            m_scope: scope,
            m_element: element,
        }
    }

    fn has_property(obj: AudioObjectID, addr: &AudioObjectPropertyAddress) -> bool {
        // SAFETY: `addr` points to an initialized `AudioObjectPropertyAddress`.
        unsafe { AudioObjectHasProperty(obj, addr) != 0 }
    }

    fn is_property_settable(obj: AudioObjectID, addr: &AudioObjectPropertyAddress) -> bool {
        let mut settable: Boolean = 0;
        // SAFETY: `addr` and `settable` are valid pointers for the duration of the call.
        let status = unsafe { AudioObjectIsPropertySettable(obj, addr, &raw mut settable) };
        status == NO_ERR && settable != 0
    }

    fn get_device_id_property(
        selector: AudioObjectPropertySelector,
        label: &str,
    ) -> Result<AudioDeviceID, AgentError> {
        let addr = prop_addr(
            selector,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        let mut dev_id: AudioDeviceID = K_AUDIO_OBJECT_UNKNOWN;
        let mut size = size_of::<AudioDeviceID>() as u32;
        // SAFETY: `dev_id` is initialized and writable for `size` bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &raw const addr,
                0,
                ptr::null(),
                &raw mut size,
                (&raw mut dev_id).cast::<c_void>(),
            )
        };
        if status != NO_ERR || dev_id == K_AUDIO_OBJECT_UNKNOWN {
            return Err(AgentError::Platform(format!(
                "CoreAudio failed to read default {label} device (OSStatus={status}, id={dev_id})"
            )));
        }
        Ok(dev_id)
    }

    fn get_f32_property(obj: AudioObjectID, addr: &AudioObjectPropertyAddress) -> Option<f32> {
        if !has_property(obj, addr) {
            return None;
        }
        let mut value = 0.0_f32;
        let mut size = size_of::<f32>() as u32;
        // SAFETY: `value` is initialized and writable for `size` bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                obj,
                addr,
                0,
                ptr::null(),
                &raw mut size,
                (&raw mut value).cast::<c_void>(),
            )
        };
        if status == NO_ERR && value.is_finite() {
            Some(value.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    fn set_f32_property(
        obj: AudioObjectID,
        addr: &AudioObjectPropertyAddress,
        value: f32,
    ) -> Result<(), AgentError> {
        let clamped = value.clamp(0.0, 1.0);
        let size = size_of::<f32>() as u32;
        // SAFETY: `clamped` is initialized and readable for `size` bytes.
        let status = unsafe {
            AudioObjectSetPropertyData(
                obj,
                addr,
                0,
                ptr::null(),
                size,
                (&raw const clamped).cast::<c_void>(),
            )
        };
        if status == NO_ERR {
            Ok(())
        } else {
            Err(AgentError::Platform(format!(
                "CoreAudio AudioObjectSetPropertyData(f32) failed (OSStatus={status})"
            )))
        }
    }

    fn get_u32_property(obj: AudioObjectID, addr: &AudioObjectPropertyAddress) -> Option<u32> {
        if !has_property(obj, addr) {
            return None;
        }
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: `value` is initialized and writable for `size` bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                obj,
                addr,
                0,
                ptr::null(),
                &raw mut size,
                (&raw mut value).cast::<c_void>(),
            )
        };
        if status == NO_ERR { Some(value) } else { None }
    }

    fn set_u32_property(
        obj: AudioObjectID,
        addr: &AudioObjectPropertyAddress,
        value: u32,
    ) -> Result<(), AgentError> {
        let size = size_of::<u32>() as u32;
        // SAFETY: `value` is initialized and readable for `size` bytes.
        let status = unsafe {
            AudioObjectSetPropertyData(
                obj,
                addr,
                0,
                ptr::null(),
                size,
                (&raw const value).cast::<c_void>(),
            )
        };
        if status == NO_ERR {
            Ok(())
        } else {
            Err(AgentError::Platform(format!(
                "CoreAudio AudioObjectSetPropertyData(u32) failed (OSStatus={status})"
            )))
        }
    }

    fn get_cf_string_property(
        obj: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> Option<String> {
        let addr = prop_addr(
            selector,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if !has_property(obj, &addr) {
            return None;
        }
        let mut cf_str: CFStringRef = ptr::null();
        let mut size = size_of::<CFStringRef>() as u32;
        // SAFETY: CoreAudio writes an owned `CFStringRef` (Copy rule) into `cf_str`; `CfGuard`
        // releases it when leaving scope.
        let status = unsafe {
            AudioObjectGetPropertyData(
                obj,
                &raw const addr,
                0,
                ptr::null(),
                &raw mut size,
                (&raw mut cf_str).cast::<c_void>(),
            )
        };
        if status != NO_ERR || cf_str.is_null() {
            return None;
        }
        let _guard = CfGuard(cf_str);
        cf_string_to_rust(cf_str)
    }

    fn device_stream_count(dev_id: AudioDeviceID, scope: AudioObjectPropertyScope) -> usize {
        let addr = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_STREAMS,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if !has_property(dev_id, &addr) {
            return 0;
        }
        let mut size = 0u32;
        // SAFETY: Queries byte size of the `AudioStreamID` array for `scope`.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(dev_id, &raw const addr, 0, ptr::null(), &raw mut size)
        };
        if status != NO_ERR {
            return 0;
        }
        (size as usize) / size_of::<AudioObjectID>()
    }

    fn read_device_volume_scalar(
        dev_id: AudioDeviceID,
        scope: AudioObjectPropertyScope,
    ) -> Result<f32, AgentError> {
        let vmvc = prop_addr(
            K_AUDIO_HARDWARE_SERVICE_DEVICE_PROPERTY_VIRTUAL_MAIN_VOLUME,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if let Some(val) = get_f32_property(dev_id, &vmvc) {
            return Ok(val);
        }
        let main = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if let Some(val) = get_f32_property(dev_id, &main) {
            return Ok(val);
        }
        let ch1 = get_f32_property(
            dev_id,
            &prop_addr(K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR, scope, 1),
        );
        let ch2 = get_f32_property(
            dev_id,
            &prop_addr(K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR, scope, 2),
        );
        match (ch1, ch2) {
            (Some(a), Some(b)) => Ok(f32::midpoint(a, b).clamp(0.0, 1.0)),
            (Some(a), None) | (None, Some(a)) => Ok(a),
            (None, None) => Err(AgentError::Platform(format!(
                "CoreAudio device {dev_id} exposes no readable volume scalar"
            ))),
        }
    }

    fn write_device_volume_scalar(
        dev_id: AudioDeviceID,
        scope: AudioObjectPropertyScope,
        scalar: f32,
    ) -> Result<(), AgentError> {
        let vmvc = prop_addr(
            K_AUDIO_HARDWARE_SERVICE_DEVICE_PROPERTY_VIRTUAL_MAIN_VOLUME,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if has_property(dev_id, &vmvc) && is_property_settable(dev_id, &vmvc) {
            return set_f32_property(dev_id, &vmvc, scalar);
        }
        let main = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if has_property(dev_id, &main) && is_property_settable(dev_id, &main) {
            return set_f32_property(dev_id, &main, scalar);
        }
        let mut wrote_any = false;
        let mut last_err = None;
        for channel in [1u32, 2u32] {
            let addr = prop_addr(K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR, scope, channel);
            if has_property(dev_id, &addr) && is_property_settable(dev_id, &addr) {
                match set_f32_property(dev_id, &addr, scalar) {
                    Ok(()) => wrote_any = true,
                    Err(err) => last_err = Some(err),
                }
            }
        }
        if wrote_any {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| {
                AgentError::Platform(format!(
                    "CoreAudio device {dev_id} has no settable volume property"
                ))
            }))
        }
    }

    fn read_device_muted(
        dev_id: AudioDeviceID,
        scope: AudioObjectPropertyScope,
    ) -> Result<bool, AgentError> {
        let main = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_MUTE,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if let Some(raw) = get_u32_property(dev_id, &main) {
            return Ok(raw != 0);
        }
        let ch1 = get_u32_property(dev_id, &prop_addr(K_AUDIO_DEVICE_PROPERTY_MUTE, scope, 1));
        let ch2 = get_u32_property(dev_id, &prop_addr(K_AUDIO_DEVICE_PROPERTY_MUTE, scope, 2));
        match (ch1, ch2) {
            (Some(a), Some(b)) => Ok(a != 0 && b != 0),
            (Some(a), None) | (None, Some(a)) => Ok(a != 0),
            (None, None) => Err(AgentError::Platform(format!(
                "CoreAudio device {dev_id} exposes no readable mute property"
            ))),
        }
    }

    fn write_device_muted(
        dev_id: AudioDeviceID,
        scope: AudioObjectPropertyScope,
        muted: bool,
    ) -> Result<(), AgentError> {
        let val = u32::from(muted);
        let main = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_MUTE,
            scope,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        if has_property(dev_id, &main) && is_property_settable(dev_id, &main) {
            return set_u32_property(dev_id, &main, val);
        }
        let mut wrote_any = false;
        let mut last_err = None;
        for channel in [1u32, 2u32] {
            let addr = prop_addr(K_AUDIO_DEVICE_PROPERTY_MUTE, scope, channel);
            if has_property(dev_id, &addr) && is_property_settable(dev_id, &addr) {
                match set_u32_property(dev_id, &addr, val) {
                    Ok(()) => wrote_any = true,
                    Err(err) => last_err = Some(err),
                }
            }
        }
        if wrote_any {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| {
                AgentError::Platform(format!(
                    "CoreAudio device {dev_id} has no settable mute property"
                ))
            }))
        }
    }

    pub(super) fn default_output_device() -> Result<AudioDeviceID, AgentError> {
        get_device_id_property(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE, "output")
    }

    pub(super) fn default_input_device() -> Result<AudioDeviceID, AgentError> {
        get_device_id_property(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE, "input")
    }

    pub(super) fn get_output_volume() -> Result<(f32, bool), AgentError> {
        let dev = default_output_device()?;
        let scalar = read_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT)?;
        let muted = read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT).unwrap_or(false);
        Ok((scalar, muted))
    }

    pub(super) fn set_output_volume(
        level_0_to_1000: u16,
    ) -> Result<(u16, Option<bool>), AgentError> {
        let dev = default_output_device()?;
        let scalar = permille_to_scalar(level_0_to_1000);
        write_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT, scalar)?;
        let actual = read_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT)
            .ok()
            .map_or(
                level_0_to_1000.min(crate::actions::MAX_VOLUME_LEVEL),
                super::scalar_to_permille,
            );
        let muted = read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT).ok();
        Ok((actual, muted))
    }

    pub(super) fn step_output_volume(delta: i16) -> Result<(u16, Option<bool>), AgentError> {
        let dev = default_output_device()?;
        let current = read_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT)?;
        let next = step_permille(current, delta)?;
        set_output_volume(next)
    }

    pub(super) fn toggle_output_mute() -> Result<bool, AgentError> {
        let dev = default_output_device()?;
        let muted = read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT)?;
        let next = !muted;
        write_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT, next)?;
        Ok(next)
    }

    pub(super) fn get_mic_volume() -> Result<(f32, bool), AgentError> {
        let dev = default_input_device()?;
        let scalar = read_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT)?;
        let muted = read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT).unwrap_or(false);
        Ok((scalar, muted))
    }

    pub(super) fn get_mic_muted_strict() -> Option<bool> {
        let dev = default_input_device().ok()?;
        read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT).ok()
    }

    pub(super) fn set_mic_volume(level_0_to_1000: u16) -> Result<(u16, Option<bool>), AgentError> {
        let dev = default_input_device()?;
        let scalar = permille_to_scalar(level_0_to_1000);
        write_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT, scalar)?;
        let actual = read_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT)
            .ok()
            .map_or(
                level_0_to_1000.min(crate::actions::MAX_VOLUME_LEVEL),
                super::scalar_to_permille,
            );
        let muted = read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT).ok();
        Ok((actual, muted))
    }

    pub(super) fn step_mic_volume(delta: i16) -> Result<(u16, Option<bool>), AgentError> {
        let dev = default_input_device()?;
        let current = read_device_volume_scalar(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT)?;
        let next = step_permille(current, delta)?;
        set_mic_volume(next)
    }

    pub(super) fn set_mic_muted(muted: bool) -> Result<bool, AgentError> {
        let dev = default_input_device()?;
        write_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT, muted)?;
        Ok(read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT).unwrap_or(muted))
    }

    pub(super) fn toggle_mic_mute() -> Result<bool, AgentError> {
        let dev = default_input_device()?;
        let muted = read_device_muted(dev, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT)?;
        set_mic_muted(!muted)
    }

    pub(super) fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, AgentError> {
        let addr = prop_addr(
            K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        );
        let mut size = 0u32;
        // SAFETY: Queries byte size of the system `AudioDeviceID` array.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &raw const addr,
                0,
                ptr::null(),
                &raw mut size,
            )
        };
        if status != NO_ERR {
            return Err(AgentError::Platform(format!(
                "CoreAudio failed to query device list size (OSStatus={status})"
            )));
        }
        let count = (size as usize) / size_of::<AudioDeviceID>();
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut devices = vec![0 as AudioDeviceID; count];
        let mut io_size = (count * size_of::<AudioDeviceID>()) as u32;
        // SAFETY: `devices` holds `count` initialized `AudioDeviceID` slots matching `io_size`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &raw const addr,
                0,
                ptr::null(),
                &raw mut io_size,
                devices.as_mut_ptr().cast::<c_void>(),
            )
        };
        if status != NO_ERR {
            return Err(AgentError::Platform(format!(
                "CoreAudio failed to read device list (OSStatus={status})"
            )));
        }
        let actual_count = (io_size as usize) / size_of::<AudioDeviceID>();
        devices.truncate(actual_count.min(devices.len()));

        let default_out = default_output_device().ok();
        let default_in = default_input_device().ok();

        let mut outputs = Vec::new();
        let mut inputs = Vec::new();
        for dev_id in devices {
            let out_streams = device_stream_count(dev_id, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT);
            let in_streams = device_stream_count(dev_id, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT);
            if out_streams == 0 && in_streams == 0 {
                continue;
            }
            let id = get_cf_string_property(dev_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID)
                .and_then(|s| sanitize_macos_text(&s, MAX_MACOS_APP_BYTES))
                .unwrap_or_else(|| format!("coreaudio:{dev_id}"));
            let name = get_cf_string_property(dev_id, K_AUDIO_OBJECT_PROPERTY_NAME)
                .and_then(|s| sanitize_macos_text(&s, MAX_MACOS_APP_BYTES))
                .unwrap_or_else(|| id.clone());
            if out_streams > 0 {
                outputs.push(AudioDeviceInfo {
                    id: id.clone(),
                    name: name.clone(),
                    is_default: default_out == Some(dev_id),
                    is_capture: false,
                });
            }
            if in_streams > 0 {
                inputs.push(AudioDeviceInfo {
                    id,
                    name,
                    is_default: default_in == Some(dev_id),
                    is_capture: true,
                });
            }
        }
        outputs.extend(inputs);
        Ok(outputs)
    }
}

/// Native macOS interactive user-session [`OsBackend`].
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct MacOsBackend {
    sysinfo: SysinfoCollector,
    held_modifiers: Mutex<HashSet<PhysicalKey>>,
}

#[cfg(target_os = "macos")]
impl Default for MacOsBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl MacOsBackend {
    /// Creates a new macOS backend with an initialized `sysinfo` telemetry collector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sysinfo: SysinfoCollector::new(),
            held_modifiers: Mutex::new(HashSet::new()),
        }
    }

    fn current_modifier_flags(&self, extra_down: Option<PhysicalKey>) -> u64 {
        let mut flags = self.held_modifiers.lock().ok().map_or(0, |guard| {
            guard
                .iter()
                .fold(0u64, |acc, &m| acc | physical_modifier_cg_flag(m))
        });
        if let Some(pk) = extra_down {
            flags |= physical_modifier_cg_flag(pk);
        }
        flags
    }

    fn record_modifier_state(&self, pk: PhysicalKey, is_down: bool) {
        if pk.is_modifier()
            && let Ok(mut guard) = self.held_modifiers.lock()
        {
            if is_down {
                guard.insert(pk);
            } else {
                guard.remove(&pk);
            }
        }
    }

    fn send_physical_key_edge(&self, pk: PhysicalKey, is_down: bool) -> Result<(), AgentError> {
        let flags = if is_down {
            self.current_modifier_flags(Some(pk))
        } else {
            self.record_modifier_state(pk, false);
            self.current_modifier_flags(None)
        };
        match pk {
            PhysicalKey::MediaPlayPause => {
                if is_down {
                    self.media_command(MediaCmd::PlayPause)?;
                }
                Ok(())
            }
            PhysicalKey::MediaNextTrack => {
                if is_down {
                    self.media_command(MediaCmd::Next)?;
                }
                Ok(())
            }
            PhysicalKey::MediaPrevTrack => {
                if is_down {
                    self.media_command(MediaCmd::Previous)?;
                }
                Ok(())
            }
            PhysicalKey::MediaStop => {
                if is_down {
                    self.media_command(MediaCmd::Stop)?;
                }
                Ok(())
            }
            other => {
                let vk =
                    physical_key_to_macos_vk(other).ok_or_else(|| AgentError::Unsupported {
                        capability: Capability::ArbitraryKeyboard,
                        reason: format!("physical key `{other:?}` has no macOS virtual keycode"),
                    })?;
                ffi::post_virtual_key(vk, is_down, flags)?;
                if is_down {
                    self.record_modifier_state(other, true);
                }
                Ok(())
            }
        }
    }

    fn send_key_edge(&self, key: KeyCode, is_down: bool) -> Result<(), AgentError> {
        match key {
            KeyCode::Physical(pk) => self.send_physical_key_edge(pk, is_down),
            KeyCode::Logical(LogicalKey::Named(named)) => {
                self.send_physical_key_edge(named.to_physical_key(), is_down)
            }
            KeyCode::Logical(LogicalKey::Char(ch)) => {
                if let Some(pk) = char_to_macos_physical_key(ch) {
                    return self.send_physical_key_edge(pk, is_down);
                }
                let flags = self.held_modifiers.lock().ok().map_or(0, |guard| {
                    guard
                        .iter()
                        .fold(0u64, |acc, &m| acc | physical_modifier_cg_flag(m))
                });
                let mut utf16 = [0u16; 2];
                let encoded = ch.encode_utf16(&mut utf16);
                ffi::post_unicode_units(encoded, is_down, flags)
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn run_media_osascript_fallback(cmd: MediaCmd) -> Result<(), AgentError> {
    let Some(script) = media_osascript_fallback(cmd) else {
        return Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: format!("macOS media command `{cmd:?}` has no AppleScript fallback"),
        });
    };
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .output()
        .map_err(|err| {
            AgentError::Platform(format!(
                "failed running /usr/bin/osascript for media: {err}"
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AgentError::Platform(format!(
            "/usr/bin/osascript media fallback failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
impl OsBackend for MacOsBackend {
    fn target_os(&self) -> TargetOs {
        TargetOs::MacOs
    }

    fn capabilities(&self) -> CapabilityMap {
        let ax_state = if ffi::is_accessibility_trusted() {
            CapabilityState::Available
        } else {
            CapabilityState::PermissionRequired
        };
        Capability::ALL
            .into_iter()
            .map(|cap| {
                let state = match cap {
                    Capability::NamedHotkeys
                    | Capability::ArbitraryKeyboard
                    | Capability::ArbitraryText => ax_state,
                    Capability::HealthTelemetry
                    | Capability::MediaControl
                    | Capability::VolumeControl
                    | Capability::WindowMetadata
                    | Capability::ApprovedAppLaunch
                    | Capability::ArbitraryProcess
                    | Capability::ShellExecution => CapabilityState::Available,
                };
                (cap, state)
            })
            .collect()
    }

    fn is_desktop_locked(&self) -> Result<bool, AgentError> {
        Ok(ffi::is_desktop_locked())
    }

    fn key_down(&self, key: &KeyCode) -> Result<(), AgentError> {
        self.send_key_edge(*key, true)
    }

    fn key_up(&self, key: &KeyCode) -> Result<(), AgentError> {
        self.send_key_edge(*key, false)
    }

    fn type_text(&self, text: &str) -> Result<(), AgentError> {
        if !ffi::is_accessibility_trusted() {
            return Err(AgentError::Platform(ACCESSIBILITY_REQUIRED_MSG.to_owned()));
        }
        let return_vk = physical_key_to_macos_vk(PhysicalKey::Enter).unwrap_or(0x24);
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                ffi::post_virtual_key(return_vk, true, 0)?;
                ffi::post_virtual_key(return_vk, false, 0)?;
            } else if ch == '\n' {
                ffi::post_virtual_key(return_vk, true, 0)?;
                ffi::post_virtual_key(return_vk, false, 0)?;
            } else {
                let mut utf16 = [0u16; 2];
                let encoded = ch.encode_utf16(&mut utf16);
                ffi::post_unicode_units(encoded, true, 0)?;
                ffi::post_unicode_units(encoded, false, 0)?;
            }
        }
        Ok(())
    }

    fn media_command(&self, cmd: MediaCmd) -> Result<(), AgentError> {
        match cmd {
            MediaCmd::MuteToggle => {
                let _ = ffi::toggle_output_mute()?;
                Ok(())
            }
            MediaCmd::MicMuteToggle => {
                let _ = ffi::toggle_mic_mute()?;
                Ok(())
            }
            MediaCmd::Play | MediaCmd::Pause => Err(AgentError::Unsupported {
                capability: Capability::MediaControl,
                reason: format!(
                    "explicit non-toggle `{cmd:?}` requires MediaRemote/player APIs on macOS (use `play_pause` for media keys)"
                ),
            }),
            MediaCmd::Stop => run_media_osascript_fallback(cmd),
            MediaCmd::PlayPause | MediaCmd::Next | MediaCmd::Previous => {
                if ffi::is_accessibility_trusted() && ffi::post_system_media_key(cmd).is_ok() {
                    Ok(())
                } else {
                    run_media_osascript_fallback(cmd)
                }
            }
        }
    }

    fn volume_set(
        &self,
        target: &VolumeTarget,
        level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        let (level, muted) = match target {
            VolumeTarget::Master => ffi::set_output_volume(level_0_to_1000)?,
            VolumeTarget::Mic => ffi::set_mic_volume(level_0_to_1000)?,
            VolumeTarget::App(_) => {
                return Err(AgentError::Unsupported {
                    capability: Capability::VolumeControl,
                    reason: "per-app volume control is not supported natively on macOS".to_owned(),
                });
            }
        };
        Ok(VolumeState {
            level_0_to_1000: Some(level),
            muted,
        })
    }

    fn volume_step(&self, target: &VolumeTarget, delta: i16) -> Result<VolumeState, AgentError> {
        let (level, muted) = match target {
            VolumeTarget::Master => ffi::step_output_volume(delta)?,
            VolumeTarget::Mic => ffi::step_mic_volume(delta)?,
            VolumeTarget::App(_) => {
                return Err(AgentError::Unsupported {
                    capability: Capability::VolumeControl,
                    reason: "per-app volume control is not supported natively on macOS".to_owned(),
                });
            }
        };
        Ok(VolumeState {
            level_0_to_1000: Some(level),
            muted,
        })
    }

    fn get_master_volume(&self) -> Result<(f32, bool), AgentError> {
        ffi::get_output_volume()
    }

    fn get_mic_volume(&self) -> Result<(f32, bool), AgentError> {
        ffi::get_mic_volume()
    }

    fn set_mic_muted(&self, muted: bool) -> Result<bool, AgentError> {
        ffi::set_mic_muted(muted)
    }

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>, AgentError> {
        Ok(Vec::new())
    }

    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceInfo>, AgentError> {
        ffi::list_audio_devices()
    }

    fn show_notification(&self, title: &str, body: &str) -> Result<(), AgentError> {
        let args = osascript_notification_args(title, body);
        Command::new("/usr/bin/osascript")
            .args(&args)
            .spawn()
            .map_err(|err| {
                AgentError::Platform(format!("failed spawning /usr/bin/osascript: {err}"))
            })?;
        Ok(())
    }

    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: "macOS now-playing metadata requires MediaRemote/player integration".to_owned(),
        })
    }

    fn launch_app(&self, app: &ApprovedApp) -> Result<(), AgentError> {
        let args = build_open_app_args(app)?;
        let mut cmd = Command::new("/usr/bin/open");
        cmd.args(&args);
        if let Some(dir) = &app.working_dir {
            cmd.current_dir(dir);
        }
        cmd.spawn().map_err(|err| {
            AgentError::Platform(format!(
                "failed to launch approved app `{}` via /usr/bin/open: {err}",
                app.id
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
        Command::new("/bin/sh")
            .args(["-c", command])
            .spawn()
            .map_err(|err| {
                AgentError::Platform(format!("failed to execute shell command: {err}"))
            })?;
        Ok(())
    }

    fn collect_stats(&self) -> Result<HostStats, AgentError> {
        let locked = ffi::is_desktop_locked();
        let mut stats = self.sysinfo.collect(locked)?;
        stats.mic_muted = ffi::get_mic_muted_strict();
        if let Some(fg) = ffi::foreground_app() {
            stats.foreground_app = Some(fg.process_name);
            stats.foreground_title = fg.window_title;
        }
        Ok(stats)
    }

    fn idle_ms(&self) -> Result<u64, AgentError> {
        ffi::idle_ms()
    }

    fn foreground_app(&self) -> Result<Option<ForegroundAppInfo>, AgentError> {
        Ok(ffi::foreground_app())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn test_app(target: &str, args: &[&str]) -> ApprovedApp {
        ApprovedApp {
            id: "test-app".to_owned(),
            name: "Test App".to_owned(),
            executable: PathBuf::from(target),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            working_dir: None,
        }
    }

    #[test]
    fn physical_key_to_macos_vk_covers_letters_digits_fn_nav_and_specials() {
        // Letters
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::KeyA), Some(0x00));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::KeyS), Some(0x01));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::KeyC), Some(0x08));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::KeyV), Some(0x09));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::KeyM), Some(0x2E));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::KeyZ), Some(0x06));

        // Digits
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit1), Some(0x12));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit5), Some(0x17));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit0), Some(0x1D));

        // Function keys F1..=F20
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F1), Some(0x7A));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F5), Some(0x60));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F12), Some(0x6F));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F13), Some(0x69));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F20), Some(0x5A));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F21), None);

        // Editing & Navigation
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Enter), Some(0x24));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Tab), Some(0x30));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Space), Some(0x31));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Backspace), Some(0x33));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Escape), Some(0x35));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Home), Some(0x73));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::PageUp), Some(0x74));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Delete), Some(0x75));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::End), Some(0x77));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::PageDown), Some(0x79));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::ArrowLeft), Some(0x7B));
        assert_eq!(
            physical_key_to_macos_vk(PhysicalKey::ArrowRight),
            Some(0x7C)
        );
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::ArrowDown), Some(0x7D));
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::ArrowUp), Some(0x7E));

        // Media transport keys are handled via NX_KEYTYPE_*, not raw virtual keycodes
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::MediaPlayPause), None);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::MediaNextTrack), None);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::MediaPrevTrack), None);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::MediaStop), None);

        // Ensure all 26 letters and 10 digits have distinct keycodes
        let mut seen = std::collections::HashSet::new();
        for pk in [
            PhysicalKey::KeyA,
            PhysicalKey::KeyB,
            PhysicalKey::KeyC,
            PhysicalKey::KeyD,
            PhysicalKey::KeyE,
            PhysicalKey::KeyF,
            PhysicalKey::KeyG,
            PhysicalKey::KeyH,
            PhysicalKey::KeyI,
            PhysicalKey::KeyJ,
            PhysicalKey::KeyK,
            PhysicalKey::KeyL,
            PhysicalKey::KeyM,
            PhysicalKey::KeyN,
            PhysicalKey::KeyO,
            PhysicalKey::KeyP,
            PhysicalKey::KeyQ,
            PhysicalKey::KeyR,
            PhysicalKey::KeyS,
            PhysicalKey::KeyT,
            PhysicalKey::KeyU,
            PhysicalKey::KeyV,
            PhysicalKey::KeyW,
            PhysicalKey::KeyX,
            PhysicalKey::KeyY,
            PhysicalKey::KeyZ,
            PhysicalKey::Digit0,
            PhysicalKey::Digit1,
            PhysicalKey::Digit2,
            PhysicalKey::Digit3,
            PhysicalKey::Digit4,
            PhysicalKey::Digit5,
            PhysicalKey::Digit6,
            PhysicalKey::Digit7,
            PhysicalKey::Digit8,
            PhysicalKey::Digit9,
        ] {
            let vk = physical_key_to_macos_vk(pk).expect("letter/digit must map to macOS vk");
            assert!(seen.insert(vk), "duplicate macOS vk 0x{vk:02x} for {pk:?}");
        }
    }

    #[test]
    fn modifiers_to_cg_flags_resolves_mod_to_command_and_combines_flags() {
        assert_eq!(modifiers_to_cg_flags(&[]), 0);
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Mod]),
            CG_EVENT_FLAG_COMMAND
        );
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Meta]),
            CG_EVENT_FLAG_COMMAND
        );
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Shift]),
            CG_EVENT_FLAG_SHIFT
        );
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Ctrl]),
            CG_EVENT_FLAG_CONTROL
        );
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Alt]),
            CG_EVENT_FLAG_ALTERNATE
        );
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Mod, Modifier::Shift, Modifier::Alt]),
            CG_EVENT_FLAG_COMMAND | CG_EVENT_FLAG_SHIFT | CG_EVENT_FLAG_ALTERNATE
        );
        // Duplicate alias (`Mod` + `Meta`) stays idempotent.
        assert_eq!(
            modifiers_to_cg_flags(&[Modifier::Mod, Modifier::Meta]),
            CG_EVENT_FLAG_COMMAND
        );
    }

    #[test]
    fn coreaudio_scalar_and_permille_conversions_clamp_and_round() {
        assert_eq!(scalar_to_permille(0.0), 0);
        assert_eq!(scalar_to_permille(0.5), 500);
        assert_eq!(scalar_to_permille(0.3456), 346);
        assert_eq!(scalar_to_permille(1.0), 1000);
        assert_eq!(scalar_to_permille(-0.25), 0);
        assert_eq!(scalar_to_permille(1.75), 1000);
        assert_eq!(scalar_to_permille(f32::NAN), 0);
        assert_eq!(scalar_to_permille(f32::INFINITY), 0);
        assert_eq!(scalar_to_permille(f32::NEG_INFINITY), 0);

        assert!((permille_to_scalar(0) - 0.0).abs() < f32::EPSILON);
        assert!((permille_to_scalar(500) - 0.5).abs() < f32::EPSILON);
        assert!((permille_to_scalar(1000) - 1.0).abs() < f32::EPSILON);
        assert!((permille_to_scalar(2500) - 1.0).abs() < f32::EPSILON);

        assert_eq!(step_permille(0.5, 100).expect("step up"), 600);
        assert_eq!(step_permille(0.05, -200).expect("clamp low"), 0);
        assert_eq!(step_permille(0.95, 200).expect("clamp high"), 1000);
        assert!(step_permille(f32::NAN, 50).is_err());

        // Verify CoreAudio FourCC encodings match Apple AudioHardware headers.
        assert_eq!(fourcc(*b"dOut"), 0x644F_7574);
        assert_eq!(fourcc(*b"dIn "), 0x6449_6E20);
        assert_eq!(fourcc(*b"dev#"), 0x6465_7623);
        assert_eq!(fourcc(*b"vmvc"), 0x766D_7663);
        assert_eq!(fourcc(*b"volm"), 0x766F_6C6D);
        assert_eq!(fourcc(*b"mute"), 0x6D75_7465);
        assert_eq!(fourcc(*b"stm#"), 0x7374_6D23);
        assert_eq!(fourcc(*b"lnam"), 0x6C6E_616D);
    }

    #[test]
    fn build_open_app_args_handles_bundle_ids_paths_names_and_urls_safely() {
        assert_eq!(
            build_open_app_args(&test_app("com.apple.Terminal", &[])).expect("bundle id"),
            vec!["-b", "com.apple.Terminal"]
        );
        assert_eq!(
            build_open_app_args(&test_app("bundle:com.spotify.client", &[])).expect("bundle:"),
            vec!["-b", "com.spotify.client"]
        );
        assert_eq!(
            build_open_app_args(&test_app("/Applications/Visual Studio Code.app", &[]))
                .expect(".app path"),
            vec!["-a", "/Applications/Visual Studio Code.app"]
        );
        assert_eq!(
            build_open_app_args(&test_app("My.App.app", &[])).expect("dotted .app name"),
            vec!["-a", "My.App.app"]
        );
        assert_eq!(
            build_open_app_args(&test_app("OBS", &["--startreplaybuffer"]))
                .expect("app name + arg"),
            vec!["-a", "OBS", "--args", "--startreplaybuffer"]
        );
        assert_eq!(
            build_open_app_args(&test_app("https://example.com/path?a=1", &[])).expect("https url"),
            vec!["https://example.com/path?a=1"]
        );
        assert_eq!(
            build_open_app_args(&test_app("spotify:playlist:123", &[])).expect("spotify uri"),
            vec!["spotify:playlist:123"]
        );

        // Reject option injection, empty targets, control chars, invalid bundle IDs, and unsafe URLs.
        assert!(build_open_app_args(&test_app("", &[])).is_err());
        assert!(build_open_app_args(&test_app("-g", &[])).is_err());
        assert!(build_open_app_args(&test_app("--env=FOO=1", &[])).is_err());
        assert!(build_open_app_args(&test_app("bundle:not a bundle", &[])).is_err());
        assert!(build_open_app_args(&test_app("bundle:-bad.id", &[])).is_err());
        assert!(build_open_app_args(&test_app("Safari\n--args", &[])).is_err());
        assert!(build_open_app_args(&test_app("Safari", &["ok\0bad"])).is_err());
        let file_err =
            build_open_app_args(&test_app("file:///etc/passwd", &[])).expect_err("block file://");
        assert!(matches!(
            file_err,
            AgentError::PermissionDenied {
                capability: Capability::ApprovedAppLaunch,
                ..
            }
        ));
        assert!(build_open_app_args(&test_app("javascript:alert(1)", &[])).is_err());
    }

    #[test]
    fn sanitize_macos_text_strips_controls_and_truncates_utf8_boundaries() {
        assert_eq!(sanitize_macos_text("", 64), None);
        assert_eq!(sanitize_macos_text("  \t\r\n  ", 64), None);
        assert_eq!(
            sanitize_macos_text("  Terminal\u{0000}\n\u{0007} Window  ", 64),
            Some("Terminal Window".to_owned())
        );
        // Multi-byte UTF-8 truncation never splits a codepoint.
        assert_eq!(sanitize_macos_text("éééé", 5), Some("éé".to_owned()));
        assert_eq!(sanitize_macos_text("🎵", 2), None);
        assert_eq!(sanitize_macos_text("🎵", 4), Some("🎵".to_owned()));
    }

    #[test]
    fn osascript_notification_args_never_interpolate_title_or_body() {
        let hostile_title = "-e \" & (do shell script \"id\") & \"";
        let hostile_body = "line1\n\"quoted\"\u{0007}";
        let args = osascript_notification_args(hostile_title, hostile_body);
        assert_eq!(args.len(), 5);
        assert_eq!(args[0], "-e");
        assert_eq!(args[1], NOTIFICATION_APPLESCRIPT);
        assert_eq!(args[2], "--");
        assert_eq!(args[3], hostile_title);
        assert_eq!(args[4], "line1\"quoted\"");
        // Verify the script body itself never contains user data.
        assert!(!args[1].contains("shell script"));
        assert!(!args[1].contains("quoted"));

        let empty_args = osascript_notification_args("   ", "\n\t");
        assert_eq!(empty_args[3], "OpenPlaten");
        assert_eq!(empty_args[4], "");
    }

    #[test]
    fn accessibility_helper_matches_current_target_os() {
        #[cfg(target_os = "macos")]
        assert!(is_accessibility_trusted().is_some());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(is_accessibility_trusted(), None);
    }
}
