//! Cross-platform Unix (`Linux`/`macOS`) [`OsBackend`] providing real `sysinfo` host health
//! telemetry (`CPU`, `RAM`, uptime, hostname, OS version) plus structured `#[cfg]` platform
//! hooks for per-app audio, microphone mute, foreground window detection, focus-or-launch,
//! and native desktop notifications.
//!
//! Each platform hook returns explicit [`AgentError::Unsupported`] until its native
//! daemon/API adapter (`wpctl`/`pactl`/`hyprctl`/`xdotool`/`notify-send` on Linux;
//! `CoreAudio`/`osascript`/`NSWorkspace`/`AXUIElement`/`UserNotifications` on macOS) is enabled.

use crate::actions::{
    AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, HostStats, KeyCode, MediaCmd, NowPlayingInfo,
    TargetOs, VolumeState, VolumeTarget,
};
use crate::backend::{OsBackend, SysinfoCollector};
use crate::capabilities::{AgentError, ApprovedApp, Capability, CapabilityMap, CapabilityState};

/// Normalized app matching helper shared across Linux/macOS scaffolding.
#[allow(dead_code)]
pub(crate) fn normalize_unix_app_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    let lower = base.to_lowercase();
    lower
        .strip_suffix(".app")
        .map_or(lower.as_str(), str::trim)
        .to_owned()
}

/// Detected backend tooling descriptors for Linux desktops (ready to wire into subprocess adapters).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum LinuxAudioBackend {
    /// `PipeWire` `wpctl` (preferred on modern Wayland/`PipeWire` desktops).
    WirePlumber,
    /// `PulseAudio` / PipeWire-Pulse `pactl`.
    PulseAudio,
    /// No audio CLI backend detected yet.
    None,
}

/// Detected window-manager backend descriptors for Linux desktops.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum LinuxWindowBackend {
    /// Hyprland (`hyprctl activewindow -j` / `hyprctl dispatch focuswindow`).
    Hyprland,
    /// Sway (`swaymsg -t get_tree`).
    Sway,
    /// X11 (`xdotool getactivewindow` / `wmctrl -ia`).
    X11,
    /// No window metadata backend detected yet.
    None,
}

#[cfg(target_os = "linux")]
mod platform_hooks {
    use crate::actions::{
        AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, MediaCmd, VolumeState, VolumeTarget,
    };
    use crate::capabilities::{AgentError, ApprovedApp, Capability};

    use super::{LinuxAudioBackend, LinuxWindowBackend};

    /// Scaffolding hook: detect whether PipeWire (`wpctl`) or PulseAudio (`pactl`) is configured.
    #[allow(dead_code)]
    pub(super) const fn detect_audio_backend() -> LinuxAudioBackend {
        // Wire `PATH` lookup for `wpctl` / `pactl` when implementing live Linux audio control.
        LinuxAudioBackend::None
    }

    /// Scaffolding hook: detect active Wayland/X11 window backend (`HYPRLAND_INSTANCE_SIGNATURE`,
    /// `SWAYSOCK`, or `DISPLAY`).
    #[allow(dead_code)]
    pub(super) fn detect_window_backend() -> LinuxWindowBackend {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            LinuxWindowBackend::Hyprland
        } else if std::env::var_os("SWAYSOCK").is_some() {
            LinuxWindowBackend::Sway
        } else if std::env::var_os("DISPLAY").is_some() {
            LinuxWindowBackend::X11
        } else {
            LinuxWindowBackend::None
        }
    }

    pub(super) fn media_command(cmd: MediaCmd) -> Result<(), AgentError> {
        let hint = match cmd {
            MediaCmd::MicMuteToggle => "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle",
            MediaCmd::MuteToggle => "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle",
            _ => "playerctl (MPRIS D-Bus)",
        };
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: format!("Linux media/mic hook `{cmd:?}` not wired yet (scaffold: {hint})"),
        })
    }

    pub(super) fn volume_set(
        target: &VolumeTarget,
        _level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        let backend = detect_audio_backend();
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: format!(
                "Linux volume_set for `{target:?}` not wired yet (audio={backend:?}; scaffold: wpctl/pactl)"
            ),
        })
    }

    pub(super) fn volume_step(
        target: &VolumeTarget,
        _delta: i16,
    ) -> Result<VolumeState, AgentError> {
        let backend = detect_audio_backend();
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: format!(
                "Linux volume_step for `{target:?}` not wired yet (audio={backend:?}; scaffold: wpctl/pactl)"
            ),
        })
    }

    pub(super) fn get_master_volume() -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "Linux master volume query not wired yet (scaffold: wpctl get-volume @DEFAULT_AUDIO_SINK@)".to_owned(),
        })
    }

    pub(super) fn get_mic_volume() -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "Linux mic volume query not wired yet (scaffold: wpctl get-volume @DEFAULT_AUDIO_SOURCE@)".to_owned(),
        })
    }

    pub(super) fn set_mic_muted(_muted: bool) -> Result<bool, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "Linux mic mute control not wired yet (scaffold: wpctl set-mute @DEFAULT_AUDIO_SOURCE@)".to_owned(),
        })
    }

    pub(super) fn list_audio_apps() -> Result<Vec<AudioAppInfo>, AgentError> {
        // Scaffold: parse `pactl --format=json list sink-inputs` or `pw-dump` nodes.
        Ok(Vec::new())
    }

    pub(super) fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, AgentError> {
        // Scaffold: parse `pactl --format=json list sinks` + `list sources`.
        Ok(Vec::new())
    }

    pub(super) fn show_notification(_title: &str, _body: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "Linux notification hook not wired yet (scaffold: notify-send / org.freedesktop.Notifications)".to_owned(),
        })
    }

    pub(super) fn launch_app(app: &ApprovedApp) -> Result<(), AgentError> {
        let win_backend = detect_window_backend();
        Err(AgentError::Unsupported {
            capability: Capability::ApprovedAppLaunch,
            reason: format!(
                "Linux focus-or-launch for `{}` not wired yet (wm={win_backend:?}; scaffold: hyprctl/swaymsg/xdotool + Command::spawn)",
                app.id
            ),
        })
    }

    pub(super) fn foreground_app() -> Result<Option<ForegroundAppInfo>, AgentError> {
        let win_backend = detect_window_backend();
        Err(AgentError::Unsupported {
            capability: Capability::WindowMetadata,
            reason: format!(
                "Linux foreground window metadata not wired yet (wm={win_backend:?}; scaffold: hyprctl/swaymsg/xdotool)"
            ),
        })
    }
}

#[cfg(target_os = "macos")]
mod platform_hooks {
    use crate::actions::{
        AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, MediaCmd, VolumeState, VolumeTarget,
    };
    use crate::capabilities::{AgentError, ApprovedApp, Capability};

    pub(super) fn media_command(cmd: MediaCmd) -> Result<(), AgentError> {
        let hint = match cmd {
            MediaCmd::MicMuteToggle => "CoreAudio AudioObjectSetPropertyData (default input mute)",
            _ => "MediaRemote / osascript",
        };
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: format!("macOS media/mic hook `{cmd:?}` not wired yet (scaffold: {hint})"),
        })
    }

    pub(super) fn volume_set(
        target: &VolumeTarget,
        _level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: format!(
                "macOS volume_set for `{target:?}` not wired yet (scaffold: CoreAudio / osascript)"
            ),
        })
    }

    pub(super) fn volume_step(
        target: &VolumeTarget,
        _delta: i16,
    ) -> Result<VolumeState, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: format!(
                "macOS volume_step for `{target:?}` not wired yet (scaffold: CoreAudio / osascript)"
            ),
        })
    }

    pub(super) fn get_master_volume() -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "macOS master volume query not wired yet (scaffold: CoreAudio kAudioDevicePropertyVolumeScalar)".to_owned(),
        })
    }

    pub(super) fn get_mic_volume() -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason:
                "macOS mic volume query not wired yet (scaffold: CoreAudio default input device)"
                    .to_owned(),
        })
    }

    pub(super) fn set_mic_muted(_muted: bool) -> Result<bool, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "macOS mic mute control not wired yet (scaffold: CoreAudio kAudioDevicePropertyMute)".to_owned(),
        })
    }

    pub(super) fn list_audio_apps() -> Result<Vec<AudioAppInfo>, AgentError> {
        // Scaffold: AudioHardwareCreateProcessTap / per-app mixer integration on macOS 14.2+.
        Ok(Vec::new())
    }

    pub(super) fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, AgentError> {
        // Scaffold: enumerate kAudioHardwarePropertyDevices via CoreAudio.
        Ok(Vec::new())
    }

    pub(super) fn show_notification(_title: &str, _body: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "macOS notification hook not wired yet (scaffold: UNUserNotificationCenter / osascript)".to_owned(),
        })
    }

    pub(super) fn launch_app(app: &ApprovedApp) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ApprovedAppLaunch,
            reason: format!(
                "macOS focus-or-launch for `{}` not wired yet (scaffold: NSWorkspace / open -a)",
                app.id
            ),
        })
    }

    pub(super) fn foreground_app() -> Result<Option<ForegroundAppInfo>, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::WindowMetadata,
            reason: "macOS foreground window metadata not wired yet (scaffold: NSWorkspace.frontmostApplication + AXUIElement)".to_owned(),
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform_hooks {
    use crate::actions::{
        AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, MediaCmd, VolumeState, VolumeTarget,
    };
    use crate::capabilities::{AgentError, ApprovedApp, Capability};

    pub(super) fn media_command(_cmd: MediaCmd) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: "native media backend not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn volume_set(
        _target: &VolumeTarget,
        _level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native volume backend not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn volume_step(
        _target: &VolumeTarget,
        _delta: i16,
    ) -> Result<VolumeState, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native volume backend not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn get_master_volume() -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native master volume query not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn get_mic_volume() -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native microphone volume query not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn set_mic_muted(_muted: bool) -> Result<bool, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native microphone mute control not implemented for this OS yet".to_owned(),
        })
    }

    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn list_audio_apps() -> Result<Vec<AudioAppInfo>, AgentError> {
        Ok(Vec::new())
    }

    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, AgentError> {
        Ok(Vec::new())
    }

    pub(super) fn show_notification(_title: &str, _body: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "native desktop notifications not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn launch_app(_app: &ApprovedApp) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ApprovedAppLaunch,
            reason: "native app launch backend not implemented for this OS yet".to_owned(),
        })
    }

    pub(super) fn foreground_app() -> Result<Option<ForegroundAppInfo>, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::WindowMetadata,
            reason: "native window metadata backend not implemented for this OS yet".to_owned(),
        })
    }
}

/// Unix [`OsBackend`] with real `sysinfo` health telemetry and explicit `Unsupported` reporting
/// for desktop-input capabilities until platform adapters are filled in.
#[derive(Debug, Default)]
pub struct UnixBackend {
    target_os: TargetOs,
    sysinfo: SysinfoCollector,
}

impl UnixBackend {
    /// Creates a new Unix backend reporting [`TargetOs::current()`] with live `sysinfo` telemetry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            target_os: TargetOs::current(),
            sysinfo: SysinfoCollector::new(),
        }
    }
}

impl OsBackend for UnixBackend {
    fn target_os(&self) -> TargetOs {
        self.target_os
    }

    fn capabilities(&self) -> CapabilityMap {
        Capability::ALL
            .into_iter()
            .map(|cap| {
                let state = match cap {
                    Capability::HealthTelemetry => CapabilityState::Available,
                    _ => CapabilityState::Unsupported,
                };
                (cap, state)
            })
            .collect()
    }

    fn is_desktop_locked(&self) -> Result<bool, AgentError> {
        Ok(false)
    }

    fn key_down(&self, _key: &KeyCode) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ArbitraryKeyboard,
            reason: "native keyboard backend not implemented for this OS yet".to_owned(),
        })
    }

    fn key_up(&self, _key: &KeyCode) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ArbitraryKeyboard,
            reason: "native keyboard backend not implemented for this OS yet".to_owned(),
        })
    }

    fn type_text(&self, _text: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ArbitraryText,
            reason: "native text injection backend not implemented for this OS yet".to_owned(),
        })
    }

    fn media_command(&self, cmd: MediaCmd) -> Result<(), AgentError> {
        platform_hooks::media_command(cmd)
    }

    fn volume_set(
        &self,
        target: &VolumeTarget,
        level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        platform_hooks::volume_set(target, level_0_to_1000)
    }

    fn volume_step(&self, target: &VolumeTarget, delta: i16) -> Result<VolumeState, AgentError> {
        platform_hooks::volume_step(target, delta)
    }

    fn get_master_volume(&self) -> Result<(f32, bool), AgentError> {
        platform_hooks::get_master_volume()
    }

    fn get_mic_volume(&self) -> Result<(f32, bool), AgentError> {
        platform_hooks::get_mic_volume()
    }

    fn set_mic_muted(&self, muted: bool) -> Result<bool, AgentError> {
        platform_hooks::set_mic_muted(muted)
    }

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>, AgentError> {
        platform_hooks::list_audio_apps()
    }

    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceInfo>, AgentError> {
        platform_hooks::list_audio_devices()
    }

    fn show_notification(&self, title: &str, body: &str) -> Result<(), AgentError> {
        platform_hooks::show_notification(title, body)
    }

    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: "native now-playing query not implemented for this OS yet".to_owned(),
        })
    }

    fn launch_app(&self, app: &ApprovedApp) -> Result<(), AgentError> {
        platform_hooks::launch_app(app)
    }

    fn run_process(&self, _executable: &str, _args: &[String]) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ArbitraryProcess,
            reason: "native process execution backend not implemented for this OS yet".to_owned(),
        })
    }

    fn run_shell(&self, _command: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ShellExecution,
            reason: "native shell execution backend not implemented for this OS yet".to_owned(),
        })
    }

    fn collect_stats(&self) -> Result<HostStats, AgentError> {
        self.sysinfo.collect(false)
    }

    fn idle_ms(&self) -> Result<u64, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "native idle-time query not implemented for this OS yet".to_owned(),
        })
    }

    fn foreground_app(&self) -> Result<Option<ForegroundAppInfo>, AgentError> {
        platform_hooks::foreground_app()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_app_name_normalization_handles_paths_and_app_bundles() {
        assert_eq!(normalize_unix_app_name("/usr/bin/firefox"), "firefox");
        assert_eq!(
            normalize_unix_app_name("/Applications/Spotify.app"),
            "spotify"
        );
        assert_eq!(normalize_unix_app_name("  Discord  "), "discord");
        assert_eq!(normalize_unix_app_name(""), "");
        assert_eq!(normalize_unix_app_name(".app"), "");
    }
}
