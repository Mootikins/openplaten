//! Cross-platform stub backend for targets without a native implementation yet (Phase 5: macOS/Linux).
//!
//! Reports [`CapabilityState::Unsupported`] cleanly so `openplaten-agent` compiles and runs tests
//! across macOS and Linux without platform-specific dependencies.

use crate::actions::{
    ForegroundAppInfo, HostStats, KeyCode, MediaCmd, NowPlayingInfo, TargetOs, VolumeState,
    VolumeTarget,
};
use crate::backend::OsBackend;
use crate::capabilities::{AgentError, ApprovedApp, Capability, CapabilityMap, CapabilityState};

/// Stub [`OsBackend`] returning [`CapabilityState::Unsupported`] for all capabilities.
#[derive(Debug, Default)]
pub struct StubBackend {
    target_os: TargetOs,
}

impl StubBackend {
    /// Creates a new stub backend reporting [`TargetOs::current()`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            target_os: TargetOs::current(),
        }
    }

    /// Creates a stub backend configured for an explicit `target_os`.
    #[must_use]
    pub const fn for_os(target_os: TargetOs) -> Self {
        Self { target_os }
    }
}

impl OsBackend for StubBackend {
    fn target_os(&self) -> TargetOs {
        self.target_os
    }

    fn capabilities(&self) -> CapabilityMap {
        Capability::ALL
            .into_iter()
            .map(|cap| (cap, CapabilityState::Unsupported))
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
            capability: Capability::HealthTelemetry,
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
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "native telemetry backend not implemented for this OS yet".to_owned(),
        })
    }

    fn idle_ms(&self) -> Result<u64, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "native idle-time backend not implemented for this OS yet".to_owned(),
        })
    }

    fn foreground_app(&self) -> Result<Option<ForegroundAppInfo>, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::WindowMetadata,
            reason: "native window metadata backend not implemented for this OS yet".to_owned(),
        })
    }
}
