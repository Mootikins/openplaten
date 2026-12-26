//! Error types and shared Lua-facing error taxonomy (`docs/ARCHITECTURE.md` §6.3).

use std::fmt;
use std::sync::Arc;

use mlua::{Lua, Table, Value};
use openplaten_agent::AgentError;
use openplaten_protocol::ProtoErrorCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical `snake_case` error codes shared across declarative actions, Lua scripts, and UIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LuaErrorCode {
    /// Target host or OS agent session is offline or unreachable.
    HostOffline,
    /// Action denied by local agent security policy, allowlist, HTTP policy, or desktop lock.
    PermissionDenied,
    /// Requested action or capability is unsupported on the target host or runtime.
    Unsupported,
    /// Synchronous or asynchronous execution timed out.
    Timeout,
    /// Side effect completion is ambiguous; caller must not blindly retry non-idempotent actions.
    OutcomeUnknown,
    /// Execution was explicitly cancelled (e.g., script hot-reloaded or unloaded mid-flight).
    Cancelled,
    /// Interaction or script generation is stale (superseded by reload or scene revision).
    StaleContext,
    /// Lua syntax error, runtime error, or invalid API usage by the script.
    ScriptError,
    /// Script exceeded its synchronous instruction, wall-clock, memory, or rate budget.
    BudgetExceeded,
}

impl LuaErrorCode {
    /// Returns the canonical `snake_case` code string exposed to Lua as `err.code`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostOffline => "host_offline",
            Self::PermissionDenied => "permission_denied",
            Self::Unsupported => "unsupported",
            Self::Timeout => "timeout",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::Cancelled => "cancelled",
            Self::StaleContext => "stale_context",
            Self::ScriptError => "script_error",
            Self::BudgetExceeded => "budget_exceeded",
        }
    }

    /// Parses a canonical `snake_case` error code string.
    #[must_use]
    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "host_offline" => Some(Self::HostOffline),
            "permission_denied" => Some(Self::PermissionDenied),
            "unsupported" => Some(Self::Unsupported),
            "timeout" => Some(Self::Timeout),
            "outcome_unknown" => Some(Self::OutcomeUnknown),
            "cancelled" => Some(Self::Cancelled),
            "stale_context" => Some(Self::StaleContext),
            "script_error" => Some(Self::ScriptError),
            "budget_exceeded" => Some(Self::BudgetExceeded),
            _ => None,
        }
    }
    /// Maps this error code to the closest canonical [`ProtoErrorCode`] for wire reporting.
    #[must_use]
    pub const fn to_proto_error_code(self) -> ProtoErrorCode {
        match self {
            Self::HostOffline | Self::Timeout | Self::Cancelled | Self::BudgetExceeded => {
                ProtoErrorCode::Busy
            }
            Self::PermissionDenied => ProtoErrorCode::Unauth,
            Self::Unsupported => ProtoErrorCode::Unsupported,
            Self::StaleContext => ProtoErrorCode::StaleRev,
            Self::OutcomeUnknown | Self::ScriptError => ProtoErrorCode::InvalidState,
        }
    }
}

impl fmt::Display for LuaErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured Lua-facing error object `{ code, message }` (`docs/ARCHITECTURE.md` §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LuaErrorObj {
    /// Canonical error code.
    pub code: LuaErrorCode,
    /// Human-readable diagnostic message.
    pub message: String,
}

impl LuaErrorObj {
    /// Creates a new [`LuaErrorObj`].
    #[must_use]
    pub fn new(code: LuaErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Maps a [`openplaten_agent::AgentError`] to the shared Lua error taxonomy.
    #[must_use]
    pub fn from_agent_error(err: &AgentError) -> Self {
        let code = match err {
            AgentError::HostOffline => LuaErrorCode::HostOffline,
            AgentError::PermissionDenied { .. } => LuaErrorCode::PermissionDenied,
            AgentError::Unsupported { .. } => LuaErrorCode::Unsupported,
            AgentError::Timeout { .. } => LuaErrorCode::Timeout,
            AgentError::OutcomeUnknown { .. } | AgentError::Platform(_) => {
                LuaErrorCode::OutcomeUnknown
            }
            AgentError::Cancelled { .. } => LuaErrorCode::Cancelled,
            AgentError::StaleContext { .. } => LuaErrorCode::StaleContext,
        };
        Self::new(code, err.to_string())
    }

    /// Converts this error object into a Lua table `{ code = "...", message = "..." }`.
    pub fn to_lua_table(&self, lua: &Lua) -> mlua::Result<Table> {
        let tbl = lua.create_table()?;
        tbl.set("code", self.code.as_str())?;
        tbl.set("message", self.message.as_str())?;
        Ok(tbl)
    }

    /// Attempts to parse a Lua `{ code = "...", message = "..." }` table into [`LuaErrorObj`].
    ///
    /// Uses `raw_get` exclusively so malformed or adversarial error tables cannot execute
    /// `__index` metamethods after handler budget teardown.
    #[must_use]
    pub fn from_lua_value(val: &Value) -> Option<Self> {
        let Value::Table(tbl) = val else {
            return None;
        };
        let Value::String(code_s) = tbl.raw_get::<Value>("code").ok()? else {
            return None;
        };
        let code_str = code_s.to_str().ok()?;
        let code = LuaErrorCode::parse(&code_str)?;
        let message = match tbl.raw_get::<Value>("message").ok() {
            Some(Value::String(msg_s)) => msg_s.to_string_lossy(),
            _ => code_str.to_owned(),
        };
        Some(Self { code, message })
    }
}

impl fmt::Display for LuaErrorObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Error returned by [`crate::bridge::LuaHostBridge`] implementations.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{code}: {message}")]
pub struct LuaHostErr {
    /// Canonical error code exposed to Lua scripts as `err.code`.
    pub code: LuaErrorCode,
    /// Human-readable error message exposed to Lua scripts as `err.message`.
    pub message: String,
}

impl LuaHostErr {
    /// Creates a new [`LuaHostErr`].
    #[must_use]
    pub fn new(code: LuaErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Target host or agent is offline.
    #[must_use]
    pub fn host_offline(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::HostOffline, message)
    }

    /// Permission denied by local agent policy, allowlist, or HTTP/SSRF rules.
    #[must_use]
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::PermissionDenied, message)
    }

    /// Unsupported action or capability.
    #[must_use]
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::Unsupported, message)
    }

    /// Operation timed out.
    #[must_use]
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::Timeout, message)
    }

    /// Side-effect outcome is unknown.
    #[must_use]
    pub fn outcome_unknown(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::OutcomeUnknown, message)
    }

    /// Operation was cancelled.
    #[must_use]
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::Cancelled, message)
    }

    /// Context or generation is stale.
    #[must_use]
    pub fn stale_context(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::StaleContext, message)
    }

    /// Invalid argument or script-side misuse.
    #[must_use]
    pub fn script_error(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::ScriptError, message)
    }

    /// Budget or rate limit exceeded.
    #[must_use]
    pub fn budget_exceeded(message: impl Into<String>) -> Self {
        Self::new(LuaErrorCode::BudgetExceeded, message)
    }

    /// Converts into a [`LuaErrorObj`].
    #[must_use]
    pub fn into_error_obj(self) -> LuaErrorObj {
        LuaErrorObj {
            code: self.code,
            message: self.message,
        }
    }
}

impl From<AgentError> for LuaHostErr {
    fn from(err: AgentError) -> Self {
        let obj = LuaErrorObj::from_agent_error(&err);
        Self {
            code: obj.code,
            message: obj.message,
        }
    }
}

impl From<LuaHostErr> for LuaErrorObj {
    fn from(err: LuaHostErr) -> Self {
        err.into_error_obj()
    }
}

/// Rust-side supervisor and lifecycle error type (`Send + Sync + 'static`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LuaRuntimeError {
    /// Supervisor thread has exited or been shut down.
    #[error("lua supervisor stopped")]
    SupervisorStopped,

    /// Command channel to the supervisor is saturated.
    #[error("lua supervisor command queue full")]
    QueueFull,

    /// Requested script ID is not currently loaded.
    #[error("script `{script_id}` not found")]
    ScriptNotFound { script_id: String },

    /// Requested handler is not registered on the loaded script.
    #[error("handler `{handler}` not found on script `{script_id}`")]
    HandlerNotFound { script_id: String, handler: String },

    /// Script failed syntax/compilation or rejected binary bytecode during transactional load.
    #[error("compile error in `{script_id}`{}: {message}", format_opt_line(*line))]
    CompileError {
        script_id: String,
        line: Option<u32>,
        message: String,
    },

    /// Script failed during staging initialization or handler/timer validation.
    #[error("init error in `{script_id}`{}: {message}", format_opt_line(*line))]
    InitError {
        script_id: String,
        line: Option<u32>,
        message: String,
    },

    /// Script exceeded its synchronous instruction or wall-clock budget.
    #[error("budget exceeded in `{script_id}`: {reason}")]
    BudgetExceeded { script_id: String, reason: String },

    /// Script exceeded its per-VM memory allocation limit.
    #[error("memory limit exceeded in `{script_id}`")]
    MemoryLimitExceeded { script_id: String },

    /// Asynchronous handler execution exceeded its timeout.
    #[error("handler `{handler}` on `{script_id}` timed out after {timeout_ms}ms")]
    Timeout {
        script_id: String,
        handler: String,
        timeout_ms: u64,
    },

    /// Handler execution was cancelled (e.g. superseded by hot-reload or unload).
    #[error("execution cancelled for `{script_id}`")]
    Cancelled { script_id: String },

    /// Invocation was dropped due to the handler's [`crate::ConcurrencyPolicy`].
    #[error("invocation of `{script_id}.{handler}` dropped by concurrency policy")]
    DroppedByPolicy { script_id: String, handler: String },

    /// Sandbox violation (e.g., invalid `require` path or forbidden binary chunk).
    #[error("sandbox violation: {message}")]
    SandboxViolation { message: String },

    /// Supervisor thread or runtime initialization failed.
    #[error("runtime initialization error: {message}")]
    RuntimeInit { message: String },
}

fn format_opt_line(line: Option<u32>) -> String {
    match line {
        Some(n) => format!(" (line {n})"),
        None => String::new(),
    }
}

/// Internal marker error raised inside Lua hooks when a script exceeds its sticky budget.
#[derive(Debug, Clone, Error)]
#[error("budget exceeded: {reason}")]
pub(crate) struct BudgetExceededMarker {
    pub(crate) reason: String,
}

impl BudgetExceededMarker {
    pub(crate) fn into_mlua_error(reason: impl Into<String>) -> mlua::Error {
        mlua::Error::ExternalError(Arc::new(Self {
            reason: reason.into(),
        }))
    }
}

/// Walks an `mlua::Error` chain to check whether it was caused by [`BudgetExceededMarker`].
pub(crate) fn extract_budget_exceeded(err: &mlua::Error) -> Option<String> {
    match err {
        mlua::Error::ExternalError(arc) => arc
            .downcast_ref::<BudgetExceededMarker>()
            .map(|m| m.reason.clone()),
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            extract_budget_exceeded(cause)
        }
        _ => None,
    }
}

/// Checks whether an `mlua::Error` chain indicates a Lua allocator memory-limit error.
pub(crate) fn is_memory_error(err: &mlua::Error) -> bool {
    match err {
        mlua::Error::MemoryError(_) => true,
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            is_memory_error(cause)
        }
        _ => false,
    }
}

/// Extracts the first Lua source line number (e.g. `foo.lua:12: ...`) from an error message.
#[must_use]
pub fn extract_lua_line(msg: &str) -> Option<u32> {
    // Lua formats errors as `<chunkname>:<line>: <message>` or `[string "..."]:<line>: <message>`.
    for segment in msg.lines() {
        let trimmed = segment.trim();
        let bytes = trimmed.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() {
            if bytes[idx] == b':' {
                let start = idx + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if end > start
                    && end < bytes.len()
                    && bytes[end] == b':'
                    && let Ok(line) = trimmed[start..end].parse::<u32>()
                    && line > 0
                {
                    return Some(line);
                }
            }
            idx += 1;
        }
    }
    None
}
