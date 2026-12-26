//! Agent capabilities, local security policy (§7), and shared error taxonomy (§6.3).

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use openplaten_protocol::ProtoErrorCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::actions::HotkeySpec;

/// Default maximum UTF-8 byte length allowed for [`crate::AgentCommand::TypeText`].
pub const DEFAULT_MAX_TEXT_LEN: usize = 1024;

/// Granular capabilities advertised and locally enforced by an OS Agent (`docs/ARCHITECTURE.md` §7, §8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Basic host CPU/RAM/uptime and idle-time telemetry (allowed post-pairing).
    HealthTelemetry,
    /// Media transport control (play/pause, next, previous, stop, mute; explicit opt-in).
    MediaControl,
    /// Master or per-app audio volume control (explicit opt-in).
    VolumeControl,
    /// Foreground window/process metadata inspection (explicit opt-in).
    WindowMetadata,
    /// Launching applications explicitly present in the local allowlist.
    ApprovedAppLaunch,
    /// Invoking hotkeys explicitly present in the local named-hotkey allowlist.
    NamedHotkeys,
    /// Arbitrary keyboard/scancode injection (high privilege; DISABLED by default).
    ArbitraryKeyboard,
    /// Arbitrary text injection (high privilege; DISABLED by default).
    ArbitraryText,
    /// Spawning arbitrary executables without shell (high privilege; DISABLED by default).
    ArbitraryProcess,
    /// Executing arbitrary shell command strings (high privilege; DISABLED by default).
    ShellExecution,
}

impl Capability {
    /// All defined capabilities in canonical order.
    pub const ALL: [Self; 10] = [
        Self::HealthTelemetry,
        Self::MediaControl,
        Self::VolumeControl,
        Self::WindowMetadata,
        Self::ApprovedAppLaunch,
        Self::NamedHotkeys,
        Self::ArbitraryKeyboard,
        Self::ArbitraryText,
        Self::ArbitraryProcess,
        Self::ShellExecution,
    ];

    /// Canonical `snake_case` identifier for diagnostics, logs, and wire serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HealthTelemetry => "health_telemetry",
            Self::MediaControl => "media_control",
            Self::VolumeControl => "volume_control",
            Self::WindowMetadata => "window_metadata",
            Self::ApprovedAppLaunch => "approved_app_launch",
            Self::NamedHotkeys => "named_hotkeys",
            Self::ArbitraryKeyboard => "arbitrary_keyboard",
            Self::ArbitraryText => "arbitrary_text",
            Self::ArbitraryProcess => "arbitrary_process",
            Self::ShellExecution => "shell_execution",
        }
    }

    /// Returns `true` if this capability injects interactive input or spawns GUI/shell actions
    /// and must therefore be blocked while the interactive desktop session is locked.
    #[must_use]
    pub const fn requires_unlocked_desktop(self) -> bool {
        matches!(
            self,
            Self::MediaControl
                | Self::ApprovedAppLaunch
                | Self::NamedHotkeys
                | Self::ArbitraryKeyboard
                | Self::ArbitraryText
                | Self::ArbitraryProcess
                | Self::ShellExecution
        )
    }

    /// Returns `true` if this capability is classified as high-privilege and disabled by default.
    #[must_use]
    pub const fn is_high_privilege(self) -> bool {
        matches!(
            self,
            Self::ArbitraryKeyboard
                | Self::ArbitraryText
                | Self::ArbitraryProcess
                | Self::ShellExecution
        )
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Dynamic availability state reported per [`Capability`] (`docs/ARCHITECTURE.md` §8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    /// Supported by OS backend, permitted by local policy, and currently ready.
    Available,
    /// Not supported on this OS / desktop environment.
    Unsupported,
    /// Supported by OS, but OS-level permission (e.g. macOS Accessibility, Wayland Portal) is pending.
    PermissionRequired,
    /// Explicitly denied by local Agent security policy or OS permission settings.
    PermissionDenied,
    /// Temporarily unavailable (e.g. desktop is locked, audio endpoint disconnected).
    TemporarilyUnavailable,
}

/// Ordered map of capabilities to their current availability states.
pub type CapabilityMap = BTreeMap<Capability, CapabilityState>;

/// Locally approved application entry for [`Capability::ApprovedAppLaunch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedApp {
    /// Stable logical identifier (e.g. `"obs"`, `"terminal"`).
    pub id: String,
    /// Human-readable display name (e.g. `"OBS Studio"`).
    pub name: String,
    /// Absolute or resolvable executable path launched directly without a shell.
    pub executable: PathBuf,
    /// Fixed command-line arguments passed directly to the executable.
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional working directory for the spawned process.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
}

/// Agent-enforced local security policy (`docs/ARCHITECTURE.md` §7).
///
/// The Hub cannot override this policy; the Agent enforces it locally before invoking
/// any OS backend method.
///
/// # Default Posture
/// - `health_telemetry`: **enabled** (allowed post-pairing)
/// - `media_control`, `volume_control`, `window_metadata`: **disabled** (explicit opt-in)
/// - `approved_app_launch`, `named_hotkeys`: **disabled** with empty local allowlists
/// - `arbitrary_keyboard`, `arbitrary_text`, `arbitrary_process`, `shell_execution`: **disabled**
/// - `block_input_when_locked`: **enabled**
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct CapabilityPolicy {
    /// Allow basic CPU/RAM/uptime and idle telemetry (default: `true`).
    pub health_telemetry: bool,
    /// Allow media transport controls (default: `false`).
    pub media_control: bool,
    /// Allow master/per-app volume controls (default: `false`).
    pub volume_control: bool,
    /// Allow querying foreground window/process metadata (default: `false`).
    pub window_metadata: bool,
    /// Allow launching apps present in `approved_apps` (default: `false`).
    pub approved_app_launch: bool,
    /// Allow invoking hotkeys present in `named_hotkeys_allowlist` (default: `false`).
    pub named_hotkeys: bool,
    /// Allow arbitrary keyboard/scancode injection (default: `false`).
    pub arbitrary_keyboard: bool,
    /// Allow arbitrary Unicode text injection (default: `false`).
    pub arbitrary_text: bool,
    /// Allow spawning arbitrary executables without shell (default: `false`).
    pub arbitrary_process: bool,
    /// Allow executing arbitrary shell commands (default: `false`).
    pub shell_execution: bool,
    /// Block interactive input injection and process launches while the desktop is locked (default: `true`).
    pub block_input_when_locked: bool,
    /// Maximum UTF-8 byte length permitted in a single `TypeText` command (default: `1024`).
    pub max_text_len: usize,
    /// Local allowlist of approved applications keyed by stable `id`.
    pub approved_apps: BTreeMap<String, ApprovedApp>,
    /// Local allowlist of named hotkeys keyed by stable `id`.
    pub named_hotkeys_allowlist: BTreeMap<String, HotkeySpec>,
}

impl Default for CapabilityPolicy {
    fn default() -> Self {
        Self {
            health_telemetry: true,
            media_control: false,
            volume_control: false,
            window_metadata: false,
            approved_app_launch: false,
            named_hotkeys: false,
            arbitrary_keyboard: false,
            arbitrary_text: false,
            arbitrary_process: false,
            shell_execution: false,
            block_input_when_locked: true,
            max_text_len: DEFAULT_MAX_TEXT_LEN,
            approved_apps: BTreeMap::new(),
            named_hotkeys_allowlist: BTreeMap::new(),
        }
    }
}

impl CapabilityPolicy {
    /// Returns `true` if `cap` is enabled by local policy.
    ///
    /// Note: for [`Capability::ApprovedAppLaunch`] and [`Capability::NamedHotkeys`],
    /// callers must still validate the specific requested ID against the local allowlist.
    #[must_use]
    pub const fn is_enabled(&self, cap: Capability) -> bool {
        match cap {
            Capability::HealthTelemetry => self.health_telemetry,
            Capability::MediaControl => self.media_control,
            Capability::VolumeControl => self.volume_control,
            Capability::WindowMetadata => self.window_metadata,
            Capability::ApprovedAppLaunch => self.approved_app_launch,
            Capability::NamedHotkeys => self.named_hotkeys,
            Capability::ArbitraryKeyboard => self.arbitrary_keyboard,
            Capability::ArbitraryText => self.arbitrary_text,
            Capability::ArbitraryProcess => self.arbitrary_process,
            Capability::ShellExecution => self.shell_execution,
        }
    }

    /// Explicitly grants a capability in this local policy.
    pub fn grant(&mut self, cap: Capability) {
        self.set(cap, true);
    }

    /// Explicitly revokes a capability in this local policy.
    pub fn revoke(&mut self, cap: Capability) {
        self.set(cap, false);
    }

    /// Sets the policy flag for `cap`.
    pub fn set(&mut self, cap: Capability, enabled: bool) {
        match cap {
            Capability::HealthTelemetry => self.health_telemetry = enabled,
            Capability::MediaControl => self.media_control = enabled,
            Capability::VolumeControl => self.volume_control = enabled,
            Capability::WindowMetadata => self.window_metadata = enabled,
            Capability::ApprovedAppLaunch => self.approved_app_launch = enabled,
            Capability::NamedHotkeys => self.named_hotkeys = enabled,
            Capability::ArbitraryKeyboard => self.arbitrary_keyboard = enabled,
            Capability::ArbitraryText => self.arbitrary_text = enabled,
            Capability::ArbitraryProcess => self.arbitrary_process = enabled,
            Capability::ShellExecution => self.shell_execution = enabled,
        }
    }

    /// Immediately revokes all interactive input and process/shell execution capabilities.
    pub fn revoke_all_input(&mut self) {
        self.media_control = false;
        self.approved_app_launch = false;
        self.named_hotkeys = false;
        self.arbitrary_keyboard = false;
        self.arbitrary_text = false;
        self.arbitrary_process = false;
        self.shell_execution = false;
    }

    /// Adds an application to the local allowlist and enables [`Capability::ApprovedAppLaunch`].
    pub fn allow_app(&mut self, app: ApprovedApp) {
        self.approved_apps.insert(app.id.clone(), app);
        self.approved_app_launch = true;
    }

    /// Removes an approved application by its stable `id`.
    pub fn remove_approved_app(&mut self, id: &str) -> Option<ApprovedApp> {
        self.approved_apps.remove(id)
    }

    /// Looks up an approved application by exact `id` first, then case-insensitive `name`.
    #[must_use]
    pub fn find_approved_app(&self, id_or_name: &str) -> Option<&ApprovedApp> {
        if let Some(app) = self.approved_apps.get(id_or_name) {
            return Some(app);
        }
        self.approved_apps
            .values()
            .find(|app| app.name.eq_ignore_ascii_case(id_or_name))
    }

    /// Adds a named hotkey to the local allowlist and enables [`Capability::NamedHotkeys`].
    pub fn allow_named_hotkey(&mut self, id: impl Into<String>, spec: HotkeySpec) {
        self.named_hotkeys_allowlist.insert(id.into(), spec);
        self.named_hotkeys = true;
    }

    /// Removes a named hotkey from the local allowlist by `id`.
    pub fn remove_named_hotkey(&mut self, id: &str) -> Option<HotkeySpec> {
        self.named_hotkeys_allowlist.remove(id)
    }

    /// Looks up a named hotkey specification by exact `id`.
    #[must_use]
    pub fn find_named_hotkey(&self, id: &str) -> Option<&HotkeySpec> {
        self.named_hotkeys_allowlist.get(id)
    }

    /// Computes the effective [`CapabilityState`] for a capability given the OS backend's
    /// raw capability state and whether the desktop is currently locked.
    #[must_use]
    pub fn effective_state(
        &self,
        cap: Capability,
        backend_state: CapabilityState,
        desktop_locked: bool,
    ) -> CapabilityState {
        if backend_state == CapabilityState::Unsupported {
            return CapabilityState::Unsupported;
        }
        if !self.is_enabled(cap) {
            return CapabilityState::PermissionDenied;
        }
        if cap == Capability::ApprovedAppLaunch && self.approved_apps.is_empty() {
            return CapabilityState::PermissionDenied;
        }
        if cap == Capability::NamedHotkeys && self.named_hotkeys_allowlist.is_empty() {
            return CapabilityState::PermissionDenied;
        }
        if desktop_locked && self.block_input_when_locked && cap.requires_unlocked_desktop() {
            return CapabilityState::TemporarilyUnavailable;
        }
        backend_state
    }

    /// Computes the full effective capability map combining backend support, local policy,
    /// and desktop-lock status.
    #[must_use]
    pub fn effective_capability_map(
        &self,
        backend_caps: &CapabilityMap,
        desktop_locked: bool,
    ) -> CapabilityMap {
        Capability::ALL
            .into_iter()
            .map(|cap| {
                let raw = backend_caps
                    .get(&cap)
                    .copied()
                    .unwrap_or(CapabilityState::Unsupported);
                (cap, self.effective_state(cap, raw, desktop_locked))
            })
            .collect()
    }

    /// Serializes this policy to pretty-printed JSON for local persistence.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserializes a policy from JSON, applying safe defaults for omitted fields.
    pub fn from_json_str(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

/// Shared error taxonomy for OS Agent execution (`docs/ARCHITECTURE.md` §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentError {
    /// Target host or Agent session is unreachable/offline.
    #[error("host offline")]
    HostOffline,

    /// Action blocked by local Agent security policy, allowlist, desktop lock, or OS permissions.
    #[error("permission denied for `{capability}`: {reason}")]
    PermissionDenied {
        capability: Capability,
        reason: String,
    },

    /// Requested capability or action variant is unsupported on this OS/backend.
    #[error("unsupported capability `{capability}`: {reason}")]
    Unsupported {
        capability: Capability,
        reason: String,
    },

    /// Action exceeded its deadline or internal execution timeout.
    #[error("timeout during `{operation}`")]
    Timeout { operation: String },

    /// Side effect may or may not have completed (caller must not blindly retry non-idempotent actions).
    #[error("outcome unknown: {reason}")]
    OutcomeUnknown { reason: String },

    /// Execution was explicitly cancelled before completion.
    #[error("cancelled: {reason}")]
    Cancelled { reason: String },

    /// Interaction context is stale (session superseded, wrong target, or invalid state).
    #[error("stale context: {reason}")]
    StaleContext { reason: String },

    /// Underlying OS/platform API failure.
    #[error("platform error: {0}")]
    Platform(String),
}

impl AgentError {
    /// Returns the canonical `snake_case` error code matching `docs/ARCHITECTURE.md` §6.3.
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::HostOffline => "host_offline",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::Unsupported { .. } => "unsupported",
            Self::Timeout { .. } => "timeout",
            Self::OutcomeUnknown { .. } => "outcome_unknown",
            Self::Cancelled { .. } => "cancelled",
            Self::StaleContext { .. } => "stale_context",
            Self::Platform(_) => "platform_error",
        }
    }

    /// Maps this Agent error to the closest canonical [`ProtoErrorCode`] for wire reporting.
    #[must_use]
    pub const fn to_proto_error_code(&self) -> ProtoErrorCode {
        match self {
            Self::HostOffline | Self::Timeout { .. } | Self::Cancelled { .. } => {
                ProtoErrorCode::Busy
            }
            Self::PermissionDenied { .. } => ProtoErrorCode::Unauth,
            Self::Unsupported { .. } => ProtoErrorCode::Unsupported,
            Self::StaleContext { .. } => ProtoErrorCode::StaleRev,
            Self::OutcomeUnknown { .. } | Self::Platform(_) => ProtoErrorCode::InvalidState,
        }
    }
}
