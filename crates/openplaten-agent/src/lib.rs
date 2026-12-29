//! Lean, cross-platform interactive user-session OS Agent for `OpenPlaten`.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§1, §2, §6.1, §7, §8.1).
//!
//! # Core Guarantees
//! - **Lean dependency surface:** Never depends on `mlua`, `resvg`, `axum`, or image codecs.
//! - **Agent-enforced local security policy ([`CapabilityPolicy`]):** Only basic health telemetry
//!   is enabled by default; high-privilege capabilities (`ArbitraryKeyboard`, `ArbitraryText`,
//!   `ArbitraryProcess`, `ShellExecution`) are disabled by default; named hotkeys and app launches
//!   enforce explicit local allowlists; interactive input auto-disables when the desktop is locked.
//! - **Stuck-key safety ([`ActiveKeyLeaseManager`]):** Every held key/modifier is ref-counted and
//!   bound to `(session_id, lease_id)` with a bounded maximum TTL, releasing cleanly on lease end,
//!   session drop, desktop lock, TTL expiration, or emergency `ReleaseAll`.

pub mod actions;
pub mod backend;
pub mod capabilities;
#[cfg(feature = "cli")]
pub mod client;
pub mod executor;
pub mod lease;

pub use actions::{
    ActionContext, AgentCommand, AgentResponse, AudioAppInfo, AudioDeviceInfo, ForegroundAppInfo,
    HostStats, HotkeyMode, HotkeySpec, KeyCode, LogicalKey, MAX_NOW_PLAYING_THUMBNAIL_BYTES,
    MAX_VOLUME_LEVEL, MediaCmd, MediaSessionInfo, Modifier, NamedLogicalKey, NowPlayingInfo,
    PhysicalKey, ResolvedModifier, TargetOs, VolumeState, VolumeTarget, WindowsScancode,
    resolve_modifiers,
};
pub use backend::{
    MockEvent, MockOsBackend, NativeBackend, OsBackend, OsBackend as AgentBackend,
    SysinfoCollector, is_accessibility_trusted,
};
pub use capabilities::{
    AgentError, ApprovedApp, Capability, CapabilityMap, CapabilityPolicy, CapabilityState,
    DEFAULT_MAX_TEXT_LEN,
};
pub use executor::AgentExecutor;
pub use lease::{
    ActiveKeyLeaseManager, DEFAULT_HOLD_TTL, DEFAULT_MAX_HOLD_TTL, DEFAULT_MAX_LEASES,
    LeaseAcquireResult, MAX_KEYS_PER_LEASE,
};
