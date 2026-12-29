//! Typed OS-agent actions, hotkey specifications, and immutable interaction context.
//!
//! Matches `docs/ARCHITECTURE.md` §2.4 (immutable `ActionContext`) and §6.1
//! (physical scancodes vs. logical keys + cross-platform `Mod` alias).

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum valid volume value on the `0..=1000` per-mille scale.
pub const MAX_VOLUME_LEVEL: u16 = 1000;

/// Maximum raw thumbnail byte size accepted from OS media transport metadata (512 KiB).
pub const MAX_NOW_PLAYING_THUMBNAIL_BYTES: usize = 512 * 1024;

/// Target operating system for platform-specific key/modifier resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetOs {
    /// Microsoft Windows.
    Windows,
    /// Apple macOS.
    MacOs,
    /// Linux (X11 / Wayland).
    Linux,
}

impl TargetOs {
    /// Returns the operating system this binary was compiled for.
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }
}

impl Default for TargetOs {
    fn default() -> Self {
        Self::current()
    }
}

/// Keyboard modifier, including the cross-platform `Mod` alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    /// Control key (`Ctrl`).
    Ctrl,
    /// Shift key.
    Shift,
    /// Alt / Option key.
    Alt,
    /// Meta / Windows / Command / Super key.
    Meta,
    /// Cross-platform primary command modifier:
    /// resolves to [`ResolvedModifier::Meta`] (Cmd) on macOS,
    /// and [`ResolvedModifier::Ctrl`] on Windows and Linux.
    Mod,
}

/// Concrete modifier after resolving [`Modifier::Mod`] for a target OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedModifier {
    /// Control key.
    Ctrl,
    /// Shift key.
    Shift,
    /// Alt / Option key.
    Alt,
    /// Meta / Windows / Command / Super key.
    Meta,
}

impl Modifier {
    /// Resolves this modifier for the given target OS.
    #[must_use]
    pub const fn resolve(self, os: TargetOs) -> ResolvedModifier {
        match self {
            Self::Ctrl => ResolvedModifier::Ctrl,
            Self::Shift => ResolvedModifier::Shift,
            Self::Alt => ResolvedModifier::Alt,
            Self::Meta => ResolvedModifier::Meta,
            Self::Mod => match os {
                TargetOs::MacOs => ResolvedModifier::Meta,
                TargetOs::Windows | TargetOs::Linux => ResolvedModifier::Ctrl,
            },
        }
    }

    /// Resolves this modifier directly to its left-hand [`PhysicalKey`].
    #[must_use]
    pub const fn to_physical_key(self, os: TargetOs) -> PhysicalKey {
        self.resolve(os).to_physical_key()
    }
}

impl ResolvedModifier {
    /// Maps a resolved modifier to its canonical left-hand [`PhysicalKey`].
    #[must_use]
    pub const fn to_physical_key(self) -> PhysicalKey {
        match self {
            Self::Ctrl => PhysicalKey::LeftControl,
            Self::Shift => PhysicalKey::LeftShift,
            Self::Alt => PhysicalKey::LeftAlt,
            Self::Meta => PhysicalKey::LeftMeta,
        }
    }
}

/// PC AT Set 1 hardware scancode representation used by Win32 `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowsScancode {
    /// Make scancode value passed in `KEYBDINPUT::wScan`.
    pub scan: u16,
    /// Whether `KEYEVENTF_EXTENDEDKEY` (`0xE0` prefix) must be set.
    pub extended: bool,
}

impl WindowsScancode {
    /// Creates a non-extended Set 1 scancode.
    #[must_use]
    pub const fn standard(scan: u16) -> Self {
        Self {
            scan,
            extended: false,
        }
    }

    /// Creates an extended (`0xE0`-prefixed) Set 1 scancode.
    #[must_use]
    pub const fn extended(scan: u16) -> Self {
        Self {
            scan,
            extended: true,
        }
    }
}

/// Layout-independent physical key position (USB HID / W3C `KeyboardEvent.code` semantics).
///
/// Preferred over logical characters for games and cross-layout shortcuts because
/// Windows `SendInput` injects physical keys using `KEYEVENTF_SCANCODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalKey {
    // Letters (ANSI physical positions)
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,

    // Top-row digits
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,

    // Function keys
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,

    // Editing & navigation
    Escape,
    Tab,
    CapsLock,
    Space,
    Enter,
    Backspace,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    PrintScreen,
    ScrollLock,
    Pause,

    // Punctuation (US ANSI physical positions)
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Backquote,
    Comma,
    Period,
    Slash,

    // Numpad
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadDivide,
    NumpadMultiply,
    NumpadSubtract,
    NumpadAdd,
    NumpadEnter,
    NumpadDecimal,

    // Modifiers
    LeftControl,
    RightControl,
    LeftShift,
    RightShift,
    LeftAlt,
    RightAlt,
    LeftMeta,
    RightMeta,

    // Media / volume keys
    MediaPlayPause,
    MediaStop,
    MediaNextTrack,
    MediaPrevTrack,
    AudioVolumeMute,
    AudioVolumeDown,
    AudioVolumeUp,

    /// Escape hatch for explicit platform scancodes not enumerated above.
    RawScancode {
        code: u16,
        extended: bool,
    },
}

impl PhysicalKey {
    /// Returns `true` if this physical key is a keyboard modifier.
    #[must_use]
    pub const fn is_modifier(self) -> bool {
        matches!(
            self,
            Self::LeftControl
                | Self::RightControl
                | Self::LeftShift
                | Self::RightShift
                | Self::LeftAlt
                | Self::RightAlt
                | Self::LeftMeta
                | Self::RightMeta
        )
    }

    /// Maps this physical key to a Win32 PC AT Set 1 hardware scancode.
    ///
    /// Returns `None` for dedicated media/volume keys that should be emitted via
    /// [`Self::to_windows_media_vk`] instead of a raw Set 1 scancode.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub const fn to_windows_scancode(self) -> Option<WindowsScancode> {
        let code = match self {
            // Row 0
            Self::Escape => WindowsScancode::standard(0x01),
            Self::F1 => WindowsScancode::standard(0x3B),
            Self::F2 => WindowsScancode::standard(0x3C),
            Self::F3 => WindowsScancode::standard(0x3D),
            Self::F4 => WindowsScancode::standard(0x3E),
            Self::F5 => WindowsScancode::standard(0x3F),
            Self::F6 => WindowsScancode::standard(0x40),
            Self::F7 => WindowsScancode::standard(0x41),
            Self::F8 => WindowsScancode::standard(0x42),
            Self::F9 => WindowsScancode::standard(0x43),
            Self::F10 => WindowsScancode::standard(0x44),
            Self::F11 => WindowsScancode::standard(0x57),
            Self::F12 => WindowsScancode::standard(0x58),
            Self::F13 => WindowsScancode::standard(0x64),
            Self::F14 => WindowsScancode::standard(0x65),
            Self::F15 => WindowsScancode::standard(0x66),
            Self::F16 => WindowsScancode::standard(0x67),
            Self::F17 => WindowsScancode::standard(0x68),
            Self::F18 => WindowsScancode::standard(0x69),
            Self::F19 => WindowsScancode::standard(0x6A),
            Self::F20 => WindowsScancode::standard(0x6B),
            Self::F21 => WindowsScancode::standard(0x6C),
            Self::F22 => WindowsScancode::standard(0x6D),
            Self::F23 => WindowsScancode::standard(0x6E),
            Self::F24 => WindowsScancode::standard(0x76),

            // Row 1
            Self::Backquote => WindowsScancode::standard(0x29),
            Self::Digit1 => WindowsScancode::standard(0x02),
            Self::Digit2 => WindowsScancode::standard(0x03),
            Self::Digit3 => WindowsScancode::standard(0x04),
            Self::Digit4 => WindowsScancode::standard(0x05),
            Self::Digit5 => WindowsScancode::standard(0x06),
            Self::Digit6 => WindowsScancode::standard(0x07),
            Self::Digit7 => WindowsScancode::standard(0x08),
            Self::Digit8 => WindowsScancode::standard(0x09),
            Self::Digit9 => WindowsScancode::standard(0x0A),
            Self::Digit0 => WindowsScancode::standard(0x0B),
            Self::Minus => WindowsScancode::standard(0x0C),
            Self::Equal => WindowsScancode::standard(0x0D),
            Self::Backspace => WindowsScancode::standard(0x0E),

            // Row 2
            Self::Tab => WindowsScancode::standard(0x0F),
            Self::KeyQ => WindowsScancode::standard(0x10),
            Self::KeyW => WindowsScancode::standard(0x11),
            Self::KeyE => WindowsScancode::standard(0x12),
            Self::KeyR => WindowsScancode::standard(0x13),
            Self::KeyT => WindowsScancode::standard(0x14),
            Self::KeyY => WindowsScancode::standard(0x15),
            Self::KeyU => WindowsScancode::standard(0x16),
            Self::KeyI => WindowsScancode::standard(0x17),
            Self::KeyO => WindowsScancode::standard(0x18),
            Self::KeyP => WindowsScancode::standard(0x19),
            Self::BracketLeft => WindowsScancode::standard(0x1A),
            Self::BracketRight => WindowsScancode::standard(0x1B),
            Self::Backslash => WindowsScancode::standard(0x2B),

            // Row 3
            Self::CapsLock => WindowsScancode::standard(0x3A),
            Self::KeyA => WindowsScancode::standard(0x1E),
            Self::KeyS => WindowsScancode::standard(0x1F),
            Self::KeyD => WindowsScancode::standard(0x20),
            Self::KeyF => WindowsScancode::standard(0x21),
            Self::KeyG => WindowsScancode::standard(0x22),
            Self::KeyH => WindowsScancode::standard(0x23),
            Self::KeyJ => WindowsScancode::standard(0x24),
            Self::KeyK => WindowsScancode::standard(0x25),
            Self::KeyL => WindowsScancode::standard(0x26),
            Self::Semicolon => WindowsScancode::standard(0x27),
            Self::Quote => WindowsScancode::standard(0x28),
            Self::Enter => WindowsScancode::standard(0x1C),

            // Row 4
            Self::LeftShift => WindowsScancode::standard(0x2A),
            Self::KeyZ => WindowsScancode::standard(0x2C),
            Self::KeyX => WindowsScancode::standard(0x2D),
            Self::KeyC => WindowsScancode::standard(0x2E),
            Self::KeyV => WindowsScancode::standard(0x2F),
            Self::KeyB => WindowsScancode::standard(0x30),
            Self::KeyN => WindowsScancode::standard(0x31),
            Self::KeyM => WindowsScancode::standard(0x32),
            Self::Comma => WindowsScancode::standard(0x33),
            Self::Period => WindowsScancode::standard(0x34),
            Self::Slash => WindowsScancode::standard(0x35),
            Self::RightShift => WindowsScancode::standard(0x36),

            // Row 5 (Modifiers & Space)
            Self::LeftControl => WindowsScancode::standard(0x1D),
            Self::LeftMeta => WindowsScancode::extended(0x5B),
            Self::LeftAlt => WindowsScancode::standard(0x38),
            Self::Space => WindowsScancode::standard(0x39),
            Self::RightAlt => WindowsScancode::extended(0x38),
            Self::RightMeta => WindowsScancode::extended(0x5C),
            Self::RightControl => WindowsScancode::extended(0x1D),

            // Navigation cluster
            Self::PrintScreen => WindowsScancode::extended(0x37),
            Self::ScrollLock => WindowsScancode::standard(0x46),
            Self::Pause => WindowsScancode::standard(0x45),
            Self::Insert => WindowsScancode::extended(0x52),
            Self::Home => WindowsScancode::extended(0x47),
            Self::PageUp => WindowsScancode::extended(0x49),
            Self::Delete => WindowsScancode::extended(0x53),
            Self::End => WindowsScancode::extended(0x4F),
            Self::PageDown => WindowsScancode::extended(0x51),
            Self::ArrowUp => WindowsScancode::extended(0x48),
            Self::ArrowLeft => WindowsScancode::extended(0x4B),
            Self::ArrowDown => WindowsScancode::extended(0x50),
            Self::ArrowRight => WindowsScancode::extended(0x4D),

            // Numpad
            Self::NumLock => WindowsScancode::extended(0x45),
            Self::NumpadDivide => WindowsScancode::extended(0x35),
            Self::NumpadMultiply => WindowsScancode::standard(0x37),
            Self::NumpadSubtract => WindowsScancode::standard(0x4A),
            Self::NumpadAdd => WindowsScancode::standard(0x4E),
            Self::NumpadEnter => WindowsScancode::extended(0x1C),
            Self::NumpadDecimal => WindowsScancode::standard(0x53),
            Self::Numpad0 => WindowsScancode::standard(0x52),
            Self::Numpad1 => WindowsScancode::standard(0x4F),
            Self::Numpad2 => WindowsScancode::standard(0x50),
            Self::Numpad3 => WindowsScancode::standard(0x51),
            Self::Numpad4 => WindowsScancode::standard(0x4B),
            Self::Numpad5 => WindowsScancode::standard(0x4C),
            Self::Numpad6 => WindowsScancode::standard(0x4D),
            Self::Numpad7 => WindowsScancode::standard(0x47),
            Self::Numpad8 => WindowsScancode::standard(0x48),
            Self::Numpad9 => WindowsScancode::standard(0x49),

            // Media keys use Win32 VK_MEDIA_* / VK_VOLUME_*
            Self::MediaPlayPause
            | Self::MediaStop
            | Self::MediaNextTrack
            | Self::MediaPrevTrack
            | Self::AudioVolumeMute
            | Self::AudioVolumeDown
            | Self::AudioVolumeUp => return None,

            Self::RawScancode { code, extended } => WindowsScancode {
                scan: code,
                extended,
            },
        };
        Some(code)
    }

    /// Maps media/volume [`PhysicalKey`] variants to Win32 `VK_MEDIA_*` / `VK_VOLUME_*` codes.
    #[must_use]
    pub const fn to_windows_media_vk(self) -> Option<u16> {
        match self {
            Self::AudioVolumeMute => Some(0xAD),
            Self::AudioVolumeDown => Some(0xAE),
            Self::AudioVolumeUp => Some(0xAF),
            Self::MediaNextTrack => Some(0xB0),
            Self::MediaPrevTrack => Some(0xB1),
            Self::MediaStop => Some(0xB2),
            Self::MediaPlayPause => Some(0xB3),
            _ => None,
        }
    }
}

/// Named non-character logical keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedLogicalKey {
    Escape,
    Tab,
    Enter,
    Backspace,
    Space,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
}

impl NamedLogicalKey {
    /// Maps a named logical key to its corresponding physical key.
    #[must_use]
    pub const fn to_physical_key(self) -> PhysicalKey {
        match self {
            Self::Escape => PhysicalKey::Escape,
            Self::Tab => PhysicalKey::Tab,
            Self::Enter => PhysicalKey::Enter,
            Self::Backspace => PhysicalKey::Backspace,
            Self::Space => PhysicalKey::Space,
            Self::Insert => PhysicalKey::Insert,
            Self::Delete => PhysicalKey::Delete,
            Self::Home => PhysicalKey::Home,
            Self::End => PhysicalKey::End,
            Self::PageUp => PhysicalKey::PageUp,
            Self::PageDown => PhysicalKey::PageDown,
            Self::ArrowUp => PhysicalKey::ArrowUp,
            Self::ArrowDown => PhysicalKey::ArrowDown,
            Self::ArrowLeft => PhysicalKey::ArrowLeft,
            Self::ArrowRight => PhysicalKey::ArrowRight,
            Self::F1 => PhysicalKey::F1,
            Self::F2 => PhysicalKey::F2,
            Self::F3 => PhysicalKey::F3,
            Self::F4 => PhysicalKey::F4,
            Self::F5 => PhysicalKey::F5,
            Self::F6 => PhysicalKey::F6,
            Self::F7 => PhysicalKey::F7,
            Self::F8 => PhysicalKey::F8,
            Self::F9 => PhysicalKey::F9,
            Self::F10 => PhysicalKey::F10,
            Self::F11 => PhysicalKey::F11,
            Self::F12 => PhysicalKey::F12,
            Self::F13 => PhysicalKey::F13,
            Self::F14 => PhysicalKey::F14,
            Self::F15 => PhysicalKey::F15,
            Self::F16 => PhysicalKey::F16,
            Self::F17 => PhysicalKey::F17,
            Self::F18 => PhysicalKey::F18,
            Self::F19 => PhysicalKey::F19,
            Self::F20 => PhysicalKey::F20,
            Self::F21 => PhysicalKey::F21,
            Self::F22 => PhysicalKey::F22,
            Self::F23 => PhysicalKey::F23,
            Self::F24 => PhysicalKey::F24,
        }
    }
}

/// Layout-dependent logical key (resolved using the host's active keyboard layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogicalKey {
    /// A single Unicode character (e.g. `'c'`, `'/'`).
    Char(char),
    /// A layout-independent named key (e.g. `Enter`, `F13`).
    Named(NamedLogicalKey),
}

/// Explicit union separating physical scancode keys from logical keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    /// Physical hardware scancode position (preferred for games & cross-layout shortcuts).
    Physical(PhysicalKey),
    /// Logical character or named key (resolved against active keyboard layout).
    Logical(LogicalKey),
}

impl KeyCode {
    /// Returns `true` if this key code represents a keyboard modifier.
    #[must_use]
    pub const fn is_modifier(self) -> bool {
        match self {
            Self::Physical(pk) => pk.is_modifier(),
            Self::Logical(_) => false,
        }
    }

    /// Canonicalizes layout-independent named logical keys (`Logical(Named(n))`) to
    /// their corresponding `Physical` key so refcounting and deduplication treat them identically.
    #[must_use]
    pub const fn canonicalize(self) -> Self {
        match self {
            Self::Logical(LogicalKey::Named(named)) => Self::Physical(named.to_physical_key()),
            other => other,
        }
    }
}

impl From<PhysicalKey> for KeyCode {
    fn from(value: PhysicalKey) -> Self {
        Self::Physical(value)
    }
}

impl From<LogicalKey> for KeyCode {
    fn from(value: LogicalKey) -> Self {
        Self::Logical(value)
    }
}

/// Declarative hotkey specification separating physical/logical key and modifiers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HotkeySpec {
    /// Primary key (physical scancode or logical key).
    pub key: KeyCode,
    /// Modifier keys (may contain [`Modifier::Mod`]).
    #[serde(default)]
    pub mods: Vec<Modifier>,
}

impl HotkeySpec {
    /// Creates a physical-scancode hotkey specification.
    #[must_use]
    pub fn physical(key: PhysicalKey, mods: impl IntoIterator<Item = Modifier>) -> Self {
        Self {
            key: KeyCode::Physical(key),
            mods: mods.into_iter().collect(),
        }
    }

    /// Creates a logical-character hotkey specification.
    #[must_use]
    pub fn logical_char(ch: char, mods: impl IntoIterator<Item = Modifier>) -> Self {
        Self {
            key: KeyCode::Logical(LogicalKey::Char(ch)),
            mods: mods.into_iter().collect(),
        }
    }

    /// Creates a logical-named hotkey specification.
    #[must_use]
    pub fn logical_named(key: NamedLogicalKey, mods: impl IntoIterator<Item = Modifier>) -> Self {
        Self {
            key: KeyCode::Logical(LogicalKey::Named(key)),
            mods: mods.into_iter().collect(),
        }
    }

    /// Resolves modifiers for `os`, deduplicating aliases (e.g. `Mod` + `Ctrl` on Windows).
    #[must_use]
    pub fn resolve_modifiers(&self, os: TargetOs) -> Vec<PhysicalKey> {
        resolve_modifiers(&self.mods, os)
    }

    /// Expands this hotkey into the ordered press sequence (modifiers first, then key).
    #[must_use]
    pub fn resolve_key_sequence(&self, os: TargetOs) -> Vec<KeyCode> {
        let mut seq: Vec<KeyCode> = self
            .resolve_modifiers(os)
            .into_iter()
            .map(KeyCode::Physical)
            .collect();
        if !seq.contains(&self.key) {
            seq.push(self.key);
        }
        seq
    }
}

/// Resolves a slice of [`Modifier`]s into deduplicated [`PhysicalKey`]s for `os`.
#[must_use]
pub fn resolve_modifiers(mods: &[Modifier], os: TargetOs) -> Vec<PhysicalKey> {
    let mut resolved = Vec::with_capacity(mods.len());
    for modifier in mods {
        let pk = modifier.to_physical_key(os);
        if !resolved.contains(&pk) {
            resolved.push(pk);
        }
    }
    resolved
}

/// Whether a hotkey should be tapped (down + up) or held under a tracked lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyMode {
    /// Press down and immediately release in reverse order.
    Tap,
    /// Press down and bind to an active key lease so keys cannot get stuck.
    Press {
        /// Unique lease identifier used for subsequent [`AgentCommand::KeyRelease`].
        lease_id: Uuid,
        /// Optional hold TTL in milliseconds (clamped by the Agent's maximum hold TTL).
        ttl_ms: Option<u64>,
    },
}

/// Media transport commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCmd {
    /// Toggle play/pause (`VK_MEDIA_PLAY_PAUSE`).
    PlayPause,
    /// Explicit non-toggle play (requires SMTC/MPRIS; never silently downgraded to toggle).
    Play,
    /// Explicit non-toggle pause (requires SMTC/MPRIS; never silently downgraded to toggle).
    Pause,
    /// Stop media playback (`VK_MEDIA_STOP`).
    Stop,
    /// Next track (`VK_MEDIA_NEXT_TRACK`).
    Next,
    /// Previous track (`VK_MEDIA_PREV_TRACK`).
    Previous,
    /// Toggle system output mute (`VK_VOLUME_MUTE`).
    MuteToggle,
    /// Toggle default microphone (capture endpoint) mute via OS audio API (e.g. WASAPI `eCapture`).
    MicMuteToggle,
}

/// Target audio endpoint or application for volume operations.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeTarget {
    /// Default system render endpoint (master volume).
    Master,
    /// Default system capture endpoint (microphone volume/mute).
    Mic,
    /// Per-application audio session matched by process/app name.
    App(String),
}

/// Active per-application OS audio session summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAppInfo {
    /// Normalized executable/application name (e.g. `"spotify.exe"`, `"discord"`).
    pub app_name: String,
    /// OS process identifier owning the audio session.
    pub pid: u32,
    /// Current session volume level on the `0..=1000` per-mille scale.
    pub level_0_to_1000: u16,
    /// Whether the session is currently muted.
    pub muted: bool,
}

/// Active OS audio endpoint device summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    /// Stable OS endpoint identifier.
    pub id: String,
    /// Human-readable device friendly name.
    pub name: String,
    /// Whether this device is the default console endpoint for its data flow.
    pub is_default: bool,
    /// `true` for capture (microphone) endpoints, `false` for render (output) endpoints.
    pub is_capture: bool,
}

/// Resulting audio volume state reported by a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeState {
    /// Current volume level on the `0..=1000` per-mille scale, if readable.
    pub level_0_to_1000: Option<u16>,
    /// Whether the target endpoint is muted, if readable.
    pub muted: Option<bool>,
}

/// Immutable interaction routing context captured at interaction start (`docs/ARCHITECTURE.md` §2.4).
///
/// Switching the Hub's `active_target` only affects *new* interactions; holds, releases,
/// and delayed sequence steps remain bound to this immutable context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionContext {
    /// Persistent identifier of the originating deck.
    pub deck_id: String,
    /// Unique identifier for this user interaction.
    pub interaction_id: Uuid,
    /// Committed scene revision active when the interaction started.
    pub scene_revision: u64,
    /// Target computer/agent identifier.
    pub target_id: String,
    /// Monotonic Hub↔Agent session identifier for stuck-key lease scoping.
    pub target_session: u64,
    /// Optional wall-clock execution deadline.
    pub deadline: Option<SystemTime>,
}

impl ActionContext {
    /// Returns `true` if `deadline` has already elapsed relative to `SystemTime::now()`.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(SystemTime::now())
    }

    /// Returns `true` if `deadline` has elapsed relative to `now`.
    #[must_use]
    pub fn is_expired_at(&self, now: SystemTime) -> bool {
        self.deadline.is_some_and(|deadline| now > deadline)
    }

    /// Returns the remaining time budget until `deadline`, or `Some(Duration::ZERO)` if elapsed.
    #[must_use]
    pub fn remaining_budget(&self) -> Option<Duration> {
        self.remaining_budget_at(SystemTime::now())
    }

    /// Returns the remaining time budget relative to `now`.
    #[must_use]
    pub fn remaining_budget_at(&self, now: SystemTime) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.duration_since(now).unwrap_or(Duration::ZERO))
    }
}

/// Typed commands dispatched from the Hub (or local standalone runner) to an OS Agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentCommand {
    /// Arbitrary hotkey injection (requires `Capability::ArbitraryKeyboard`, disabled by default).
    Hotkey {
        physical_or_logical: KeyCode,
        #[serde(default)]
        mods: Vec<Modifier>,
        press_or_tap: HotkeyMode,
    },
    /// Local-allowlisted named hotkey (requires `Capability::NamedHotkeys` + allowlist match).
    NamedHotkey {
        id: String,
        press_or_tap: HotkeyMode,
    },
    /// Hold one or more keys under a tracked lease (requires `Capability::ArbitraryKeyboard`).
    KeyHold {
        lease_id: Uuid,
        keys: Vec<KeyCode>,
        #[serde(default)]
        mods: Vec<Modifier>,
        ttl_ms: Option<u64>,
    },
    /// Release keys held by a specific `lease_id` (always permitted for stuck-key safety).
    KeyRelease { lease_id: Uuid },
    /// Emergency release of all currently held keys (always permitted for stuck-key safety).
    ReleaseAll,
    /// Arbitrary Unicode text injection (requires `Capability::ArbitraryText`, disabled by default).
    TypeText { text: String },
    /// Launch a locally allowlisted application (requires `Capability::ApprovedAppLaunch`).
    LaunchApp { id_or_name: String },
    /// Spawn an arbitrary executable without shell (requires `Capability::ArbitraryProcess`, disabled by default).
    RunProcess {
        executable: String,
        #[serde(default)]
        args: Vec<String>,
    },
    /// Execute a shell command string (requires `Capability::ShellExecution`, disabled by default).
    RunShell { command: String },
    /// Media transport control (requires `Capability::MediaControl`).
    Media(MediaCmd),
    /// Pin media queries and transport controls to a specific active media session
    /// (`None` = Auto / follow system current session; requires `Capability::MediaControl`).
    SelectMediaSource {
        #[serde(default)]
        source_id: Option<String>,
    },
    /// Set absolute volume on the `0..=1000` scale (requires `Capability::VolumeControl`).
    VolumeSet {
        target: VolumeTarget,
        level_0_to_1000: u16,
    },
    /// Adjust volume relatively on the `-1000..=1000` scale (requires `Capability::VolumeControl`).
    VolumeStep { target: VolumeTarget, delta: i16 },
    /// Read-only query of master audio volume scalar (`0..=1000`) and mute state
    /// (requires `Capability::HealthTelemetry`).
    GetMasterVolume,
    /// Read-only query of currently active OS media session & optional album art
    /// (permitted when `Capability::HealthTelemetry` or `Capability::MediaControl` is enabled).
    GetNowPlaying,
    /// Query host CPU/RAM/uptime telemetry (requires `Capability::HealthTelemetry`).
    GetStats,
    /// Query milliseconds since last local user keyboard/mouse input (requires `Capability::HealthTelemetry`).
    GetIdleMs,
    /// Query active foreground window metadata (requires `Capability::WindowMetadata`).
    GetForegroundApp,
}

/// Snapshot of host resource and health telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStats {
    /// Global CPU utilization percentage (`0.0..=100.0`).
    pub cpu_usage_percent: f32,
    /// Used physical memory in bytes.
    pub memory_used_bytes: u64,
    /// Total physical memory in bytes.
    pub memory_total_bytes: u64,
    /// System uptime in seconds.
    pub uptime_secs: u64,
    /// Hostname, if available.
    pub hostname: Option<String>,
    /// Operating system name/version, if available.
    pub os_name: Option<String>,
    /// Whether the interactive desktop session is currently locked.
    pub desktop_locked: bool,
    /// Whether the default capture (microphone) endpoint is currently muted, if readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_muted: Option<bool>,
    /// Sanitized active foreground application name (only exposed when `window_metadata` is enabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_app: Option<String>,
    /// Sanitized active foreground window title (only exposed when `window_metadata` is enabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_title: Option<String>,
}

/// Metadata describing the currently focused foreground window and owning process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundAppInfo {
    /// Process executable basename (e.g. `"Code.exe"`, `"obs64.exe"`).
    pub process_name: String,
    /// Full executable path, when accessible.
    pub executable_path: Option<String>,
    /// Window title, when accessible.
    pub window_title: Option<String>,
    /// OS process identifier.
    pub pid: u32,
}

/// Zero-dependency standard RFC 4648 base64 Serde codec for optional thumbnail bytes.
///
/// Reduces remote agent JSON wire overhead from ~3.6× (JSON number array) to ~1.33× and
/// rejects decoded payloads exceeding [`MAX_NOW_PLAYING_THUMBNAIL_BYTES`].
mod opt_bytes_base64 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    use super::MAX_NOW_PLAYING_THUMBNAIL_BYTES;

    const B64_ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    fn encode_base64(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        let (chunks, remainder) = input.as_chunks::<3>();
        for chunk in chunks {
            let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
            out.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize] as char);
            out.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize] as char);
            out.push(B64_ALPHABET[((n >> 6) & 0x3F) as usize] as char);
            out.push(B64_ALPHABET[(n & 0x3F) as usize] as char);
        }
        match remainder {
            [a] => {
                let n = u32::from(*a) << 16;
                out.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize] as char);
                out.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize] as char);
                out.push('=');
                out.push('=');
            }
            [a, b] => {
                let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
                out.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize] as char);
                out.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize] as char);
                out.push(B64_ALPHABET[((n >> 6) & 0x3F) as usize] as char);
                out.push('=');
            }
            _ => {}
        }
        out
    }

    const fn decode_sextet(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    fn decode_base64(input: &str) -> Result<Vec<u8>, &'static str> {
        let bytes = input.as_bytes();
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        if !bytes.len().is_multiple_of(4) {
            return Err("invalid base64 length");
        }
        let max_b64_len = MAX_NOW_PLAYING_THUMBNAIL_BYTES.div_ceil(3) * 4;
        if bytes.len() > max_b64_len {
            return Err("thumbnail base64 exceeds maximum allowed byte size");
        }
        let pad = if bytes.ends_with(b"==") {
            2
        } else {
            usize::from(bytes.ends_with(b"="))
        };
        let expected_len = (bytes.len() / 4) * 3 - pad;
        if expected_len > MAX_NOW_PLAYING_THUMBNAIL_BYTES {
            return Err("thumbnail decoded size exceeds maximum allowed byte size");
        }

        let mut out = Vec::with_capacity(expected_len);
        let (quads, _) = bytes.as_chunks::<4>();
        let total_quads = quads.len();
        for (idx, quad) in quads.iter().enumerate() {
            let is_last = idx + 1 == total_quads;
            let a = decode_sextet(quad[0]).ok_or("invalid base64 character")?;
            let b = decode_sextet(quad[1]).ok_or("invalid base64 character")?;
            if is_last && quad[2] == b'=' && quad[3] == b'=' {
                out.push((a << 2) | (b >> 4));
            } else if is_last && quad[3] == b'=' {
                let c = decode_sextet(quad[2]).ok_or("invalid base64 character")?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            } else {
                let c = decode_sextet(quad[2]).ok_or("invalid base64 character")?;
                let d = decode_sextet(quad[3]).ok_or("invalid base64 character")?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
        Ok(out)
    }

    #[allow(clippy::ref_option)]
    pub fn serialize<S>(value: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(bytes) => serializer.serialize_some(&encode_base64(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        match opt {
            None => Ok(None),
            Some(encoded) => decode_base64(&encoded).map(Some).map_err(D::Error::custom),
        }
    }
}

/// Lightweight summary of an active OS media session (SMTC / MPRIS / `MediaRemote`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSessionInfo {
    /// Stable identifier within the current session list (e.g. `"Spotify.exe"` or `"chrome.exe#1"`).
    pub source_id: String,
    /// Clean human-readable application label (e.g. `"Spotify"`, `"Tidal"`, `"Chrome"`).
    pub app_name: String,
    /// Current track title (empty if unavailable).
    pub title: String,
    /// Current track artist (empty if unavailable).
    pub artist: String,
    /// Whether this session is currently playing.
    pub is_playing: bool,
    /// Whether this session is the currently selected/displayed session.
    pub is_selected: bool,
}

/// Snapshot of the host's currently active media session (SMTC / MPRIS / `MediaRemote`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlayingInfo {
    /// Track title (empty if unavailable).
    pub title: String,
    /// Track artist (empty if unavailable).
    pub artist: String,
    /// Album title (empty if unavailable).
    pub album: String,
    /// Whether media playback is currently playing.
    pub is_playing: bool,
    /// Optional raw encoded album artwork bytes (JPEG/PNG/BMP, base64-encoded in JSON,
    /// capped at 512 KiB).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_bytes_base64"
    )]
    pub thumbnail_bytes: Option<Vec<u8>>,
    /// Current playback position in milliseconds (if reported by the media session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<u64>,
    /// Total track duration in milliseconds (if reported and > 0; `None` for live streams).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Stable source identifier of the currently displayed media session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    /// Clean human-readable application label for the currently displayed media session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    /// All active OS media sessions available for selection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<MediaSessionInfo>,
    /// Currently pinned media `source_id` (`None` = Auto / follow system current session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_source_id: Option<String>,
}

/// Typed result payload returned by [`crate::AgentExecutor::execute`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentResponse {
    /// Command succeeded with no data payload.
    Ack,
    /// Key hold lease was granted and keys are currently pressed.
    KeyLeaseGranted { lease_id: Uuid, expires_in_ms: u64 },
    /// Held keys were released.
    KeysReleased { count: usize },
    /// Resulting audio volume state.
    Volume(VolumeState),
    /// Currently playing OS media session metadata and optional artwork, if any.
    NowPlaying(Option<NowPlayingInfo>),
    /// Host telemetry snapshot.
    Stats(HostStats),
    /// Idle duration in milliseconds since last local user input.
    IdleMs(u64),
    /// Active foreground application metadata, or `None` if no window is focused.
    ForegroundApp(Option<ForegroundAppInfo>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_playing_backcompat_deserialization_and_multi_session_roundtrip() {
        let legacy_json = r#"{
            "title": "Midnight City",
            "artist": "M83",
            "album": "Hurry Up, We're Dreaming",
            "is_playing": true
        }"#;
        let legacy: NowPlayingInfo =
            serde_json::from_str(legacy_json).expect("legacy NowPlayingInfo must deserialize");
        assert_eq!(legacy.title, "Midnight City");
        assert_eq!(legacy.source_id, None);
        assert_eq!(legacy.source_app, None);
        assert_eq!(legacy.sessions, Vec::<MediaSessionInfo>::new());
        assert_eq!(legacy.selected_source_id, None);

        let full = NowPlayingInfo {
            title: "Starlight".to_owned(),
            artist: "Muse".to_owned(),
            album: "Black Holes".to_owned(),
            is_playing: true,
            thumbnail_bytes: None,
            position_ms: Some(15_000),
            duration_ms: Some(240_000),
            source_id: Some("chrome.exe#2".to_owned()),
            source_app: Some("Chrome".to_owned()),
            sessions: vec![
                MediaSessionInfo {
                    source_id: "Spotify.exe".to_owned(),
                    app_name: "Spotify".to_owned(),
                    title: "Track A".to_owned(),
                    artist: "Artist A".to_owned(),
                    is_playing: false,
                    is_selected: false,
                },
                MediaSessionInfo {
                    source_id: "chrome.exe#2".to_owned(),
                    app_name: "Chrome".to_owned(),
                    title: "Starlight".to_owned(),
                    artist: "Muse".to_owned(),
                    is_playing: true,
                    is_selected: true,
                },
            ],
            selected_source_id: Some("chrome.exe#2".to_owned()),
        };
        let encoded = serde_json::to_string(&full).expect("serialize full NowPlayingInfo");
        let decoded: NowPlayingInfo =
            serde_json::from_str(&encoded).expect("deserialize full NowPlayingInfo");
        assert_eq!(decoded, full);

        let select_cmd = AgentCommand::SelectMediaSource {
            source_id: Some("Spotify.exe".to_owned()),
        };
        let cmd_json = serde_json::to_string(&select_cmd).expect("serialize SelectMediaSource");
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&cmd_json).expect("roundtrip cmd"),
            select_cmd
        );

        let auto_cmd: AgentCommand =
            serde_json::from_str(r#"{"type":"select_media_source","data":{}}"#)
                .expect("auto SelectMediaSource with omitted source_id");
        assert_eq!(
            auto_cmd,
            AgentCommand::SelectMediaSource { source_id: None }
        );
    }
}
