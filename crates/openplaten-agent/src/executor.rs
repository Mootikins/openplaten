//! Policy-enforcing, stuck-key-safe async OS Agent executor (`docs/ARCHITECTURE.md` §7, §8.1).

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use openplaten_protocol::ReleaseReason;
use uuid::Uuid;

use crate::actions::{
    ActionContext, AgentCommand, AgentResponse, HotkeyMode, HotkeySpec, KeyCode, MAX_VOLUME_LEVEL,
    Modifier, TargetOs, resolve_modifiers,
};
use crate::backend::OsBackend;
use crate::capabilities::{AgentError, Capability, CapabilityMap, CapabilityPolicy};
use crate::lease::{
    ActiveKeyLeaseManager, DEFAULT_MAX_HOLD_TTL, DEFAULT_MAX_LEASES, MAX_KEYS_PER_LEASE,
    normalize_press_order, normalize_release_order,
};

const HOLD_PENDING: u8 = 0;
const HOLD_COMPLETED: u8 = 1;
const HOLD_CANCELLED: u8 = 2;

/// Central OS Agent command executor enforcing local [`CapabilityPolicy`], desktop-lock
/// safety, and [`ActiveKeyLeaseManager`] stuck-key guarantees over any [`OsBackend`].
///
/// # Concurrency & Stuck-Key Safety
/// All key-lease state mutations and their paired OS `key_down`/`key_up` emissions execute
/// atomically under the synchronous `leases` mutex **strictly inside `spawn_blocking`**
/// (never held across `.await`). Failed physical `key_up` calls (e.g. while the desktop is
/// locked on Windows Winlogon) are recorded in `pending_physical_releases` and retried
/// automatically once the desktop unlocks.
#[derive(Debug)]
pub struct AgentExecutor<B: OsBackend> {
    backend: Arc<B>,
    policy: Arc<RwLock<CapabilityPolicy>>,
    leases: Arc<Mutex<ActiveKeyLeaseManager>>,
}

impl<B: OsBackend> Clone for AgentExecutor<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            policy: Arc::clone(&self.policy),
            leases: Arc::clone(&self.leases),
        }
    }
}

impl<B: OsBackend> AgentExecutor<B> {
    /// Creates a new executor with default key-lease safety limits (`30s` max TTL, `64` leases).
    #[must_use]
    pub fn new(backend: B, policy: CapabilityPolicy) -> Self {
        Self::with_lease_config(backend, policy, DEFAULT_MAX_HOLD_TTL, DEFAULT_MAX_LEASES)
    }

    /// Creates a new executor with custom [`ActiveKeyLeaseManager`] bounds.
    #[must_use]
    pub fn with_lease_config(
        backend: B,
        policy: CapabilityPolicy,
        max_hold_ttl: Duration,
        max_leases: usize,
    ) -> Self {
        Self {
            backend: Arc::new(backend),
            policy: Arc::new(RwLock::new(policy)),
            leases: Arc::new(Mutex::new(ActiveKeyLeaseManager::with_config(
                max_hold_ttl,
                max_leases,
            ))),
        }
    }

    /// Returns a reference to the underlying OS backend.
    #[must_use]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns a cloned snapshot of the current local [`CapabilityPolicy`].
    #[must_use]
    pub fn policy(&self) -> CapabilityPolicy {
        self.policy.read().map_or_default(|guard| guard.clone())
    }

    /// Replaces the local [`CapabilityPolicy`] atomically.
    pub fn update_policy(&self, policy: CapabilityPolicy) {
        if let Ok(mut guard) = self.policy.write() {
            *guard = policy;
        }
    }

    /// Mutates the local [`CapabilityPolicy`] in place.
    pub fn modify_policy<F>(&self, f: F)
    where
        F: FnOnce(&mut CapabilityPolicy),
    {
        if let Ok(mut guard) = self.policy.write() {
            f(&mut guard);
        }
    }

    /// Returns the number of currently active key hold leases.
    #[must_use]
    pub fn active_lease_count(&self) -> usize {
        self.leases
            .lock()
            .map_or(0, |guard| guard.active_lease_count())
    }

    /// Returns the number of distinct keys currently held down by active leases.
    #[must_use]
    pub fn held_key_count(&self) -> usize {
        self.leases.lock().map_or(0, |guard| guard.held_key_count())
    }

    /// Returns the count of keys whose physical `key_up` failed and awaits post-unlock retry.
    #[must_use]
    pub fn pending_physical_release_count(&self) -> usize {
        self.leases
            .lock()
            .map_or(0, |guard| guard.pending_physical_release_count())
    }

    /// Returns the earliest expiration timestamp among all active key leases, if any.
    #[must_use]
    pub fn next_lease_expiry(&self) -> Option<Instant> {
        self.leases
            .lock()
            .ok()
            .and_then(|guard| guard.next_expiry())
    }

    /// Spawns a background Tokio task that reaps expired key leases and flushes pending
    /// physical releases on schedule even when no further commands arrive.
    /// Abort the returned [`tokio::task::JoinHandle`] to stop it.
    #[must_use]
    pub fn spawn_lease_reaper(&self, poll_interval: Duration) -> tokio::task::JoinHandle<()> {
        let executor = self.clone();
        let interval = poll_interval.max(Duration::from_millis(10));
        tokio::spawn(async move {
            loop {
                let sleep_dur = match executor.next_lease_expiry() {
                    Some(expiry) => expiry
                        .saturating_duration_since(Instant::now())
                        .min(interval),
                    None => interval,
                };
                tokio::time::sleep(sleep_dur).await;
                if let Err(err) = executor.reap_expired_leases().await {
                    tracing::warn!(error = %err, "background lease reaper encountered error");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
    }

    /// Spawns a background Tokio task that supervises desktop lock/unlock transitions:
    /// releases all held keys immediately when the desktop locks and flushes any queued
    /// `pending_physical_releases` once the desktop unlocks.
    /// Abort the returned [`tokio::task::JoinHandle`] to stop it.
    #[must_use]
    pub fn spawn_desktop_lock_monitor(
        &self,
        poll_interval: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let executor = self.clone();
        let interval = poll_interval.max(Duration::from_millis(20));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if let Err(err) = executor.handle_desktop_lock_check().await {
                    tracing::warn!(error = %err, "desktop lock monitor encountered error");
                }
            }
        })
    }

    /// Computes the live effective capability map combining OS backend support,
    /// local [`CapabilityPolicy`], and current desktop-lock status.
    pub async fn capabilities(&self) -> CapabilityMap {
        let backend = Arc::clone(&self.backend);
        let policy = self.policy();

        let (raw_caps, desktop_locked) = tokio::task::spawn_blocking(move || {
            let caps = backend.capabilities();
            let locked = backend.is_desktop_locked().unwrap_or(true);
            (caps, locked)
        })
        .await
        .unwrap_or_else(|_| (CapabilityMap::new(), true));

        policy.effective_capability_map(&raw_caps, desktop_locked)
    }

    /// Read-only query of the host's master volume scalar (`0.0..=1.0`) and mute state
    /// executed safely off the async reactor via `spawn_blocking`.
    pub async fn get_master_volume(&self) -> Result<(f32, bool), AgentError> {
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || backend.get_master_volume())
            .await
            .map_err(|err| AgentError::Platform(format!("get_master_volume task failed: {err}")))?
    }

    /// Read-only query of the host's default microphone volume scalar (`0.0..=1.0`) and mute state.
    pub async fn get_mic_volume(&self) -> Result<(f32, bool), AgentError> {
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || backend.get_mic_volume())
            .await
            .map_err(|err| AgentError::Platform(format!("get_mic_volume task failed: {err}")))?
    }

    /// Lists active per-application audio sessions if permitted by local policy
    /// (`health_telemetry` or `volume_control`).
    pub async fn list_audio_apps(&self) -> Result<Vec<crate::actions::AudioAppInfo>, AgentError> {
        let policy = self.policy();
        if !policy.health_telemetry && !policy.volume_control {
            return Err(AgentError::PermissionDenied {
                capability: Capability::VolumeControl,
                reason: "audio session listing requires `health_telemetry` or `volume_control`"
                    .to_owned(),
            });
        }
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || backend.list_audio_apps())
            .await
            .map_err(|err| AgentError::Platform(format!("list_audio_apps task failed: {err}")))?
    }

    /// Lists active render and capture audio endpoint devices if permitted by local policy
    /// (`health_telemetry` or `volume_control`).
    pub async fn list_audio_devices(
        &self,
    ) -> Result<Vec<crate::actions::AudioDeviceInfo>, AgentError> {
        let policy = self.policy();
        if !policy.health_telemetry && !policy.volume_control {
            return Err(AgentError::PermissionDenied {
                capability: Capability::VolumeControl,
                reason: "audio device listing requires `health_telemetry` or `volume_control`"
                    .to_owned(),
            });
        }
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || backend.list_audio_devices())
            .await
            .map_err(|err| AgentError::Platform(format!("list_audio_devices task failed: {err}")))?
    }

    /// Shows a native OS desktop notification when permitted by `health_telemetry`.
    pub async fn show_notification(&self, title: String, body: String) -> Result<(), AgentError> {
        if !self.policy().health_telemetry {
            return Err(AgentError::PermissionDenied {
                capability: Capability::HealthTelemetry,
                reason: "capability `health_telemetry` is disabled by local Agent policy"
                    .to_owned(),
            });
        }
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || backend.show_notification(&title, &body))
            .await
            .map_err(|err| AgentError::Platform(format!("show_notification task failed: {err}")))?
    }

    /// Executes a typed [`AgentCommand`] under immutable [`ActionContext`].
    ///
    /// Enforces deadline, local [`CapabilityPolicy`] (checked both before dispatch and inside
    /// `spawn_blocking`), allowlists, desktop-lock safety, `OutcomeUnknown` on post-start
    /// side-effect timeouts, and [`ActiveKeyLeaseManager`] stuck-key invariants.
    #[tracing::instrument(
        skip(self, cmd),
        fields(
            deck_id = %ctx.deck_id,
            interaction_id = %ctx.interaction_id,
            target_id = %ctx.target_id,
            target_session = ctx.target_session,
            scene_revision = ctx.scene_revision
        )
    )]
    pub async fn execute(
        &self,
        ctx: &ActionContext,
        cmd: AgentCommand,
    ) -> Result<AgentResponse, AgentError> {
        // Safety invariant: key release commands must ALWAYS succeed even if a deadline expired,
        // the desktop locked, or capabilities were revoked mid-hold.
        match cmd {
            AgentCommand::KeyRelease { lease_id } => {
                let count = self.release_lease(lease_id).await?;
                return Ok(AgentResponse::KeysReleased { count });
            }
            AgentCommand::ReleaseAll => {
                let count = self.release_all_with_reason(ReleaseReason::User).await?;
                return Ok(AgentResponse::KeysReleased { count });
            }
            _ => {}
        }

        if ctx.is_expired() {
            return Err(AgentError::Timeout {
                operation: "action_deadline".to_owned(),
            });
        }

        // Opportunistically reap expired leases and retry any pending physical key-ups.
        let _ = self.reap_expired_leases().await;

        let policy = self.policy();
        let req = policy_requirement(&cmd);
        let required_cap = req.primary_capability();

        if !req.is_enabled(&policy) {
            tracing::warn!(
                capability = %required_cap,
                "blocked command: capability disabled by local Agent policy"
            );
            return Err(AgentError::PermissionDenied {
                capability: required_cap,
                reason: format!("capability `{required_cap}` is disabled by local Agent policy"),
            });
        }

        // Validate allowlists and bounds BEFORE checking desktop lock or calling OS APIs.
        let prepared = self.validate_and_prepare(&policy, cmd)?;

        if policy.block_input_when_locked && req.requires_unlocked_desktop() {
            let locked = self.check_desktop_locked().await?;
            if locked {
                // Best-effort release of any keys held prior to lock; any key_up blocked by
                // Winlogon is queued in `pending_physical_releases` for automatic retry on unlock.
                match self.release_all_with_reason(ReleaseReason::Sleep).await {
                    Ok(released) => {
                        tracing::warn!(
                            capability = %required_cap,
                            released_keys = released,
                            "blocked interactive command because desktop is locked"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            capability = %required_cap,
                            error = %err,
                            "blocked interactive command because desktop is locked (best-effort release failed)"
                        );
                    }
                }
                return Err(AgentError::PermissionDenied {
                    capability: required_cap,
                    reason: "desktop is locked; input injection disabled".to_owned(),
                });
            }
        }

        let is_side_effect = prepared.is_non_rollback_side_effect();
        let started = Arc::new(AtomicBool::new(false));
        let fut = self.dispatch_prepared(ctx.target_session, req, prepared, Arc::clone(&started));

        if let Some(budget) = ctx.remaining_budget() {
            if budget.is_zero() {
                return Err(AgentError::Timeout {
                    operation: "action_deadline".to_owned(),
                });
            }
            match tokio::time::timeout(budget, fut).await {
                Ok(res) => res,
                Err(_) => {
                    if is_side_effect && started.load(Ordering::Acquire) {
                        Err(AgentError::OutcomeUnknown {
                            reason: format!(
                                "command `{required_cap}` timed out after OS execution began; side effect outcome is unknown"
                            ),
                        })
                    } else {
                        Err(AgentError::Timeout {
                            operation: format!("execute({required_cap})"),
                        })
                    }
                }
            }
        } else {
            fut.await
        }
    }

    /// Releases keys owned by a single `lease_id` atomically with OS `key_up` emission.
    pub async fn release_lease(&self, lease_id: Uuid) -> Result<usize, AgentError> {
        self.release_with_lock(move |guard| guard.release_lease(lease_id), true)
            .await
    }

    /// Releases all key leases associated with `session_id` (e.g. Hub↔Agent disconnect).
    pub async fn release_session(&self, session_id: u64) -> Result<usize, AgentError> {
        let count = self
            .release_with_lock(move |guard| guard.release_session(session_id), false)
            .await?;
        if count > 0 {
            tracing::info!(session_id, count, "released held keys for dropped session");
        }
        Ok(count)
    }

    /// Emergency unstuck: clears all leases and releases every currently held key (plus any
    /// queued pending physical releases once unlocked).
    pub async fn release_all(&self) -> Result<usize, AgentError> {
        self.release_all_with_reason(ReleaseReason::User).await
    }

    /// Emergency unstuck tagged with a canonical [`ReleaseReason`].
    pub async fn release_all_with_reason(
        &self,
        reason: ReleaseReason,
    ) -> Result<usize, AgentError> {
        let count = self
            .release_with_lock(ActiveKeyLeaseManager::release_all, true)
            .await?;
        if count > 0 {
            tracing::info!(?reason, count, "released all active held keys");
        }
        Ok(count)
    }

    /// Reaps all expired key leases as of `Instant::now()`, emits `key_up` for released keys,
    /// and retries any queued `pending_physical_releases` if the desktop is unlocked.
    pub async fn reap_expired_leases(&self) -> Result<usize, AgentError> {
        self.reap_expired_leases_at(Instant::now()).await
    }

    /// Deterministic version of [`Self::reap_expired_leases`] accepting an explicit timestamp `now`.
    pub async fn reap_expired_leases_at(&self, now: Instant) -> Result<usize, AgentError> {
        let count = self
            .release_with_lock(move |guard| guard.reap_expired_at(now), true)
            .await?;
        if count > 0 {
            tracing::warn!(
                count,
                "reaped expired key hold leases / flushed pending key releases"
            );
        }
        Ok(count)
    }

    /// Retries `key_up` for any keys recorded in `pending_physical_releases` (skipped while
    /// the desktop remains locked). Returns the number of physical keys successfully released.
    pub async fn flush_pending_physical_releases(&self) -> Result<usize, AgentError> {
        let backend = Arc::clone(&self.backend);
        let leases = Arc::clone(&self.leases);
        tokio::task::spawn_blocking(move || {
            let mut guard = leases
                .lock()
                .map_err(|_| AgentError::Platform("key lease mutex poisoned".to_owned()))?;
            flush_pending_locked(&mut guard, &*backend)
        })
        .await
        .map_err(|err| AgentError::Platform(format!("flush pending releases task failed: {err}")))?
    }

    /// Checks whether the desktop is locked:
    /// - If locked: immediately releases all held keys (queuing any failed `key_up`s).
    /// - If unlocked: flushes any queued `pending_physical_releases`.
    pub async fn handle_desktop_lock_check(&self) -> Result<usize, AgentError> {
        if self.check_desktop_locked().await? {
            self.release_all_with_reason(ReleaseReason::Sleep).await
        } else {
            self.flush_pending_physical_releases().await
        }
    }

    async fn release_with_lock<F>(
        &self,
        mutate: F,
        flush_pending: bool,
    ) -> Result<usize, AgentError>
    where
        F: FnOnce(&mut ActiveKeyLeaseManager) -> Vec<KeyCode> + Send + 'static,
    {
        let backend = Arc::clone(&self.backend);
        let leases = Arc::clone(&self.leases);
        tokio::task::spawn_blocking(move || {
            let mut guard = leases
                .lock()
                .map_err(|_| AgentError::Platform("key lease mutex poisoned".to_owned()))?;
            let keys = mutate(&mut guard);
            let mut released = emit_key_ups_locked(&mut guard, &*backend, &keys)?;
            if flush_pending {
                released += flush_pending_locked(&mut guard, &*backend)?;
            }
            Ok(released)
        })
        .await
        .map_err(|err| AgentError::Platform(format!("key release blocking task failed: {err}")))?
    }

    async fn check_desktop_locked(&self) -> Result<bool, AgentError> {
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || backend.is_desktop_locked())
            .await
            .map_err(|err| AgentError::Platform(format!("desktop lock check task failed: {err}")))?
    }

    fn prepare_keyboard_command(
        target_os: TargetOs,
        policy: &CapabilityPolicy,
        cmd: AgentCommand,
    ) -> Result<PreparedCommand, AgentError> {
        match cmd {
            AgentCommand::Hotkey {
                physical_or_logical,
                mods,
                press_or_tap,
            } => {
                if mods.len().saturating_add(1) > MAX_KEYS_PER_LEASE {
                    return Err(AgentError::StaleContext {
                        reason: format!(
                            "hotkey chord exceeds maximum of {MAX_KEYS_PER_LEASE} keys"
                        ),
                    });
                }
                let spec = HotkeySpec {
                    key: physical_or_logical,
                    mods,
                };
                Ok(PreparedCommand::Hotkey {
                    keys: spec.resolve_key_sequence(target_os),
                    press_or_tap,
                })
            }
            AgentCommand::NamedHotkey { id, press_or_tap } => {
                let spec =
                    policy
                        .find_named_hotkey(&id)
                        .ok_or_else(|| AgentError::PermissionDenied {
                            capability: Capability::NamedHotkeys,
                            reason: format!("named hotkey `{id}` is not in the local allowlist"),
                        })?;
                let keys = spec.resolve_key_sequence(target_os);
                if keys.len() > MAX_KEYS_PER_LEASE {
                    return Err(AgentError::StaleContext {
                        reason: format!(
                            "named hotkey `{id}` exceeds maximum of {MAX_KEYS_PER_LEASE} keys"
                        ),
                    });
                }
                Ok(PreparedCommand::Hotkey { keys, press_or_tap })
            }
            AgentCommand::KeyHold {
                lease_id,
                keys,
                mods,
                ttl_ms,
            } => {
                if keys.len().saturating_add(mods.len()) > MAX_KEYS_PER_LEASE {
                    return Err(AgentError::StaleContext {
                        reason: format!(
                            "key_hold exceeds maximum of {MAX_KEYS_PER_LEASE} keys per lease"
                        ),
                    });
                }
                let expanded = expand_keys_and_mods(keys, &mods, target_os);
                if expanded.is_empty() {
                    return Err(AgentError::StaleContext {
                        reason: "key_hold requires at least one key or modifier".to_owned(),
                    });
                }
                Ok(PreparedCommand::KeyHold {
                    lease_id,
                    keys: expanded,
                    ttl: ttl_ms.map(Duration::from_millis),
                })
            }
            _ => unreachable!("only keyboard commands are routed here"),
        }
    }

    fn validate_and_prepare(
        &self,
        policy: &CapabilityPolicy,
        cmd: AgentCommand,
    ) -> Result<PreparedCommand, AgentError> {
        match cmd {
            AgentCommand::Hotkey { .. }
            | AgentCommand::NamedHotkey { .. }
            | AgentCommand::KeyHold { .. } => {
                Self::prepare_keyboard_command(self.backend.target_os(), policy, cmd)
            }
            AgentCommand::TypeText { text } => {
                if text.len() > policy.max_text_len {
                    return Err(AgentError::PermissionDenied {
                        capability: Capability::ArbitraryText,
                        reason: format!(
                            "text length {} exceeds local policy limit of {} bytes",
                            text.len(),
                            policy.max_text_len
                        ),
                    });
                }
                Ok(PreparedCommand::TypeText { text })
            }
            AgentCommand::LaunchApp { id_or_name } => {
                let app = policy
                    .find_approved_app(&id_or_name)
                    .cloned()
                    .ok_or_else(|| AgentError::PermissionDenied {
                        capability: Capability::ApprovedAppLaunch,
                        reason: format!("application `{id_or_name}` is not in the local allowlist"),
                    })?;
                Ok(PreparedCommand::LaunchApp(app))
            }
            AgentCommand::RunProcess { executable, args } if !executable.trim().is_empty() => {
                Ok(PreparedCommand::RunProcess { executable, args })
            }
            AgentCommand::RunProcess { .. } => Err(AgentError::StaleContext {
                reason: "run_process executable path cannot be empty".to_owned(),
            }),
            AgentCommand::RunShell { command } if !command.trim().is_empty() => {
                Ok(PreparedCommand::RunShell { command })
            }
            AgentCommand::RunShell { .. } => Err(AgentError::StaleContext {
                reason: "run_shell command cannot be empty".to_owned(),
            }),
            AgentCommand::Media(media) => Ok(PreparedCommand::Media(media)),
            AgentCommand::SelectMediaSource { source_id } => {
                let normalized = source_id.and_then(|s| {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_owned())
                    }
                });
                if normalized
                    .as_deref()
                    .is_some_and(|s| s.len() > 128 || s.chars().any(char::is_control))
                {
                    return Err(AgentError::StaleContext {
                        reason: "media source_id must be <= 128 bytes without control characters"
                            .to_owned(),
                    });
                }
                Ok(PreparedCommand::SelectMediaSource {
                    source_id: normalized,
                })
            }
            AgentCommand::VolumeSet {
                target,
                level_0_to_1000,
            } if level_0_to_1000 <= MAX_VOLUME_LEVEL => Ok(PreparedCommand::VolumeSet {
                target,
                level_0_to_1000,
            }),
            AgentCommand::VolumeSet {
                level_0_to_1000, ..
            } => Err(AgentError::StaleContext {
                reason: format!(
                    "volume level {level_0_to_1000} exceeds maximum {MAX_VOLUME_LEVEL}"
                ),
            }),
            AgentCommand::VolumeStep { target, delta }
                if delta.unsigned_abs() <= MAX_VOLUME_LEVEL =>
            {
                Ok(PreparedCommand::VolumeStep { target, delta })
            }
            AgentCommand::VolumeStep { delta, .. } => Err(AgentError::StaleContext {
                reason: format!(
                    "volume step delta {delta} outside valid range -{MAX_VOLUME_LEVEL}..={MAX_VOLUME_LEVEL}"
                ),
            }),
            AgentCommand::GetMasterVolume => Ok(PreparedCommand::GetMasterVolume),
            AgentCommand::GetNowPlaying => Ok(PreparedCommand::GetNowPlaying),
            AgentCommand::GetStats => Ok(PreparedCommand::GetStats),
            AgentCommand::GetIdleMs => Ok(PreparedCommand::GetIdleMs),
            AgentCommand::GetForegroundApp => Ok(PreparedCommand::GetForegroundApp),
            AgentCommand::KeyRelease { .. } | AgentCommand::ReleaseAll => {
                unreachable!("release commands are handled before validation")
            }
        }
    }

    async fn run_blocking_checked<T, F>(
        &self,
        op: &'static str,
        req: PolicyRequirement,
        started: Arc<AtomicBool>,
        f: F,
    ) -> Result<T, AgentError>
    where
        T: Send + 'static,
        F: FnOnce(&B) -> Result<T, AgentError> + Send + 'static,
    {
        let backend = Arc::clone(&self.backend);
        let policy_lock = Arc::clone(&self.policy);
        let (mut cancel_guard, cancelled) = BlockingCancelGuard::new();

        let result = tokio::task::spawn_blocking(move || {
            if cancelled.load(Ordering::Acquire) {
                return Err(AgentError::Cancelled {
                    reason: format!("{op} cancelled before starting"),
                });
            }
            check_policy_and_lock_sync(&policy_lock, &*backend, req)?;
            started.store(true, Ordering::Release);
            f(&backend)
        })
        .await
        .map_err(|err| AgentError::Platform(format!("{op} task failed: {err}")))?;

        cancel_guard.disarm();
        result
    }

    async fn dispatch_prepared(
        &self,
        session_id: u64,
        req: PolicyRequirement,
        prepared: PreparedCommand,
        started: Arc<AtomicBool>,
    ) -> Result<AgentResponse, AgentError> {
        match prepared {
            PreparedCommand::Hotkey {
                keys,
                press_or_tap: HotkeyMode::Tap,
            } => {
                self.execute_tap(session_id, req, keys, started).await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::Hotkey {
                keys,
                press_or_tap: HotkeyMode::Press { lease_id, ttl_ms },
            } => {
                let ttl = ttl_ms.map(Duration::from_millis);
                let granted_ms = self
                    .execute_hold(session_id, req, lease_id, keys, ttl)
                    .await?;
                Ok(AgentResponse::KeyLeaseGranted {
                    lease_id,
                    expires_in_ms: granted_ms,
                })
            }
            PreparedCommand::KeyHold {
                lease_id,
                keys,
                ttl,
            } => {
                let granted_ms = self
                    .execute_hold(session_id, req, lease_id, keys, ttl)
                    .await?;
                Ok(AgentResponse::KeyLeaseGranted {
                    lease_id,
                    expires_in_ms: granted_ms,
                })
            }
            other => self.dispatch_non_key(req, other, started).await,
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn dispatch_non_key(
        &self,
        req: PolicyRequirement,
        prepared: PreparedCommand,
        started: Arc<AtomicBool>,
    ) -> Result<AgentResponse, AgentError> {
        match prepared {
            PreparedCommand::TypeText { text } => {
                self.run_blocking_checked("type_text", req, started, move |b| b.type_text(&text))
                    .await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::LaunchApp(app) => {
                self.run_blocking_checked("launch_app", req, started, move |b| b.launch_app(&app))
                    .await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::RunProcess { executable, args } => {
                self.run_blocking_checked("run_process", req, started, move |b| {
                    b.run_process(&executable, &args)
                })
                .await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::RunShell { command } => {
                self.run_blocking_checked("run_shell", req, started, move |b| {
                    b.run_shell(&command)
                })
                .await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::Media(cmd) => {
                self.run_blocking_checked("media_command", req, started, move |b| {
                    b.media_command(cmd)
                })
                .await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::SelectMediaSource { source_id } => {
                self.run_blocking_checked("select_media_source", req, started, move |b| {
                    b.select_media_source(source_id.as_deref())
                })
                .await?;
                Ok(AgentResponse::Ack)
            }
            PreparedCommand::VolumeSet {
                target,
                level_0_to_1000,
            } => {
                let state = self
                    .run_blocking_checked("volume_set", req, started, move |b| {
                        b.volume_set(&target, level_0_to_1000)
                    })
                    .await?;
                Ok(AgentResponse::Volume(state))
            }
            PreparedCommand::VolumeStep { target, delta } => {
                let state = self
                    .run_blocking_checked("volume_step", req, started, move |b| {
                        b.volume_step(&target, delta)
                    })
                    .await?;
                Ok(AgentResponse::Volume(state))
            }
            PreparedCommand::GetMasterVolume => {
                let (scalar, muted) = self
                    .run_blocking_checked(
                        "get_master_volume",
                        req,
                        started,
                        OsBackend::get_master_volume,
                    )
                    .await?;
                if !scalar.is_finite() {
                    return Err(AgentError::Platform(
                        "master volume scalar is non-finite".to_owned(),
                    ));
                }
                let level = (scalar.clamp(0.0, 1.0) * f32::from(MAX_VOLUME_LEVEL)).round() as u16;
                Ok(AgentResponse::Volume(crate::actions::VolumeState {
                    level_0_to_1000: Some(level.min(MAX_VOLUME_LEVEL)),
                    muted: Some(muted),
                }))
            }
            PreparedCommand::GetNowPlaying => {
                let mut info = self
                    .run_blocking_checked(
                        "get_now_playing",
                        req,
                        started,
                        OsBackend::get_now_playing,
                    )
                    .await?;
                if let Some(ref mut np) = info
                    && np
                        .thumbnail_bytes
                        .as_ref()
                        .is_some_and(|b| b.len() > crate::actions::MAX_NOW_PLAYING_THUMBNAIL_BYTES)
                {
                    np.thumbnail_bytes = None;
                }
                Ok(AgentResponse::NowPlaying(info))
            }
            PreparedCommand::GetStats => {
                let mut stats = self
                    .run_blocking_checked("collect_stats", req, started, OsBackend::collect_stats)
                    .await?;
                if !self.policy().window_metadata {
                    stats.foreground_app = None;
                    stats.foreground_title = None;
                }
                Ok(AgentResponse::Stats(stats))
            }
            PreparedCommand::GetIdleMs => {
                let idle = self
                    .run_blocking_checked("idle_ms", req, started, OsBackend::idle_ms)
                    .await?;
                Ok(AgentResponse::IdleMs(idle))
            }
            PreparedCommand::GetForegroundApp => {
                let info = self
                    .run_blocking_checked("foreground_app", req, started, OsBackend::foreground_app)
                    .await?;
                Ok(AgentResponse::ForegroundApp(info))
            }
            PreparedCommand::Hotkey { .. } | PreparedCommand::KeyHold { .. } => {
                unreachable!("keyboard commands are handled in dispatch_prepared")
            }
        }
    }

    async fn execute_tap(
        &self,
        session_id: u64,
        req: PolicyRequirement,
        keys: Vec<KeyCode>,
        started: Arc<AtomicBool>,
    ) -> Result<(), AgentError> {
        let backend = Arc::clone(&self.backend);
        let policy_lock = Arc::clone(&self.policy);
        let leases = Arc::clone(&self.leases);
        let ephemeral_id = Uuid::new_v4();
        let (mut cancel_guard, cancel_state) =
            HoldCancelGuard::new(ephemeral_id, Arc::clone(&backend), Arc::clone(&leases));

        let result = tokio::task::spawn_blocking(move || {
            let mut guard = leases
                .lock()
                .map_err(|_| AgentError::Platform("key lease mutex poisoned".to_owned()))?;

            if cancel_state.load(Ordering::Acquire) == HOLD_CANCELLED {
                return Err(AgentError::Cancelled {
                    reason: "hotkey tap cancelled before execution".to_owned(),
                });
            }
            check_policy_and_lock_sync(&policy_lock, &*backend, req)?;

            let resolved_keys: Vec<KeyCode> = keys
                .iter()
                .map(|k| backend.resolve_key_for_hold(k))
                .collect();

            let acquired = guard.acquire_lease(
                session_id,
                ephemeral_id,
                resolved_keys,
                Some(Duration::from_secs(5)),
            )?;

            started.store(true, Ordering::Release);

            let mut pressed_count = 0usize;
            let mut press_err: Option<AgentError> = None;

            for key in &acquired.keys_to_press {
                if cancel_state.load(Ordering::Acquire) == HOLD_CANCELLED {
                    press_err = Some(AgentError::Cancelled {
                        reason: "hotkey tap cancelled mid-press".to_owned(),
                    });
                    break;
                }
                match backend.key_down(key) {
                    Ok(()) => {
                        guard.clear_pending_physical_release(key);
                        pressed_count += 1;
                    }
                    Err(err) => {
                        press_err = Some(err);
                        break;
                    }
                }
            }

            // Always release the ephemeral lease while STILL holding `leases.lock()`.
            // Exclude only keys in `keys_to_press[pressed_count..]` that never went down.
            let unpressed = &acquired.keys_to_press[pressed_count..];
            let released_from_lease = guard.release_lease(ephemeral_id);
            let release_order = normalize_release_order(
                released_from_lease
                    .into_iter()
                    .filter(|k| !unpressed.contains(k))
                    .collect(),
            );
            let release_res = emit_key_ups_locked(&mut guard, &*backend, &release_order);

            if let Some(err) = press_err {
                return Err(err);
            }
            release_res.map(|_| ())
        })
        .await
        .map_err(|err| AgentError::Platform(format!("hotkey tap task failed: {err}")))?;

        cancel_guard.disarm();
        result
    }

    async fn execute_hold(
        &self,
        session_id: u64,
        req: PolicyRequirement,
        lease_id: Uuid,
        keys: Vec<KeyCode>,
        ttl: Option<Duration>,
    ) -> Result<u64, AgentError> {
        let backend = Arc::clone(&self.backend);
        let policy_lock = Arc::clone(&self.policy);
        let leases = Arc::clone(&self.leases);
        let (mut cancel_guard, cancel_state) =
            HoldCancelGuard::new(lease_id, Arc::clone(&backend), Arc::clone(&leases));

        let result = tokio::task::spawn_blocking(move || {
            let mut guard = leases
                .lock()
                .map_err(|_| AgentError::Platform("key lease mutex poisoned".to_owned()))?;

            if cancel_state.load(Ordering::Acquire) == HOLD_CANCELLED {
                return Err(AgentError::Cancelled {
                    reason: "key hold cancelled before execution".to_owned(),
                });
            }
            check_policy_and_lock_sync(&policy_lock, &*backend, req)?;

            // Resolve foreground layout scancode ONCE before acquiring the lease so
            // `key_down` and `key_up` target the exact same physical key even if the user
            // switches keyboard layouts mid-hold.
            let resolved_keys: Vec<KeyCode> = keys
                .iter()
                .map(|k| backend.resolve_key_for_hold(k))
                .collect();

            let acquired = guard.acquire_lease(session_id, lease_id, resolved_keys, ttl)?;

            // Release any keys dropped when replacing an existing lease.
            if !acquired.keys_to_release.is_empty()
                && let Err(err) =
                    emit_key_ups_locked(&mut guard, &*backend, &acquired.keys_to_release)
            {
                tracing::warn!(error = %err, "key_up failed while replacing key lease");
            }

            for (pressed_count, key) in acquired.keys_to_press.iter().enumerate() {
                if cancel_state.load(Ordering::Acquire) == HOLD_CANCELLED {
                    rollback_hold_locked(
                        &mut guard,
                        &*backend,
                        lease_id,
                        &acquired.keys_to_press[pressed_count..],
                    );
                    return Err(AgentError::Cancelled {
                        reason: "key hold cancelled during key_down".to_owned(),
                    });
                }
                if let Err(err) = backend.key_down(key) {
                    rollback_hold_locked(
                        &mut guard,
                        &*backend,
                        lease_id,
                        &acquired.keys_to_press[pressed_count..],
                    );
                    return Err(err);
                }
                guard.clear_pending_physical_release(key);
            }

            // Atomically transition PENDING -> COMPLETED while still holding `leases.lock()`.
            // If the async caller was cancelled/timed out right as the last `key_down` returned,
            // roll back immediately so zero stuck keys can escape.
            if cancel_state
                .compare_exchange(
                    HOLD_PENDING,
                    HOLD_COMPLETED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                rollback_hold_locked(&mut guard, &*backend, lease_id, &[]);
                return Err(AgentError::Cancelled {
                    reason: "key hold cancelled before completion".to_owned(),
                });
            }

            Ok(u64::try_from(acquired.effective_ttl.as_millis()).unwrap_or(u64::MAX))
        })
        .await
        .map_err(|err| AgentError::Platform(format!("key_hold task failed: {err}")))?;

        cancel_guard.disarm();
        result
    }
}

/// Re-checks local [`CapabilityPolicy`] and desktop-lock state right before executing an OS call
/// inside `spawn_blocking`, closing any TOCTOU window if policy was revoked or the desktop locked
/// while the task was queued.
fn check_policy_and_lock_sync<B: OsBackend>(
    policy_lock: &RwLock<CapabilityPolicy>,
    backend: &B,
    req: PolicyRequirement,
) -> Result<(), AgentError> {
    let (enabled, block_when_locked) = policy_lock.read().map_or((false, true), |guard| {
        (req.is_enabled(&guard), guard.block_input_when_locked)
    });
    let required_cap = req.primary_capability();
    if !enabled {
        return Err(AgentError::PermissionDenied {
            capability: required_cap,
            reason: format!("capability `{required_cap}` was revoked by local Agent policy"),
        });
    }
    if block_when_locked
        && req.requires_unlocked_desktop()
        && backend.is_desktop_locked().unwrap_or(true)
    {
        return Err(AgentError::PermissionDenied {
            capability: required_cap,
            reason: "desktop is locked; input injection disabled".to_owned(),
        });
    }
    Ok(())
}

/// Releases `lease_id` while `leases` mutex is already held, emitting `key_up` for every key
/// whose refcount reached 0 EXCEPT keys in `unpressed` (which never received `key_down`).
/// Carried-over keys from a replaced lease ARE included and released.
fn rollback_hold_locked<B: OsBackend>(
    guard: &mut ActiveKeyLeaseManager,
    backend: &B,
    lease_id: Uuid,
    unpressed: &[KeyCode],
) {
    let released_from_lease = guard.release_lease(lease_id);
    let rollback_keys = normalize_release_order(
        released_from_lease
            .into_iter()
            .filter(|k| !unpressed.contains(k))
            .collect(),
    );
    let _ = emit_key_ups_locked(guard, backend, &rollback_keys);
}

/// Emits best-effort `key_up` for all `keys` while holding `leases` mutex.
///
/// Any key whose `key_up` fails is recorded in `guard.pending_physical_releases` so it will be
/// retried automatically once input injection succeeds again (e.g., after desktop unlock).
/// If failures occur while the desktop is locked, logs a warning and returns `Ok(released)`.
fn emit_key_ups_locked<B: OsBackend>(
    guard: &mut ActiveKeyLeaseManager,
    backend: &B,
    keys: &[KeyCode],
) -> Result<usize, AgentError> {
    if keys.is_empty() {
        return Ok(0);
    }
    let mut released = 0usize;
    let mut first_err: Option<AgentError> = None;
    for key in keys {
        match backend.key_up(key) {
            Ok(()) => {
                guard.clear_pending_physical_release(key);
                released += 1;
            }
            Err(err) => {
                guard.record_pending_physical_release(*key);
                tracing::warn!(
                    ?key,
                    error = %err,
                    "best-effort key_up failed; queued in pending_physical_releases for retry"
                );
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_err {
        if backend.is_desktop_locked().unwrap_or(false) {
            tracing::warn!(
                released,
                attempted = keys.len(),
                pending = guard.pending_physical_release_count(),
                error = %err,
                "key_up failed while desktop is locked; leases cleared and keys queued for post-unlock retry"
            );
            return Ok(released);
        }
        Err(err)
    } else {
        Ok(released)
    }
}

/// Retries `key_up` for all keys queued in `pending_physical_releases` once the desktop is unlocked.
fn flush_pending_locked<B: OsBackend>(
    guard: &mut ActiveKeyLeaseManager,
    backend: &B,
) -> Result<usize, AgentError> {
    let pending = guard.pending_physical_releases();
    if pending.is_empty() {
        return Ok(0);
    }
    if backend.is_desktop_locked().unwrap_or(true) {
        return Ok(0);
    }
    emit_key_ups_locked(guard, backend, &pending)
}

/// Simple cancellation flag guard for non-lease blocking tasks.
struct BlockingCancelGuard {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl BlockingCancelGuard {
    fn new() -> (Self, Arc<AtomicBool>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        (
            Self {
                cancelled: Arc::clone(&cancelled),
                armed: true,
            },
            cancelled,
        )
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BlockingCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

/// Drop guard that cancels an in-flight `spawn_blocking` key hold/tap when the async future
/// is dropped or timed out, and schedules an immediate release if the blocking task finished
/// right before the drop occurred.
struct HoldCancelGuard<B: OsBackend> {
    state: Arc<AtomicU8>,
    armed: bool,
    lease_id: Uuid,
    backend: Arc<B>,
    leases: Arc<Mutex<ActiveKeyLeaseManager>>,
}

impl<B: OsBackend> HoldCancelGuard<B> {
    fn new(
        lease_id: Uuid,
        backend: Arc<B>,
        leases: Arc<Mutex<ActiveKeyLeaseManager>>,
    ) -> (Self, Arc<AtomicU8>) {
        let state = Arc::new(AtomicU8::new(HOLD_PENDING));
        (
            Self {
                state: Arc::clone(&state),
                armed: true,
                lease_id,
                backend,
                leases,
            },
            state,
        )
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<B: OsBackend> Drop for HoldCancelGuard<B> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let prev = self.state.swap(HOLD_CANCELLED, Ordering::AcqRel);
        if prev == HOLD_COMPLETED {
            let lease_id = self.lease_id;
            let backend = Arc::clone(&self.backend);
            let leases = Arc::clone(&self.leases);
            let cleanup = move || {
                if let Ok(mut guard) = leases.lock() {
                    let keys = guard.release_lease(lease_id);
                    let _ = emit_key_ups_locked(&mut guard, &*backend, &keys);
                }
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn_blocking(cleanup));
            } else {
                cleanup();
            }
        }
    }
}

enum PreparedCommand {
    Hotkey {
        keys: Vec<KeyCode>,
        press_or_tap: HotkeyMode,
    },
    KeyHold {
        lease_id: Uuid,
        keys: Vec<KeyCode>,
        ttl: Option<Duration>,
    },
    TypeText {
        text: String,
    },
    LaunchApp(crate::capabilities::ApprovedApp),
    RunProcess {
        executable: String,
        args: Vec<String>,
    },
    RunShell {
        command: String,
    },
    Media(crate::actions::MediaCmd),
    SelectMediaSource {
        source_id: Option<String>,
    },
    VolumeSet {
        target: crate::actions::VolumeTarget,
        level_0_to_1000: u16,
    },
    VolumeStep {
        target: crate::actions::VolumeTarget,
        delta: i16,
    },
    GetMasterVolume,
    GetNowPlaying,
    GetStats,
    GetIdleMs,
    GetForegroundApp,
}

#[derive(Debug, Clone, Copy)]
enum PolicyRequirement {
    Single(Capability),
    NowPlayingRead,
}

impl PolicyRequirement {
    const fn is_enabled(self, policy: &CapabilityPolicy) -> bool {
        match self {
            Self::Single(cap) => policy.is_enabled(cap),
            Self::NowPlayingRead => policy.media_control || policy.window_metadata,
        }
    }

    const fn requires_unlocked_desktop(self) -> bool {
        match self {
            Self::Single(cap) => cap.requires_unlocked_desktop(),
            Self::NowPlayingRead => true,
        }
    }

    const fn primary_capability(self) -> Capability {
        match self {
            Self::Single(cap) => cap,
            Self::NowPlayingRead => Capability::MediaControl,
        }
    }
}

impl PreparedCommand {
    /// Returns `true` if a timeout after OS execution begins leaves the side-effect outcome
    /// genuinely unknown (unlike read-only queries or holds which roll back cleanly).
    const fn is_non_rollback_side_effect(&self) -> bool {
        matches!(
            self,
            Self::Hotkey {
                press_or_tap: HotkeyMode::Tap,
                ..
            } | Self::TypeText { .. }
                | Self::LaunchApp(_)
                | Self::RunProcess { .. }
                | Self::RunShell { .. }
                | Self::Media(_)
                | Self::VolumeSet { .. }
                | Self::VolumeStep { .. }
        )
    }
}

const fn policy_requirement(cmd: &AgentCommand) -> PolicyRequirement {
    match cmd {
        AgentCommand::Hotkey { .. }
        | AgentCommand::KeyHold { .. }
        | AgentCommand::KeyRelease { .. }
        | AgentCommand::ReleaseAll => PolicyRequirement::Single(Capability::ArbitraryKeyboard),
        AgentCommand::NamedHotkey { .. } => PolicyRequirement::Single(Capability::NamedHotkeys),
        AgentCommand::TypeText { .. } => PolicyRequirement::Single(Capability::ArbitraryText),
        AgentCommand::LaunchApp { .. } => PolicyRequirement::Single(Capability::ApprovedAppLaunch),
        AgentCommand::RunProcess { .. } => PolicyRequirement::Single(Capability::ArbitraryProcess),
        AgentCommand::RunShell { .. } => PolicyRequirement::Single(Capability::ShellExecution),
        AgentCommand::Media(_) | AgentCommand::SelectMediaSource { .. } => {
            PolicyRequirement::Single(Capability::MediaControl)
        }
        AgentCommand::VolumeSet { .. } | AgentCommand::VolumeStep { .. } => {
            PolicyRequirement::Single(Capability::VolumeControl)
        }
        AgentCommand::GetMasterVolume | AgentCommand::GetStats | AgentCommand::GetIdleMs => {
            PolicyRequirement::Single(Capability::HealthTelemetry)
        }
        AgentCommand::GetNowPlaying => PolicyRequirement::NowPlayingRead,
        AgentCommand::GetForegroundApp => PolicyRequirement::Single(Capability::WindowMetadata),
    }
}

fn expand_keys_and_mods(
    keys: Vec<KeyCode>,
    mods: &[Modifier],
    target_os: TargetOs,
) -> Vec<KeyCode> {
    let mut combined: Vec<KeyCode> = resolve_modifiers(mods, target_os)
        .into_iter()
        .map(KeyCode::Physical)
        .collect();
    combined.extend(keys);
    normalize_press_order(combined)
}
