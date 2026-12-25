//! Cross-platform Unix (`Linux`/`macOS`) [`OsBackend`] providing real `sysinfo` host health
//! telemetry (`CPU`, `RAM`, uptime, hostname, OS version) while cleanly reporting unsupported
//! desktop-input capabilities until full Wayland/X11/CoreGraphics backends are added.

use crate::actions::{
    ForegroundAppInfo, HostStats, KeyCode, MediaCmd, NowPlayingInfo, TargetOs, VolumeState,
    VolumeTarget,
};
use crate::backend::{OsBackend, SysinfoCollector};
use crate::capabilities::{AgentError, ApprovedApp, Capability, CapabilityMap, CapabilityState};

/// Unix [`OsBackend`] with real `sysinfo` health telemetry and explicit `Unsupported` reporting
/// for desktop-input capabilities.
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

    fn media_command(&self, _cmd: MediaCmd) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: "native media backend not implemented for this OS yet".to_owned(),
        })
    }

    fn volume_set(
        &self,
        _target: &VolumeTarget,
        _level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native volume backend not implemented for this OS yet".to_owned(),
        })
    }

    fn volume_step(&self, _target: &VolumeTarget, _delta: i16) -> Result<VolumeState, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native volume backend not implemented for this OS yet".to_owned(),
        })
    }

    fn get_master_volume(&self) -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "native master volume query not implemented for this OS yet".to_owned(),
        })
    }

    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: "native now-playing query not implemented for this OS yet".to_owned(),
        })
    }

    fn launch_app(&self, _app: &ApprovedApp) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::ApprovedAppLaunch,
            reason: "native app launch backend not implemented for this OS yet".to_owned(),
        })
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
        Err(AgentError::Unsupported {
            capability: Capability::WindowMetadata,
            reason: "native window metadata backend not implemented for this OS yet".to_owned(),
        })
    }
}
