//! Multi-target Agent registry and immutable [`ActionContext`] routing (`docs/ARCHITECTURE.md` §2.4).
//!
//! Guarantees:
//! - Switching `active_target` affects **new** interactions only.
//! - Each registered target carries a distinct monotonic `target_session: u64` generation;
//!   dispatch validates `ctx.target_session == current_generation` (returning
//!   [`AgentError::StaleContext`] if the target was replaced).
//! - Dispatch always routes to `ctx.target_id` and NEVER silently reroutes when offline
//!   (returns [`AgentError::HostOffline`]).
//! - Emergency/disconnect lease releases run concurrently across targets with bounded timeouts.
//! - Zero locks are ever held across `.await`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use futures_util::future::join_all;
use openplaten_agent::{
    ActionContext, AgentCommand, AgentError, AgentExecutor, AgentResponse, AudioAppInfo,
    CapabilityMap, OsBackend,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Per-target timeout enforced during concurrent teardown/emergency key-lease releases.
pub const PER_TARGET_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// Boxed `Send` future alias for object-safe async target traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors returned by target-management operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RouterError {
    /// Requested target identifier is not registered.
    #[error("unknown target `{0}`")]
    UnknownTarget(String),
}

/// Trait implemented by local standalone and future remote TLS WebSocket OS Agents.
pub trait TargetAgent: Send + Sync {
    /// Stable target identifier (e.g. `"local"`, `"workstation"`, `"macbook"`).
    fn target_id(&self) -> &str;

    /// Returns `true` if this target is currently reachable/online.
    fn is_online(&self) -> bool;

    /// Monotonic Hub↔Agent session identifier reported by this target.
    fn target_session(&self) -> u64;

    /// Query the target's live effective [`CapabilityMap`].
    fn capabilities(&self) -> BoxFuture<'_, CapabilityMap>;

    /// Execute an [`AgentCommand`] under its immutable [`ActionContext`].
    fn execute<'a>(
        &'a self,
        ctx: &'a ActionContext,
        cmd: AgentCommand,
    ) -> BoxFuture<'a, Result<AgentResponse, AgentError>>;

    /// Release all held key leases owned by `session_id` on this target.
    fn release_session(&self, session_id: u64) -> BoxFuture<'_, Result<usize, AgentError>>;

    /// Emergency release of all held keys on this target.
    fn release_all(&self) -> BoxFuture<'_, Result<usize, AgentError>>;

    /// List active per-application audio sessions on this target, when supported.
    fn list_audio_apps(&self) -> BoxFuture<'_, Result<Vec<AudioAppInfo>, AgentError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// In-process [`TargetAgent`] wrapping a [`openplaten_agent::AgentExecutor`] (used for standalone mode
/// and deterministic integration tests).
#[derive(Debug)]
pub struct LocalAgentTarget<B: OsBackend> {
    id: String,
    executor: AgentExecutor<B>,
    online: AtomicBool,
    target_session: AtomicU64,
}

impl<B: OsBackend> LocalAgentTarget<B> {
    /// Construct a new online local target agent.
    #[must_use]
    pub fn new(id: impl Into<String>, executor: AgentExecutor<B>) -> Self {
        Self {
            id: id.into(),
            executor,
            online: AtomicBool::new(true),
            target_session: AtomicU64::new(1),
        }
    }

    /// Borrow the underlying [`AgentExecutor`].
    #[must_use]
    pub fn executor(&self) -> &AgentExecutor<B> {
        &self.executor
    }

    /// Toggle whether this target reports as online (useful for offline/failover tests).
    pub fn set_online(&self, online: bool) {
        self.online.store(online, Ordering::Release);
    }

    /// Advance the target session counter (e.g. on reconnect).
    pub fn bump_target_session(&self) -> u64 {
        self.target_session.fetch_add(1, Ordering::AcqRel) + 1
    }
}

impl<B: OsBackend> TargetAgent for LocalAgentTarget<B> {
    fn target_id(&self) -> &str {
        &self.id
    }

    fn is_online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    fn target_session(&self) -> u64 {
        self.target_session.load(Ordering::Acquire)
    }

    fn capabilities(&self) -> BoxFuture<'_, CapabilityMap> {
        Box::pin(async move { self.executor.capabilities().await })
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ActionContext,
        cmd: AgentCommand,
    ) -> BoxFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move { self.executor.execute(ctx, cmd).await })
    }

    fn release_session(&self, session_id: u64) -> BoxFuture<'_, Result<usize, AgentError>> {
        Box::pin(async move { self.executor.release_session(session_id).await })
    }

    fn release_all(&self) -> BoxFuture<'_, Result<usize, AgentError>> {
        Box::pin(async move { self.executor.release_all().await })
    }

    fn list_audio_apps(&self) -> BoxFuture<'_, Result<Vec<AudioAppInfo>, AgentError>> {
        Box::pin(async move { self.executor.list_audio_apps().await })
    }
}

/// Serializable summary of a registered target agent for the Control API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    /// Stable target identifier.
    pub target_id: String,
    /// Whether the target is currently online.
    pub online: bool,
    /// Whether this target is currently the Hub's `active_target`.
    pub active: bool,
    /// Current distinct monotonic Hub↔Agent target generation.
    pub target_session: u64,
    /// Effective capability availability map reported by the target.
    pub capabilities: CapabilityMap,
}

#[derive(Clone)]
struct RegisteredTarget {
    generation: u64,
    agent: Arc<dyn TargetAgent>,
    session_cancel: Option<CancellationToken>,
}

#[derive(Default)]
struct RegistryInner {
    next_generation: u64,
    targets: BTreeMap<String, RegisteredTarget>,
    active_target: Option<String>,
}

/// Thread-safe registry of named target agents with atomically allocated per-target monotonic
/// `target_session` generations and strict non-rerouting dispatch semantics.
pub struct TargetRegistry {
    inner: RwLock<RegistryInner>,
}

impl Default for TargetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TargetRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (count, active) = self
            .inner
            .read()
            .map_or((0, None), |g| (g.targets.len(), g.active_target.clone()));
        f.debug_struct("TargetRegistry")
            .field("target_count", &count)
            .field("active_target", &active)
            .finish_non_exhaustive()
    }
}

impl TargetRegistry {
    /// Create an empty [`TargetRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(RegistryInner::default()),
        }
    }

    /// Register or replace a target agent, atomically allocating a fresh monotonic
    /// `target_session` generation under the registry write lock.
    pub fn register(&self, target: Arc<dyn TargetAgent>) -> u64 {
        self.register_with_hooks(target, None, |_| {})
    }

    /// Register or replace a target agent with an optional session [`CancellationToken`]
    /// (cancelled automatically if a newer connection replaces this `target_id`) and a
    /// synchronous callback invoked with the newly allocated `generation` **before** the
    /// target becomes visible to concurrent dispatchers.
    pub fn register_with_hooks<F>(
        &self,
        target: Arc<dyn TargetAgent>,
        session_cancel: Option<CancellationToken>,
        on_generation: F,
    ) -> u64
    where
        F: FnOnce(u64),
    {
        let (generation, displaced_cancel) = if let Ok(mut guard) = self.inner.write() {
            guard.next_generation = guard.next_generation.saturating_add(1);
            let generation = guard.next_generation;
            on_generation(generation);

            let id = target.target_id().to_owned();
            let displaced = guard.targets.insert(
                id.clone(),
                RegisteredTarget {
                    generation,
                    agent: target,
                    session_cancel,
                },
            );
            if guard.active_target.is_none() {
                guard.active_target = Some(id);
            }
            (generation, displaced.and_then(|d| d.session_cancel))
        } else {
            (0, None)
        };

        if let Some(prev_cancel) = displaced_cancel {
            prev_cancel.cancel();
        }
        generation
    }

    /// Remove a target agent by identifier. Returns `true` if it was present.
    pub fn unregister(&self, target_id: &str) -> bool {
        if let Ok(mut guard) = self.inner.write() {
            let removed = guard.targets.remove(target_id).is_some();
            if guard.active_target.as_deref() == Some(target_id) {
                guard.active_target = guard.targets.keys().next().cloned();
            }
            removed
        } else {
            false
        }
    }

    /// Remove a target agent ONLY if its registered `target_session` generation still matches
    /// `expected_generation` (prevents a slow-closing old remote agent from unregistering a
    /// newly reconnected session). Note: preserves `active_target` if set to `target_id` so
    /// subsequent dispatches fail explicitly with `HostOffline` rather than silently rerouting!
    pub fn unregister_if_generation(&self, target_id: &str, expected_generation: u64) -> bool {
        if let Ok(mut guard) = self.inner.write()
            && guard
                .targets
                .get(target_id)
                .is_some_and(|entry| entry.generation == expected_generation)
        {
            guard.targets.remove(target_id);
            true
        } else {
            false
        }
    }

    /// Return the currently selected `active_target` identifier, if any.
    #[must_use]
    pub fn active_target_id(&self) -> Option<String> {
        self.inner.read().ok().and_then(|g| g.active_target.clone())
    }

    /// Return the number of registered target agents.
    #[must_use]
    pub fn target_count(&self) -> usize {
        self.inner.read().map_or(0, |g| g.targets.len())
    }

    /// Switch `active_target` to a registered target identifier.
    ///
    /// Only affects *new* interactions; already-captured [`ActionContext`]s keep their
    /// original `target_id` and `target_session`.
    pub fn set_active_target(&self, target_id: &str) -> Result<String, RouterError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| RouterError::UnknownTarget(target_id.to_owned()))?;
        if !guard.targets.contains_key(target_id) {
            return Err(RouterError::UnknownTarget(target_id.to_owned()));
        }
        let owned = target_id.to_owned();
        guard.active_target = Some(owned.clone());
        Ok(owned)
    }

    /// Advance `active_target` to the next registered target in lexicographic order.
    #[must_use]
    pub fn cycle_active_target(&self) -> Option<String> {
        let mut guard = self.inner.write().ok()?;
        if guard.targets.is_empty() {
            return None;
        }
        let keys: Vec<String> = guard.targets.keys().cloned().collect();
        let next = match guard.active_target.as_deref() {
            Some(current) => match keys.iter().position(|k| k == current) {
                Some(idx) => keys[(idx + 1) % keys.len()].clone(),
                None => keys[0].clone(),
            },
            None => keys[0].clone(),
        };
        guard.active_target = Some(next.clone());
        Some(next)
    }

    /// Capture an immutable [`ActionContext`] at interaction start.
    ///
    /// Resolves `target_override` or the current `active_target` once, verifies the target is
    /// online, and stamps the target's distinct monotonic `target_session` generation.
    pub fn resolve_action_context(
        &self,
        deck_id: &str,
        scene_revision: u64,
        target_override: Option<&str>,
        deadline: Option<SystemTime>,
    ) -> Result<ActionContext, AgentError> {
        let entry = {
            let guard = self.inner.read().map_err(|_| AgentError::HostOffline)?;
            let target_id = match target_override {
                Some(id) => id,
                None => guard
                    .active_target
                    .as_deref()
                    .ok_or(AgentError::HostOffline)?,
            };
            guard
                .targets
                .get(target_id)
                .cloned()
                .ok_or(AgentError::HostOffline)?
        };

        if !entry.agent.is_online() {
            return Err(AgentError::HostOffline);
        }

        Ok(ActionContext {
            deck_id: deck_id.to_owned(),
            interaction_id: Uuid::new_v4(),
            scene_revision,
            target_id: entry.agent.target_id().to_owned(),
            target_session: entry.generation,
            deadline,
        })
    }

    /// Dispatch `cmd` to the exact target named in `ctx.target_id`, verifying that the target
    /// is online and still matches `ctx.target_session` (returning [`AgentError::StaleContext`]
    /// if the target was replaced, and [`AgentError::HostOffline`] if offline or missing).
    pub async fn dispatch(
        &self,
        ctx: &ActionContext,
        cmd: AgentCommand,
    ) -> Result<AgentResponse, AgentError> {
        let entry = {
            let guard = self.inner.read().map_err(|_| AgentError::HostOffline)?;
            guard
                .targets
                .get(&ctx.target_id)
                .cloned()
                .ok_or(AgentError::HostOffline)?
        };

        if entry.generation != ctx.target_session {
            return Err(AgentError::StaleContext {
                reason: format!(
                    "target `{}` generation {} superseded by {}",
                    ctx.target_id, ctx.target_session, entry.generation
                ),
            });
        }

        if !entry.agent.is_online() {
            return Err(AgentError::HostOffline);
        }

        entry.agent.execute(ctx, cmd).await
    }

    /// Query active per-application audio sessions on `target_id` without rerouting.
    pub async fn list_audio_apps_for(
        &self,
        target_id: &str,
    ) -> Result<Vec<AudioAppInfo>, AgentError> {
        let entry = {
            let guard = self.inner.read().map_err(|_| AgentError::HostOffline)?;
            guard
                .targets
                .get(target_id)
                .cloned()
                .ok_or(AgentError::HostOffline)?
        };
        if !entry.agent.is_online() {
            return Err(AgentError::HostOffline);
        }
        entry.agent.list_audio_apps().await
    }

    /// Release a list of specific held `(ActionContext, lease_id)` pairs concurrently across
    /// their exact resolved targets with a per-target timeout (used on deck disconnect/cancel).
    pub async fn release_leases_concurrently(&self, leases: Vec<(ActionContext, Uuid)>) -> usize {
        if leases.is_empty() {
            return 0;
        }

        let futs = leases.into_iter().map(|(ctx, lease_id)| async move {
            match tokio::time::timeout(
                PER_TARGET_RELEASE_TIMEOUT,
                self.dispatch(&ctx, AgentCommand::KeyRelease { lease_id }),
            )
            .await
            {
                Ok(Ok(AgentResponse::KeysReleased { count })) => count,
                Ok(Ok(_)) => 0,
                Ok(Err(err)) => {
                    tracing::warn!(
                        target_id = %ctx.target_id,
                        %lease_id,
                        error = %err,
                        "best-effort key lease release failed"
                    );
                    0
                }
                Err(_) => {
                    tracing::warn!(
                        target_id = %ctx.target_id,
                        %lease_id,
                        "key lease release timed out"
                    );
                    0
                }
            }
        });

        join_all(futs).await.into_iter().sum()
    }

    /// Release all held key leases owned by `session_id` concurrently across EVERY registered
    /// target, enforcing [`PER_TARGET_RELEASE_TIMEOUT`] per target.
    pub async fn release_session_all_targets(&self, session_id: u64) -> usize {
        let snapshot: Vec<Arc<dyn TargetAgent>> = self
            .inner
            .read()
            .map_or_default(|g| g.targets.values().map(|r| Arc::clone(&r.agent)).collect());

        let futs = snapshot.into_iter().map(|target| async move {
            match tokio::time::timeout(
                PER_TARGET_RELEASE_TIMEOUT,
                target.release_session(session_id),
            )
            .await
            {
                Ok(Ok(count)) => count,
                Ok(Err(err)) => {
                    tracing::warn!(
                        target_id = target.target_id(),
                        session_id,
                        error = %err,
                        "best-effort release_session failed on target"
                    );
                    0
                }
                Err(_) => {
                    tracing::warn!(
                        target_id = target.target_id(),
                        session_id,
                        "release_session timed out on target"
                    );
                    0
                }
            }
        });

        join_all(futs).await.into_iter().sum()
    }

    /// Emergency release of ALL held keys concurrently across EVERY registered target.
    pub async fn release_all_targets(&self) -> usize {
        let snapshot: Vec<Arc<dyn TargetAgent>> = self
            .inner
            .read()
            .map_or_default(|g| g.targets.values().map(|r| Arc::clone(&r.agent)).collect());

        let futs = snapshot.into_iter().map(|target| async move {
            match tokio::time::timeout(PER_TARGET_RELEASE_TIMEOUT, target.release_all()).await {
                Ok(Ok(count)) => count,
                Ok(Err(err)) => {
                    tracing::warn!(
                        target_id = target.target_id(),
                        error = %err,
                        "best-effort release_all failed on target"
                    );
                    0
                }
                Err(_) => {
                    tracing::warn!(
                        target_id = target.target_id(),
                        "release_all timed out on target"
                    );
                    0
                }
            }
        });

        join_all(futs).await.into_iter().sum()
    }

    /// List all registered targets along with their live capability maps.
    pub async fn list_targets(&self) -> Vec<TargetInfo> {
        let (snapshot, active_id) = self.inner.read().map_or_else(
            |_| (Vec::new(), None),
            |g| {
                (
                    g.targets.values().cloned().collect::<Vec<_>>(),
                    g.active_target.clone(),
                )
            },
        );

        let mut out = Vec::with_capacity(snapshot.len());
        for entry in snapshot {
            let id = entry.agent.target_id().to_owned();
            let online = entry.agent.is_online();
            let capabilities = if online {
                entry.agent.capabilities().await
            } else {
                CapabilityMap::new()
            };
            out.push(TargetInfo {
                active: active_id.as_deref() == Some(id.as_str()),
                target_id: id,
                online,
                target_session: entry.generation,
                capabilities,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openplaten_agent::{
        Capability, CapabilityPolicy, MediaCmd, MockEvent, MockOsBackend, TargetOs,
    };

    fn make_mock_target(id: &str) -> Arc<LocalAgentTarget<MockOsBackend>> {
        let mut policy = CapabilityPolicy::default();
        policy.grant(Capability::MediaControl);
        policy.grant(Capability::ArbitraryKeyboard);
        let exec = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
        Arc::new(LocalAgentTarget::new(id, exec))
    }

    #[tokio::test]
    async fn never_silently_reroutes_and_enforces_target_generation() {
        let registry = TargetRegistry::new();
        let a = make_mock_target("target-a");
        let b = make_mock_target("target-b");
        let gen_a1 = registry.register(Arc::clone(&a) as Arc<dyn TargetAgent>);
        let gen_b = registry.register(Arc::clone(&b) as Arc<dyn TargetAgent>);
        assert_ne!(gen_a1, gen_b);

        let ctx = registry
            .resolve_action_context("deck-1", 1, None, None)
            .expect("resolve target-a");
        assert_eq!(ctx.target_id, "target-a");
        assert_eq!(ctx.target_session, gen_a1);

        // Switch active_target to B and take A offline
        registry.set_active_target("target-b").expect("switch to b");
        a.set_online(false);

        let err = registry
            .dispatch(&ctx, AgentCommand::Media(MediaCmd::PlayPause))
            .await
            .expect_err("must fail with HostOffline, never reroute to B");
        assert_eq!(err, AgentError::HostOffline);
        assert_eq!(b.executor().backend().events(), Vec::<MockEvent>::new());

        // Replace target-a with a fresh registration -> stale ActionContext MUST return StaleContext
        let a_replacement = make_mock_target("target-a");
        let gen_a2 = registry.register(Arc::clone(&a_replacement) as Arc<dyn TargetAgent>);
        assert!(gen_a2 > gen_a1);
        let stale_err = registry
            .dispatch(&ctx, AgentCommand::Media(MediaCmd::PlayPause))
            .await
            .expect_err("stale target generation must return StaleContext");
        assert!(matches!(stale_err, AgentError::StaleContext { .. }));
        assert_eq!(
            a_replacement.executor().backend().events(),
            Vec::<MockEvent>::new()
        );

        // New interactions resolve to B cleanly
        let ctx_b = registry
            .resolve_action_context("deck-1", 1, None, None)
            .expect("resolve target-b");
        assert_eq!(ctx_b.target_id, "target-b");
        assert_eq!(ctx_b.target_session, gen_b);
        registry
            .dispatch(&ctx_b, AgentCommand::Media(MediaCmd::PlayPause))
            .await
            .expect("dispatch to B");
        assert_eq!(
            b.executor().backend().events(),
            vec![MockEvent::Media(MediaCmd::PlayPause)]
        );
    }

    #[test]
    fn cycle_active_target_recovers_to_first_when_current_is_offline_and_cancels_displaced() {
        let registry = TargetRegistry::new();
        let tok1 = CancellationToken::new();
        let tok2 = CancellationToken::new();

        let gen1 = registry.register_with_hooks(
            make_mock_target("alpha") as Arc<dyn TargetAgent>,
            Some(tok1.clone()),
            |_| {},
        );
        let _ = registry.register(make_mock_target("beta") as Arc<dyn TargetAgent>);

        // Replacing "alpha" MUST cancel tok1!
        let gen2 = registry.register_with_hooks(
            make_mock_target("alpha") as Arc<dyn TargetAgent>,
            Some(tok2.clone()),
            |_| {},
        );
        assert!(gen2 > gen1);
        assert!(tok1.is_cancelled());
        assert!(!tok2.is_cancelled());

        // Set active_target to "alpha", then unregister_if_generation so active_target is stale/offline.
        registry.set_active_target("alpha").expect("set alpha");
        assert!(registry.unregister_if_generation("alpha", gen2));
        assert_eq!(registry.active_target_id().as_deref(), Some("alpha"));

        // Register "gamma" -> live targets are ["beta", "gamma"].
        // Cycling from offline "alpha" MUST land on keys[0] ("beta"), NOT keys[1] ("gamma")!
        let _ = registry.register(make_mock_target("gamma") as Arc<dyn TargetAgent>);
        assert_eq!(registry.cycle_active_target().as_deref(), Some("beta"));
        assert_eq!(registry.cycle_active_target().as_deref(), Some("gamma"));
        assert_eq!(registry.cycle_active_target().as_deref(), Some("beta"));
    }
}
