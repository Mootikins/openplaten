//! Pluggable OS backend trait, cross-platform `sysinfo` telemetry collector,
//! native OS implementations, and deterministic `MockOsBackend` for tests.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

use crate::actions::{
    AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo, HostStats, KeyCode, LogicalKey, MediaCmd,
    NowPlayingInfo, PhysicalKey, TargetOs, VolumeState, VolumeTarget, WindowsScancode,
};
use crate::capabilities::{AgentError, ApprovedApp, Capability, CapabilityMap, CapabilityState};

pub mod macos;
pub mod stub;
pub mod unix;
#[cfg(target_os = "windows")]
pub mod windows;

pub use macos::is_accessibility_trusted;

/// Platform-native backend type for the current compilation target.
#[cfg(target_os = "windows")]
pub type NativeBackend = windows::WindowsBackend;

/// Platform-native backend type for macOS (`CoreAudio`, `CoreGraphics`, `ApplicationServices`).
#[cfg(target_os = "macos")]
pub type NativeBackend = macos::MacOsBackend;

/// Platform-native backend type for Linux/non-macOS Unix targets (live `sysinfo` health telemetry).
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub type NativeBackend = unix::UnixBackend;

/// Synchronous OS backend trait invoked by [`crate::AgentExecutor`] off the async reactor
/// (via `tokio::task::spawn_blocking`) so blocking Win32/COM/sysinfo calls never stall Tokio.
pub trait OsBackend: Send + Sync + 'static {
    /// Target OS reported by this backend (used for `Modifier::Mod` resolution).
    fn target_os(&self) -> TargetOs;

    /// Raw OS/backend capability states before local [`crate::CapabilityPolicy`] filtering.
    fn capabilities(&self) -> CapabilityMap;

    /// Returns `true` if the interactive desktop session is currently locked or on a secure desktop.
    fn is_desktop_locked(&self) -> Result<bool, AgentError>;

    /// Resolves a key into a layout-stable hold key before acquiring a lease so `key_down`
    /// and `key_up` target the exact same physical key even if the user switches keyboard
    /// layouts mid-hold.
    fn resolve_key_for_hold(&self, key: &KeyCode) -> KeyCode {
        key.canonicalize()
    }

    /// Injects a physical or logical key-down event.
    fn key_down(&self, key: &KeyCode) -> Result<(), AgentError>;

    /// Injects a physical or logical key-up event.
    fn key_up(&self, key: &KeyCode) -> Result<(), AgentError>;

    /// Injects a Unicode text string into the focused window.
    fn type_text(&self, text: &str) -> Result<(), AgentError>;

    /// Executes a media transport command.
    fn media_command(&self, cmd: MediaCmd) -> Result<(), AgentError>;

    /// Sets volume on `target` to `level_0_to_1000` (`0..=1000`).
    fn volume_set(
        &self,
        target: &VolumeTarget,
        level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError>;

    /// Adjusts volume on `target` relatively by `delta` on the `0..=1000` scale.
    fn volume_step(&self, target: &VolumeTarget, delta: i16) -> Result<VolumeState, AgentError>;

    /// Read-only query of the system master audio volume scalar (`0.0..=1.0`) and mute state.
    fn get_master_volume(&self) -> Result<(f32, bool), AgentError>;

    /// Read-only query of the default capture (microphone) volume scalar (`0.0..=1.0`) and mute state.
    fn get_mic_volume(&self) -> Result<(f32, bool), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "microphone volume query not implemented for this OS yet".to_owned(),
        })
    }

    /// Explicitly sets mute state on the default capture (microphone) endpoint.
    fn set_mic_muted(&self, _muted: bool) -> Result<bool, AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::VolumeControl,
            reason: "microphone mute control not implemented for this OS yet".to_owned(),
        })
    }

    /// Lists active per-application audio sessions on the default render endpoint.
    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>, AgentError> {
        Ok(Vec::new())
    }

    /// Lists active render and capture audio endpoint devices.
    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceInfo>, AgentError> {
        Ok(Vec::new())
    }

    /// Displays a lightweight native OS desktop notification.
    fn show_notification(&self, _title: &str, _body: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            reason: "native desktop notifications not implemented for this OS yet".to_owned(),
        })
    }

    /// Read-only query of the currently active media session and optional album art bytes.
    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError>;

    /// Pins media queries and transport controls to a specific active session identifier
    /// (`None` = Auto / follow system current session).
    fn select_media_source(&self, _source_id: Option<&str>) -> Result<(), AgentError> {
        Ok(())
    }

    /// Spawns an approved application directly without shell interpolation.
    fn launch_app(&self, app: &ApprovedApp) -> Result<(), AgentError>;

    /// Spawns an arbitrary executable directly without shell interpolation.
    fn run_process(&self, executable: &str, args: &[String]) -> Result<(), AgentError>;

    /// Executes a shell command string.
    fn run_shell(&self, command: &str) -> Result<(), AgentError>;

    /// Collects host CPU, RAM, uptime, and session telemetry.
    fn collect_stats(&self) -> Result<HostStats, AgentError>;

    /// Returns milliseconds elapsed since the last local user keyboard/mouse input.
    fn idle_ms(&self) -> Result<u64, AgentError>;

    /// Returns metadata for the currently focused foreground window/process, if any.
    fn foreground_app(&self) -> Result<Option<ForegroundAppInfo>, AgentError>;
}

/// Thread-safe, lightweight `sysinfo` collector scoped strictly to CPU and memory telemetry.
///
/// Always invoke [`Self::collect`] from a blocking thread (`spawn_blocking`), never directly
/// on an async worker thread.
#[derive(Debug)]
pub struct SysinfoCollector {
    system: Mutex<System>,
}

impl Default for SysinfoCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl SysinfoCollector {
    /// Creates a new collector and seeds an initial CPU/memory sample.
    #[must_use]
    pub fn new() -> Self {
        let refresh = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::everything().with_cpu_usage())
            .with_memory(MemoryRefreshKind::everything());
        let system = System::new_with_specifics(refresh);
        Self {
            system: Mutex::new(system),
        }
    }

    /// Refreshes CPU/RAM statistics and returns a [`HostStats`] snapshot.
    pub fn collect(&self, desktop_locked: bool) -> Result<HostStats, AgentError> {
        let mut system = self
            .system
            .lock()
            .map_err(|_| AgentError::Platform("sysinfo collector lock poisoned".to_owned()))?;
        system.refresh_cpu_usage();
        system.refresh_memory();

        let cpu_usage_percent = system.global_cpu_usage().clamp(0.0, 100.0);
        let memory_used_bytes = system.used_memory();
        let memory_total_bytes = system.total_memory();
        drop(system);

        Ok(HostStats {
            cpu_usage_percent,
            memory_used_bytes,
            memory_total_bytes,
            uptime_secs: System::uptime(),
            hostname: System::host_name(),
            os_name: System::long_os_version().or_else(System::name),
            desktop_locked,
            mic_muted: None,
            foreground_app: None,
            foreground_title: None,
        })
    }
}

/// Recorded operation emitted to [`MockOsBackend`] for deterministic assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockEvent {
    KeyDown(KeyCode),
    KeyUp(KeyCode),
    TypeText(String),
    Media(MediaCmd),
    SelectMediaSource(Option<String>),
    VolumeSet {
        target: VolumeTarget,
        level_0_to_1000: u16,
    },
    VolumeStep {
        target: VolumeTarget,
        delta: i16,
    },
    LaunchApp {
        id: String,
    },
    RunProcess {
        executable: String,
        args: Vec<String>,
    },
    RunShell {
        command: String,
    },
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
struct MockState {
    desktop_locked: bool,
    master_volume: u16,
    muted: bool,
    mic_volume: u16,
    mic_muted: bool,
    audio_apps: Vec<AudioAppInfo>,
    now_playing: Option<NowPlayingInfo>,
    selected_media_source: Option<String>,
    idle_ms: u64,
    foreground_app: Option<ForegroundAppInfo>,
    stats: HostStats,
    capabilities: CapabilityMap,
    events: Vec<MockEvent>,
    pressed_keys: HashSet<KeyCode>,
    fail_key_down_on: Option<KeyCode>,
    fail_key_up_when_locked: bool,
    key_down_delay: Option<Duration>,
    side_effect_delay: Option<Duration>,
    char_hold_scancodes: HashMap<char, WindowsScancode>,
}

/// Deterministic, fully in-memory [`OsBackend`] for unit and concurrency testing.
#[derive(Debug)]
pub struct MockOsBackend {
    target_os: TargetOs,
    state: Mutex<MockState>,
}

impl Default for MockOsBackend {
    fn default() -> Self {
        Self::new(TargetOs::Windows)
    }
}

impl MockOsBackend {
    /// Creates a mock backend pretending to run on `target_os` with all capabilities `Available`.
    #[must_use]
    pub fn new(target_os: TargetOs) -> Self {
        let capabilities: CapabilityMap = Capability::ALL
            .into_iter()
            .map(|cap| (cap, CapabilityState::Available))
            .collect();
        Self {
            target_os,
            state: Mutex::new(MockState {
                desktop_locked: false,
                master_volume: 500,
                muted: false,
                mic_volume: 800,
                mic_muted: false,
                audio_apps: Vec::new(),
                now_playing: None,
                selected_media_source: None,
                idle_ms: 1_250,
                foreground_app: Some(ForegroundAppInfo {
                    process_name: "Code.exe".to_owned(),
                    executable_path: Some("C:\\Program Files\\VSCode\\Code.exe".to_owned()),
                    window_title: Some("OpenPlaten - Visual Studio Code".to_owned()),
                    pid: 4242,
                }),
                stats: HostStats {
                    cpu_usage_percent: 12.5,
                    memory_used_bytes: 8 * 1024 * 1024 * 1024,
                    memory_total_bytes: 32 * 1024 * 1024 * 1024,
                    uptime_secs: 3_600,
                    hostname: Some("mock-host".to_owned()),
                    os_name: Some("MockOS 1.0".to_owned()),
                    desktop_locked: false,
                    mic_muted: Some(false),
                    foreground_app: Some("Code".to_owned()),
                    foreground_title: Some("OpenPlaten - Visual Studio Code".to_owned()),
                },
                capabilities,
                events: Vec::new(),
                pressed_keys: HashSet::new(),
                fail_key_down_on: None,
                fail_key_up_when_locked: false,
                key_down_delay: None,
                side_effect_delay: None,
                char_hold_scancodes: HashMap::new(),
            }),
        }
    }

    /// Sets whether the mock desktop reports itself as locked.
    pub fn set_desktop_locked(&self, locked: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.desktop_locked = locked;
            guard.stats.desktop_locked = locked;
        }
    }

    /// Sets the mock system master volume (`0..=1000`) and mute state for bidirectional sync tests.
    pub fn set_master_volume(&self, level_0_to_1000: u16, muted: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.master_volume = level_0_to_1000.min(1000);
            guard.muted = muted;
        }
    }

    /// Sets the mock microphone mute state and updates cached telemetry stats.
    pub fn set_mic_muted(&self, muted: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.mic_muted = muted;
            guard.stats.mic_muted = Some(muted);
        }
    }

    /// Sets the mock active per-app audio session list.
    pub fn set_audio_apps(&self, apps: Vec<AudioAppInfo>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.audio_apps = apps;
        }
    }

    /// Sets the mock currently active media session (`NowPlayingInfo`) for SMTC sync tests.
    pub fn set_now_playing(&self, info: Option<NowPlayingInfo>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.now_playing = info;
        }
    }

    /// Returns the currently selected mock media `source_id` (`None` = Auto).
    #[must_use]
    pub fn selected_media_source(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.selected_media_source.clone())
    }

    /// Overrides the raw backend state for a single capability.
    pub fn set_capability_state(&self, cap: Capability, state: CapabilityState) {
        if let Ok(mut guard) = self.state.lock() {
            guard.capabilities.insert(cap, state);
        }
    }

    /// Injects a synthetic failure when `key_down` is called for `key` (for rollback tests).
    pub fn set_fail_key_down_on(&self, key: Option<KeyCode>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_key_down_on = key;
        }
    }

    /// Simulates Windows Winlogon `SendInput` returning 0 on `key_up` while desktop is locked.
    pub fn set_fail_key_up_when_locked(&self, fail: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_key_up_when_locked = fail;
        }
    }

    /// Injects a blocking delay inside `key_down` (for concurrency and timeout rollback tests).
    pub fn set_key_down_delay(&self, delay: Option<Duration>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.key_down_delay = delay;
        }
    }

    /// Injects a blocking delay inside non-key side-effect methods (`media_command`, `type_text`,
    /// `volume_set`, `launch_app`, etc.) for `OutcomeUnknown` timeout tests.
    pub fn set_side_effect_delay(&self, delay: Option<Duration>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.side_effect_delay = delay;
        }
    }

    /// Configures a mock foreground-layout scancode mapping for `LogicalKey::Char(ch)` so tests
    /// can simulate keyboard layout changes mid-hold.
    pub fn set_char_hold_scancode(&self, ch: char, scancode: Option<WindowsScancode>) {
        if let Ok(mut guard) = self.state.lock() {
            if let Some(sc) = scancode {
                guard.char_hold_scancodes.insert(ch, sc);
            } else {
                guard.char_hold_scancodes.remove(&ch);
            }
        }
    }

    /// Returns a snapshot of all recorded events in chronological order.
    #[must_use]
    pub fn events(&self) -> Vec<MockEvent> {
        self.state
            .lock()
            .map_or_default(|guard| guard.events.clone())
    }

    /// Clears recorded events without altering currently pressed keys.
    pub fn clear_events(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.events.clear();
        }
    }

    /// Returns the set of keys currently physically held down in the mock OS.
    #[must_use]
    pub fn currently_pressed_keys(&self) -> HashSet<KeyCode> {
        self.state
            .lock()
            .map_or_default(|guard| guard.pressed_keys.clone())
    }
}

impl OsBackend for MockOsBackend {
    fn target_os(&self) -> TargetOs {
        self.target_os
    }

    fn capabilities(&self) -> CapabilityMap {
        self.state
            .lock()
            .map_or_else(|_| BTreeMap::new(), |guard| guard.capabilities.clone())
    }

    fn is_desktop_locked(&self) -> Result<bool, AgentError> {
        self.state
            .lock()
            .map(|guard| guard.desktop_locked)
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))
    }

    fn resolve_key_for_hold(&self, key: &KeyCode) -> KeyCode {
        if let KeyCode::Logical(LogicalKey::Char(ch)) = key
            && let Ok(guard) = self.state.lock()
            && let Some(&sc) = guard.char_hold_scancodes.get(ch)
        {
            return KeyCode::Physical(PhysicalKey::RawScancode {
                code: sc.scan,
                extended: sc.extended,
            });
        }
        key.canonicalize()
    }

    fn key_down(&self, key: &KeyCode) -> Result<(), AgentError> {
        let delay = self.state.lock().ok().and_then(|g| g.key_down_delay);
        if let Some(d) = delay {
            std::thread::sleep(d);
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        if guard.fail_key_down_on == Some(*key) {
            return Err(AgentError::Platform(format!(
                "injected mock failure on key_down({key:?})"
            )));
        }
        guard.pressed_keys.insert(*key);
        guard.events.push(MockEvent::KeyDown(*key));
        Ok(())
    }

    fn key_up(&self, key: &KeyCode) -> Result<(), AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        if guard.desktop_locked && guard.fail_key_up_when_locked {
            return Err(AgentError::Platform(
                "SendInput blocked on locked Winlogon desktop".to_owned(),
            ));
        }
        guard.pressed_keys.remove(key);
        guard.events.push(MockEvent::KeyUp(*key));
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), AgentError> {
        let delay = self.state.lock().ok().and_then(|g| g.side_effect_delay);
        if let Some(d) = delay {
            std::thread::sleep(d);
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        guard.events.push(MockEvent::TypeText(text.to_owned()));
        Ok(())
    }

    fn media_command(&self, cmd: MediaCmd) -> Result<(), AgentError> {
        let delay = self.state.lock().ok().and_then(|g| g.side_effect_delay);
        if let Some(d) = delay {
            std::thread::sleep(d);
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        if cmd == MediaCmd::MuteToggle {
            guard.muted = !guard.muted;
        } else if cmd == MediaCmd::MicMuteToggle {
            guard.mic_muted = !guard.mic_muted;
            guard.stats.mic_muted = Some(guard.mic_muted);
        }
        guard.events.push(MockEvent::Media(cmd));
        Ok(())
    }

    fn volume_set(
        &self,
        target: &VolumeTarget,
        level_0_to_1000: u16,
    ) -> Result<VolumeState, AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        let clamped = level_0_to_1000.min(1000);
        let muted = match target {
            VolumeTarget::Master => {
                guard.master_volume = clamped;
                guard.muted
            }
            VolumeTarget::Mic => {
                guard.mic_volume = clamped;
                guard.mic_muted
            }
            VolumeTarget::App(_) => guard.muted,
        };
        guard.events.push(MockEvent::VolumeSet {
            target: target.clone(),
            level_0_to_1000: clamped,
        });
        Ok(VolumeState {
            level_0_to_1000: Some(clamped),
            muted: Some(muted),
        })
    }

    fn volume_step(&self, target: &VolumeTarget, delta: i16) -> Result<VolumeState, AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        let (next, muted) = match target {
            VolumeTarget::Master => {
                let n = (i32::from(guard.master_volume) + i32::from(delta)).clamp(0, 1000) as u16;
                guard.master_volume = n;
                (n, guard.muted)
            }
            VolumeTarget::Mic => {
                let n = (i32::from(guard.mic_volume) + i32::from(delta)).clamp(0, 1000) as u16;
                guard.mic_volume = n;
                (n, guard.mic_muted)
            }
            VolumeTarget::App(_) => {
                let n = (i32::from(guard.master_volume) + i32::from(delta)).clamp(0, 1000) as u16;
                (n, guard.muted)
            }
        };
        guard.events.push(MockEvent::VolumeStep {
            target: target.clone(),
            delta,
        });
        Ok(VolumeState {
            level_0_to_1000: Some(next),
            muted: Some(muted),
        })
    }

    fn get_master_volume(&self) -> Result<(f32, bool), AgentError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        Ok((f32::from(guard.master_volume) / 1000.0, guard.muted))
    }

    fn get_mic_volume(&self) -> Result<(f32, bool), AgentError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        Ok((f32::from(guard.mic_volume) / 1000.0, guard.mic_muted))
    }

    fn set_mic_muted(&self, muted: bool) -> Result<bool, AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        guard.mic_muted = muted;
        guard.stats.mic_muted = Some(muted);
        Ok(muted)
    }

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>, AgentError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        Ok(guard.audio_apps.clone())
    }

    fn get_now_playing(&self) -> Result<Option<NowPlayingInfo>, AgentError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        let Some(mut np) = guard.now_playing.clone() else {
            return Ok(None);
        };
        if let Some(ref sel) = guard.selected_media_source {
            np.selected_source_id = Some(sel.clone());
            if let Some(matched_idx) = np.sessions.iter().position(|s| s.source_id == *sel) {
                for (idx, sess) in np.sessions.iter_mut().enumerate() {
                    sess.is_selected = idx == matched_idx;
                }
                let matched = &np.sessions[matched_idx];
                np.source_id = Some(matched.source_id.clone());
                np.source_app = Some(matched.app_name.clone());
                np.title = matched.title.clone();
                np.artist = matched.artist.clone();
                np.is_playing = matched.is_playing;
            }
        }
        Ok(Some(np))
    }

    fn select_media_source(&self, source_id: Option<&str>) -> Result<(), AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        let normalized = source_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        guard.selected_media_source.clone_from(&normalized);
        guard.events.push(MockEvent::SelectMediaSource(normalized));
        Ok(())
    }

    fn launch_app(&self, app: &ApprovedApp) -> Result<(), AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        guard
            .events
            .push(MockEvent::LaunchApp { id: app.id.clone() });
        Ok(())
    }

    fn run_process(&self, executable: &str, args: &[String]) -> Result<(), AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        guard.events.push(MockEvent::RunProcess {
            executable: executable.to_owned(),
            args: args.to_vec(),
        });
        Ok(())
    }

    fn run_shell(&self, command: &str) -> Result<(), AgentError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))?;
        guard.events.push(MockEvent::RunShell {
            command: command.to_owned(),
        });
        Ok(())
    }

    fn collect_stats(&self) -> Result<HostStats, AgentError> {
        self.state
            .lock()
            .map(|guard| guard.stats.clone())
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))
    }

    fn idle_ms(&self) -> Result<u64, AgentError> {
        self.state
            .lock()
            .map(|guard| guard.idle_ms)
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))
    }

    fn foreground_app(&self) -> Result<Option<ForegroundAppInfo>, AgentError> {
        self.state
            .lock()
            .map(|guard| guard.foreground_app.clone())
            .map_err(|_| AgentError::Platform("mock lock poisoned".to_owned()))
    }
}
