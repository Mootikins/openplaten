//! Reference-counted stuck-key safety lease manager (`docs/ARCHITECTURE.md` §4.3).
//!
//! Every held key or modifier injected by the Agent is bound to `(session_id, lease_id)`
//! with a bounded maximum hold TTL. If the Hub session drops, the desktop locks, a lease
//! is explicitly released, or the TTL expires, [`ActiveKeyLeaseManager`] returns the exact
//! keys that must receive a physical `key_up` event—guaranteeing zero stuck keys.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::actions::KeyCode;
use crate::capabilities::AgentError;

/// Default maximum hold TTL when none is explicitly configured (30 seconds).
pub const DEFAULT_MAX_HOLD_TTL: Duration = Duration::from_secs(30);

/// Default hold TTL applied when a hold command omits an explicit TTL (15 seconds).
pub const DEFAULT_HOLD_TTL: Duration = Duration::from_secs(15);

/// Default maximum number of simultaneous active key leases.
pub const DEFAULT_MAX_LEASES: usize = 64;

/// Maximum number of keys allowed in a single key lease (prevents unbounded chords and $O(N^2)$ scans).
pub const MAX_KEYS_PER_LEASE: usize = 16;

#[derive(Debug, Clone)]
struct ActiveLease {
    session_id: u64,
    keys: Vec<KeyCode>,
    expires_at: Instant,
}

/// Outcome of acquiring or updating a key lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAcquireResult {
    /// Keys whose global hold refcount transitioned `0 -> 1` and must receive `key_down`
    /// (ordered: modifiers first, regular keys second).
    pub keys_to_press: Vec<KeyCode>,
    /// Keys whose global hold refcount transitioned `1 -> 0` (e.g., if updating an existing
    /// lease with fewer keys) and must receive `key_up` (ordered: regular keys first, modifiers last).
    pub keys_to_release: Vec<KeyCode>,
    /// Effective TTL granted (clamped to the manager's configured maximum).
    pub effective_ttl: Duration,
}

/// Pure, lock-free-awaitable state machine tracking all injected held keys and modifiers.
///
/// Designed to be wrapped in a short-lived `std::sync::Mutex` (never held across `.await`).
#[derive(Debug)]
pub struct ActiveKeyLeaseManager {
    max_hold_ttl: Duration,
    max_leases: usize,
    leases: HashMap<Uuid, ActiveLease>,
    key_refcounts: BTreeMap<KeyCode, usize>,
    pending_physical_releases: BTreeSet<KeyCode>,
}

impl Default for ActiveKeyLeaseManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveKeyLeaseManager {
    /// Creates a lease manager with default safety bounds (`30s` max TTL, `64` max concurrent leases).
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(DEFAULT_MAX_HOLD_TTL, DEFAULT_MAX_LEASES)
    }

    /// Creates a lease manager with custom safety bounds.
    #[must_use]
    pub fn with_config(max_hold_ttl: Duration, max_leases: usize) -> Self {
        let clamped_ttl = max_hold_ttl.max(Duration::from_millis(1));
        let clamped_max = max_leases.max(1);
        Self {
            max_hold_ttl: clamped_ttl,
            max_leases: clamped_max,
            leases: HashMap::new(),
            key_refcounts: BTreeMap::new(),
            pending_physical_releases: BTreeSet::new(),
        }
    }

    /// Returns the configured maximum hold TTL.
    #[must_use]
    pub const fn max_hold_ttl(&self) -> Duration {
        self.max_hold_ttl
    }

    /// Acquires (or replaces) a key lease bound to `(session_id, lease_id)` using `Instant::now()`.
    pub fn acquire_lease(
        &mut self,
        session_id: u64,
        lease_id: Uuid,
        keys: Vec<KeyCode>,
        requested_ttl: Option<Duration>,
    ) -> Result<LeaseAcquireResult, AgentError> {
        self.acquire_lease_at(session_id, lease_id, keys, requested_ttl, Instant::now())
    }

    /// Deterministic version of [`Self::acquire_lease`] accepting an explicit timestamp `now`.
    pub fn acquire_lease_at(
        &mut self,
        session_id: u64,
        lease_id: Uuid,
        keys: Vec<KeyCode>,
        requested_ttl: Option<Duration>,
        now: Instant,
    ) -> Result<LeaseAcquireResult, AgentError> {
        if keys.len() > MAX_KEYS_PER_LEASE {
            return Err(AgentError::StaleContext {
                reason: format!(
                    "key lease length {} exceeds maximum of {MAX_KEYS_PER_LEASE} keys",
                    keys.len()
                ),
            });
        }

        let normalized_keys = normalize_press_order(keys);
        if normalized_keys.is_empty() {
            return Err(AgentError::StaleContext {
                reason: "cannot acquire empty key lease".to_owned(),
            });
        }

        if let Some(existing) = self.leases.get(&lease_id) {
            if existing.session_id != session_id {
                return Err(AgentError::StaleContext {
                    reason: format!(
                        "lease `{lease_id}` belongs to session {}, cannot be overwritten by session {session_id}",
                        existing.session_id
                    ),
                });
            }
        } else if self.leases.len() >= self.max_leases {
            return Err(AgentError::StaleContext {
                reason: format!(
                    "active key lease capacity reached (max {})",
                    self.max_leases
                ),
            });
        }

        let effective_ttl = requested_ttl
            .unwrap_or(DEFAULT_HOLD_TTL)
            .clamp(Duration::from_millis(1), self.max_hold_ttl);
        let expires_at = now.checked_add(effective_ttl).unwrap_or(now);

        let mut keys_to_press = Vec::new();
        let mut keys_to_release = Vec::new();

        // Increment refcounts for the new key set first so keys retained across a lease
        // replacement never dip to 0 and bounce.
        for &key in &normalized_keys {
            let count = self.key_refcounts.entry(key).or_insert(0);
            if *count == 0 {
                keys_to_press.push(key);
            }
            *count += 1;
        }

        if let Some(previous) = self.leases.insert(
            lease_id,
            ActiveLease {
                session_id,
                keys: normalized_keys,
                expires_at,
            },
        ) {
            for key in previous.keys {
                if self.decrement_refcount(key) {
                    keys_to_release.push(key);
                }
            }
        }

        Ok(LeaseAcquireResult {
            keys_to_press: normalize_press_order(keys_to_press),
            keys_to_release: normalize_release_order(keys_to_release),
            effective_ttl,
        })
    }

    /// Releases a single lease by `lease_id`, returning all keys that must now receive `key_up`.
    pub fn release_lease(&mut self, lease_id: Uuid) -> Vec<KeyCode> {
        let Some(lease) = self.leases.remove(&lease_id) else {
            return Vec::new();
        };
        let mut released = Vec::new();
        for key in lease.keys {
            if self.decrement_refcount(key) {
                released.push(key);
            }
        }
        normalize_release_order(released)
    }

    /// Releases every lease belonging to `session_id` (e.g. when a Hub↔Agent session drops).
    pub fn release_session(&mut self, session_id: u64) -> Vec<KeyCode> {
        let lease_ids: Vec<Uuid> = self
            .leases
            .iter()
            .filter_map(|(&id, lease)| (lease.session_id == session_id).then_some(id))
            .collect();

        let mut released = Vec::new();
        for lease_id in lease_ids {
            if let Some(lease) = self.leases.remove(&lease_id) {
                for key in lease.keys {
                    if self.decrement_refcount(key) {
                        released.push(key);
                    }
                }
            }
        }
        normalize_release_order(released)
    }

    /// Emergency unstuck: clears ALL active leases and returns EVERY currently held key.
    pub fn release_all(&mut self) -> Vec<KeyCode> {
        self.leases.clear();
        let all_keys: Vec<KeyCode> = self.key_refcounts.keys().copied().collect();
        self.key_refcounts.clear();
        normalize_release_order(all_keys)
    }

    /// Reaps all leases expired as of `Instant::now()`, returning keys that must receive `key_up`.
    pub fn reap_expired(&mut self) -> Vec<KeyCode> {
        self.reap_expired_at(Instant::now())
    }

    /// Deterministic version of [`Self::reap_expired`] accepting an explicit timestamp `now`.
    pub fn reap_expired_at(&mut self, now: Instant) -> Vec<KeyCode> {
        let expired_ids: Vec<Uuid> = self
            .leases
            .iter()
            .filter_map(|(&id, lease)| (now >= lease.expires_at).then_some(id))
            .collect();

        let mut released = Vec::new();
        for lease_id in expired_ids {
            if let Some(lease) = self.leases.remove(&lease_id) {
                for key in lease.keys {
                    if self.decrement_refcount(key) {
                        released.push(key);
                    }
                }
            }
        }
        normalize_release_order(released)
    }

    /// Returns the number of active leases.
    #[must_use]
    pub fn active_lease_count(&self) -> usize {
        self.leases.len()
    }

    /// Returns the number of distinct physical/logical keys currently held down.
    #[must_use]
    pub fn held_key_count(&self) -> usize {
        self.key_refcounts.len()
    }

    /// Returns `true` if `key` is currently held by at least one active lease.
    #[must_use]
    pub fn is_key_held(&self, key: &KeyCode) -> bool {
        let canonical = key.canonicalize();
        self.key_refcounts.contains_key(&canonical)
    }

    /// Returns `true` if `lease_id` is currently active.
    #[must_use]
    pub fn has_lease(&self, lease_id: Uuid) -> bool {
        self.leases.contains_key(&lease_id)
    }

    /// Returns the earliest expiration timestamp among all active leases, if any.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        self.leases.values().map(|lease| lease.expires_at).min()
    }

    /// Records a key whose physical `key_up` failed (e.g. while the desktop was locked)
    /// so it will be retried automatically once input injection becomes available again.
    pub fn record_pending_physical_release(&mut self, key: KeyCode) {
        self.pending_physical_releases.insert(key.canonicalize());
    }

    /// Clears a key from the pending physical release set after `key_up` succeeds or
    /// a fresh `key_down` takes ownership of the key.
    pub fn clear_pending_physical_release(&mut self, key: &KeyCode) {
        self.pending_physical_releases.remove(&key.canonicalize());
    }

    /// Returns all keys pending physical `key_up` retry that are not currently held by
    /// an active lease, ordered for safe release (regular keys first, modifiers last).
    #[must_use]
    pub fn pending_physical_releases(&self) -> Vec<KeyCode> {
        let keys: Vec<KeyCode> = self
            .pending_physical_releases
            .iter()
            .copied()
            .filter(|k| !self.key_refcounts.contains_key(k))
            .collect();
        normalize_release_order(keys)
    }

    /// Returns the count of keys currently awaiting a physical `key_up` retry.
    #[must_use]
    pub fn pending_physical_release_count(&self) -> usize {
        self.pending_physical_releases
            .iter()
            .filter(|k| !self.key_refcounts.contains_key(*k))
            .count()
    }

    fn decrement_refcount(&mut self, key: KeyCode) -> bool {
        let Some(count) = self.key_refcounts.get_mut(&key) else {
            return false;
        };
        if *count <= 1 {
            self.key_refcounts.remove(&key);
            true
        } else {
            *count -= 1;
            false
        }
    }
}

/// Canonicalizes, deduplicates, and orders modifiers before regular keys (safe chord press order).
#[must_use]
pub fn normalize_press_order(keys: Vec<KeyCode>) -> Vec<KeyCode> {
    let mut mods = Vec::new();
    let mut regular = Vec::new();
    for raw_key in keys {
        let key = raw_key.canonicalize();
        if key.is_modifier() {
            if !mods.contains(&key) {
                mods.push(key);
            }
        } else if !regular.contains(&key) {
            regular.push(key);
        }
    }
    mods.extend(regular);
    mods
}

/// Canonicalizes, deduplicates, and orders regular keys before modifiers (safe chord release order).
#[must_use]
pub fn normalize_release_order(keys: Vec<KeyCode>) -> Vec<KeyCode> {
    let mut regular = Vec::new();
    let mut mods = Vec::new();
    for raw_key in keys {
        let key = raw_key.canonicalize();
        if key.is_modifier() {
            if !mods.contains(&key) {
                mods.push(key);
            }
        } else if !regular.contains(&key) {
            regular.push(key);
        }
    }
    regular.extend(mods);
    regular
}
