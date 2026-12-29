//! Dedicated-thread `LocalSet` Lua 5.4 supervisor, per-script VMs, concurrency policies,
//! and transactional hot-reload (`docs/ARCHITECTURE.md` §6.2 & §6.3).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mlua::{
    ChunkMode, Function, Lua, MultiValue, RegistryKey, Table, Thread, UserData, UserDataFields,
    UserDataMethods, Value,
};
use openplaten_protocol::{
    MAX_MESSAGE_LEN, MAX_OVERLAY_BADGE_LEN, MAX_OVERLAY_ID_LEN, MAX_OVERLAY_ITEMS,
    MAX_OVERLAY_SUBTITLE_LEN, MAX_OVERLAY_TIMEOUT_MS, MAX_OVERLAY_TITLE_LEN, MAX_WIDGET_ID_LEN,
    OverlayItem, OverlayShow,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

use crate::bridge::{
    DEFAULT_EXEC_MAX_OUTPUT_BYTES, DEFAULT_EXEC_TIMEOUT_MS, DEFAULT_UPLOAD_IMAGE_DIM, ExecRequest,
    HostActionCmd, HttpPolicy, HttpRequestOpts, InteractionMeta, LuaHostBridge, MAX_EXEC_ARG_BYTES,
    MAX_EXEC_ARGS, MAX_EXEC_MAX_OUTPUT_BYTES, MAX_EXEC_PROGRAM_BYTES, MAX_EXEC_TIMEOUT_MS,
    MAX_UPLOAD_IMAGE_BYTES, MAX_UPLOAD_IMAGE_DIM, StateStore, StateStoreConfig, UploadImageOpts,
};
use crate::error::{
    LuaErrorCode, LuaErrorObj, LuaHostErr, LuaRuntimeError, extract_budget_exceeded,
    extract_lua_line, is_memory_error,
};
use crate::sandbox::{
    ActiveBudgetGuard, ActiveBudgetSlot, BudgetTracker, ModuleFrame, SandboxConfig,
    arm_coroutine_hook, arm_main_thread_hook, create_sandboxed_vm, reject_binary_chunk,
};
use crate::ui_builder::{
    LuaWidgetTemplateDef, MAX_WIDGET_TEMPLATES_PER_SCRIPT, UiNode, install_ui_builder_global,
    normalize_patch_icon_field, parse_widget_meta_opts,
};

/// Default asynchronous handler execution timeout (15 seconds).
pub const DEFAULT_ASYNC_TIMEOUT: Duration = Duration::from_secs(15);
/// Default bounded command queue capacity between Hub callers and the Lua supervisor thread.
pub const DEFAULT_COMMAND_QUEUE_CAPACITY: usize = 256;
/// Default maximum UI patches per second per script VM.
pub const DEFAULT_MAX_UI_PATCHES_PER_SEC: u32 = 120;
/// Default minimum allowed `deck:every(ms, ...)` timer interval (50 ms).
pub const DEFAULT_MIN_TIMER_INTERVAL_MS: u64 = 50;
/// Default maximum timers per script.
pub const DEFAULT_MAX_TIMERS_PER_SCRIPT: usize = 16;
/// Default maximum event handlers per script.
pub const DEFAULT_MAX_HANDLERS_PER_SCRIPT: usize = 64;
/// Default maximum concurrency for widget handlers when not overridden.
pub const DEFAULT_HANDLER_CONCURRENCY: usize = 8;
/// Hard upper bound for `ConcurrencyPolicy::Bounded(N)`.
pub const MAX_HANDLER_CONCURRENCY: usize = 32;
/// Maximum JSON-serialized byte size allowed for `ui:patch`, `ui:push_layer`, and `ui:push_overlay`.
pub const DEFAULT_MAX_UI_PAYLOAD_BYTES: usize = 16 * 1024;
/// Maximum Lua source byte size accepted by [`eval_meta_widget_lua`] (16 KiB).
pub const MAX_META_WIDGET_EVAL_BYTES: usize = 16 * 1024;
/// Per-VM memory cap for ephemeral [`eval_meta_widget_lua`] runs (2 MiB).
const EVAL_META_WIDGET_MEMORY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum Lua VM instructions allowed during a single [`eval_meta_widget_lua`] call.
const EVAL_META_WIDGET_MAX_INSTRUCTIONS: u64 = 100_000;
/// Instruction hook cadence for [`eval_meta_widget_lua`].
const EVAL_META_WIDGET_HOOK_INTERVAL: u32 = 1_000;
/// Wall-clock synchronous budget cap for [`eval_meta_widget_lua`].
const EVAL_META_WIDGET_MAX_DURATION: Duration = Duration::from_millis(50);
/// Default toast display duration when omitted in Lua `ctx:ui():toast(msg)`.
const DEFAULT_TOAST_DURATION_MS: u32 = 2_500;
/// Maximum JSON conversion nesting depth (defeats cyclic Lua tables and deeply nested JSON).
const MAX_JSON_DEPTH: usize = 32;
/// Maximum total nodes visited during a single `lua_to_json` conversion (defeats exponential DAG OOM).
const MAX_JSON_NODES: usize = 4_096;
/// Maximum cumulative string/key bytes visited during a single `lua_to_json` conversion (256 KiB).
const MAX_JSON_BYTES: usize = 256 * 1024;
/// Maximum modifier entries permitted in a single `host:hotkey(...)` call.
pub const MAX_HOTKEY_MODS: usize = 8;
/// Maximum cumulative byte size for key + modifiers in a single `host:hotkey(...)` call.
pub const MAX_HOTKEY_TOTAL_BYTES: usize = 256;
/// Maximum URL string byte length inspected before copying from Lua.
const MAX_HTTP_URL_BYTES: usize = 4096;

/// Event subscription bitmask flags for `deck:on(widget_id, { events = { ... } }, fn)`.
const EVENT_MASK_PRESS: u8 = 1 << 0;
const EVENT_MASK_SHORT_CLICK: u8 = 1 << 1;
const EVENT_MASK_LONG_PRESS: u8 = 1 << 2;
const EVENT_MASK_SLIDER: u8 = 1 << 3;
/// Backward-compatible default: press + slider only (ignores `short_click` & `long_press`).
const DEFAULT_EVENT_MASK: u8 = EVENT_MASK_PRESS | EVENT_MASK_SLIDER;

fn event_kind_matches_mask(event_kind: Option<&str>, mask: u8) -> bool {
    match event_kind {
        // Legacy callers/tests omitting `kind` are treated as `"press"`.
        None | Some("press") => (mask & EVENT_MASK_PRESS) != 0,
        Some("short_click") => (mask & EVENT_MASK_SHORT_CLICK) != 0,
        Some("long_press") => (mask & EVENT_MASK_LONG_PRESS) != 0,
        Some("slider" | "slider_move" | "slider_end") => (mask & EVENT_MASK_SLIDER) != 0,
        Some(_) => false,
    }
}

/// Configuration for [`LuaSupervisor`].
#[derive(Debug, Clone)]
pub struct LuaRuntimeConfig {
    /// Per-VM sandbox, memory, instruction, and sync-slice wall-clock limits.
    pub sandbox: SandboxConfig,
    /// Outbound HTTP SSRF, size, header, and timeout policy.
    pub http_policy: HttpPolicy,
    /// Rust-owned [`StateStore`] limits.
    pub state_config: StateStoreConfig,
    /// Maximum wall-clock duration for a single async handler invocation (default: 15s).
    pub async_timeout: Duration,
    /// Bounded `mpsc` channel capacity for supervisor commands.
    pub command_queue_capacity: usize,
    /// Maximum `ctx:ui():patch(...)` calls per second per script.
    pub max_ui_patches_per_sec: u32,
    /// Minimum permitted interval for `deck:every(interval_ms, ...)`.
    pub min_timer_interval_ms: u64,
    /// Maximum number of `deck:every(...)` timers per script.
    pub max_timers_per_script: usize,
    /// Maximum number of registered handlers per script.
    pub max_handlers_per_script: usize,
}

impl Default for LuaRuntimeConfig {
    fn default() -> Self {
        Self {
            sandbox: SandboxConfig::default(),
            http_policy: HttpPolicy::default(),
            state_config: StateStoreConfig::default(),
            async_timeout: DEFAULT_ASYNC_TIMEOUT,
            command_queue_capacity: DEFAULT_COMMAND_QUEUE_CAPACITY,
            max_ui_patches_per_sec: DEFAULT_MAX_UI_PATCHES_PER_SEC,
            min_timer_interval_ms: DEFAULT_MIN_TIMER_INTERVAL_MS,
            max_timers_per_script: DEFAULT_MAX_TIMERS_PER_SCRIPT,
            max_handlers_per_script: DEFAULT_MAX_HANDLERS_PER_SCRIPT,
        }
    }
}

/// Per-handler concurrency control policy (`docs/ARCHITECTURE.md` §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyPolicy {
    /// Drop new invocations while an execution of this handler is already running.
    DropIfRunning,
    /// Allow at most one running and one pending invocation; newer arrivals replace the pending slot.
    ReplacePending,
    /// Allow at most one running and one queued invocation; further arrivals are dropped.
    QueueOne,
    /// Allow up to `N` concurrent executions of this handler; further arrivals are dropped.
    Bounded(usize),
}

impl Default for ConcurrencyPolicy {
    fn default() -> Self {
        Self::Bounded(DEFAULT_HANDLER_CONCURRENCY)
    }
}

/// Structured result of invoking a Lua widget event handler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvocationOutcome {
    /// Returned JSON value on success, if non-nil.
    pub value: Option<serde_json::Value>,
    /// Structured error object if the handler returned `(nil, err)` or failed at runtime.
    pub error: Option<LuaErrorObj>,
}

impl InvocationOutcome {
    /// Creates a successful outcome with an optional JSON value.
    #[must_use]
    pub const fn ok(value: Option<serde_json::Value>) -> Self {
        Self { value, error: None }
    }

    /// Creates an error outcome carrying a [`LuaErrorObj`].
    #[must_use]
    pub const fn err(error: LuaErrorObj) -> Self {
        Self {
            value: None,
            error: Some(error),
        }
    }

    /// Returns `true` if no error occurred.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.error.is_none()
    }

    /// Destructures into `(Option<Value>, Option<LuaErrorObj>)`.
    #[must_use]
    pub fn into_tuple(self) -> (Option<serde_json::Value>, Option<LuaErrorObj>) {
        (self.value, self.error)
    }
}

/// Summary returned upon a successful transactional script load or hot-reload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadReport {
    /// Script identifier.
    pub script_id: String,
    /// Newly published monotonic generation number.
    pub generation: u64,
    /// Sorted list of registered handler names.
    pub handlers: Vec<String>,
    /// Sorted list of registered `deck:on_modal(...)` overlay IDs.
    #[serde(default)]
    pub modal_handlers: Vec<String>,
    /// Number of active `deck:every(...)` timers started for this generation.
    pub timer_count: usize,
    /// Canonicalized `scripts/components` and `scripts/lib` paths `require()`d during initialization.
    pub dependencies: Vec<PathBuf>,
    /// Meta-widget templates defined via `deck:define_widget(...)` during initialization.
    #[serde(default)]
    pub widget_templates: Vec<LuaWidgetTemplateDef>,
    /// Per-handler relative source file attribution (`widget_id -> relative_path`,
    /// e.g. `"btn_focus_pomo" -> "components/pomodoro.lua"` or `"pomodoro.lua"`).
    #[serde(default)]
    pub handler_sources: BTreeMap<String, String>,
    /// Count of `deck:every(...)` timers registered per relative source file.
    #[serde(default)]
    pub timer_sources: BTreeMap<String, usize>,
}

/// Handle to the dedicated-thread Lua 5.4 scripting supervisor.
///
/// Communicates with the OS thread (`tokio::runtime::Builder::new_current_thread()` + `LocalSet`)
/// strictly over bounded `mpsc`/`oneshot` channels so `mlua::Lua` never needs the `send` mutex.
pub struct LuaSupervisor {
    cmd_tx: Option<mpsc::Sender<LuaCommand>>,
    state_store: Arc<StateStore>,
    thread_handle: Option<JoinHandle<()>>,
}

impl LuaSupervisor {
    /// Spawns a new dedicated-thread [`LuaSupervisor`] wired to `bridge`.
    pub fn spawn(
        config: LuaRuntimeConfig,
        bridge: Arc<dyn LuaHostBridge>,
    ) -> Result<Self, LuaRuntimeError> {
        let state_store = Arc::new(StateStore::new(config.state_config));
        Self::spawn_with_state_store(config, bridge, state_store)
    }

    /// Spawns a new [`LuaSupervisor`] sharing an existing Rust-owned [`StateStore`].
    pub fn spawn_with_state_store(
        config: LuaRuntimeConfig,
        bridge: Arc<dyn LuaHostBridge>,
        state_store: Arc<StateStore>,
    ) -> Result<Self, LuaRuntimeError> {
        let queue_cap = config.command_queue_capacity.max(1);
        let (cmd_tx, cmd_rx) = mpsc::channel::<LuaCommand>(queue_cap);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let store_clone = Arc::clone(&state_store);
        let handle = thread::Builder::new()
            .name("openplaten-lua-supervisor".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let local = LocalSet::new();
                rt.block_on(local.run_until(supervisor_loop(config, bridge, store_clone, cmd_rx)));
            })
            .map_err(|e| LuaRuntimeError::RuntimeInit {
                message: format!("failed to spawn lua supervisor thread: {e}"),
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx: Some(cmd_tx),
                state_store,
                thread_handle: Some(handle),
            }),
            Ok(Err(msg)) => {
                let _ = handle.join();
                Err(LuaRuntimeError::RuntimeInit { message: msg })
            }
            Err(_) => {
                let _ = handle.join();
                Err(LuaRuntimeError::RuntimeInit {
                    message: "lua supervisor thread exited during startup".to_owned(),
                })
            }
        }
    }

    /// Returns a shared handle to the Rust-owned versioned [`StateStore`].
    #[must_use]
    pub fn state_store(&self) -> &Arc<StateStore> {
        &self.state_store
    }

    /// Transactionally loads or hot-reloads `script_id` from UTF-8 Lua text `source`.
    ///
    /// On any compile, staging, budget, or validation error, the candidate VM is dropped and any
    /// previously active generation of `script_id` continues running untouched.
    pub async fn load_or_reload_script(
        &self,
        script_id: impl Into<String>,
        source: impl Into<String>,
    ) -> Result<LoadReport, LuaRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(LuaCommand::LoadOrReload {
            script_id: script_id.into(),
            source: source.into(),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_| LuaRuntimeError::SupervisorStopped)?
    }

    /// Unloads `script_id`, cancelling its active tasks/timers and dropping its VM.
    pub async fn unload_script(
        &self,
        script_id: impl Into<String>,
    ) -> Result<bool, LuaRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(LuaCommand::Unload {
            script_id: script_id.into(),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_| LuaRuntimeError::SupervisorStopped)
    }

    /// Returns the currently live generation number for `script_id`, if loaded.
    pub async fn script_generation(
        &self,
        script_id: impl Into<String>,
    ) -> Result<Option<u64>, LuaRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(LuaCommand::QueryGeneration {
            script_id: script_id.into(),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_| LuaRuntimeError::SupervisorStopped)
    }

    /// Returns script IDs that `require()`d `lib_path` (for cascading library reloads).
    pub async fn scripts_depending_on(
        &self,
        lib_path: &Path,
    ) -> Result<Vec<String>, LuaRuntimeError> {
        let canonical = std::fs::canonicalize(lib_path).unwrap_or_else(|_| lib_path.to_path_buf());
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(LuaCommand::QueryDependents {
            lib_path: canonical,
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_| LuaRuntimeError::SupervisorStopped)
    }

    /// Asynchronously invokes a registered handler on `script_id` without serializing unrelated
    /// scripts or handlers.
    pub async fn invoke_widget_event(
        &self,
        script_id: impl Into<String>,
        handler_name: impl Into<String>,
        ctx_meta: InteractionMeta,
        args: serde_json::Value,
    ) -> Result<InvocationOutcome, LuaRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(LuaCommand::InvokeEvent {
            script_id: script_id.into(),
            handler_name: handler_name.into(),
            ctx_meta,
            args,
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_| LuaRuntimeError::SupervisorStopped)?
    }

    /// Dispatches a device [`openplaten_protocol::OverlaySelect`] callback to all registered
    /// `deck:on_modal(overlay_id, ...)` handlers across loaded scripts.
    ///
    /// Passes `selection_table = { overlay_id, id = item_id, item_id, index = index + 1, zero_index = index }`.
    pub async fn dispatch_overlay_select(
        &self,
        device_id: impl Into<String>,
        overlay_id: impl Into<String>,
        item_id: impl Into<String>,
        index: u16,
    ) -> Result<Vec<InvocationOutcome>, LuaRuntimeError> {
        let meta = InteractionMeta::new(device_id, "active", 0);
        self.dispatch_overlay_select_with_meta(meta, overlay_id, item_id, index)
            .await
    }

    /// Same as [`Self::dispatch_overlay_select`], carrying caller-resolved [`InteractionMeta`].
    pub async fn dispatch_overlay_select_with_meta(
        &self,
        ctx_meta: InteractionMeta,
        overlay_id: impl Into<String>,
        item_id: impl Into<String>,
        index: u16,
    ) -> Result<Vec<InvocationOutcome>, LuaRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(LuaCommand::DispatchOverlaySelect {
            ctx_meta,
            overlay_id: overlay_id.into(),
            item_id: item_id.into(),
            index,
            reply: reply_tx,
        })?;
        let receivers = reply_rx
            .await
            .map_err(|_| LuaRuntimeError::SupervisorStopped)?;
        let mut outcomes = Vec::with_capacity(receivers.len());
        for rx in receivers {
            match rx.await {
                Ok(Ok(outcome)) => outcomes.push(outcome),
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "modal handler invocation failed");
                }
                Err(_) => {
                    return Err(LuaRuntimeError::SupervisorStopped);
                }
            }
        }
        Ok(outcomes)
    }

    /// Gracefully shuts down the supervisor thread, cancelling all active script generations.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            let _ = tx.send(LuaCommand::Shutdown { reply: reply_tx }).await;
            let _ = reply_rx.await;
        }
        if let Some(handle) = self.thread_handle.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }

    fn send_cmd(&self, cmd: LuaCommand) -> Result<(), LuaRuntimeError> {
        let Some(tx) = &self.cmd_tx else {
            return Err(LuaRuntimeError::SupervisorStopped);
        };
        tx.try_send(cmd).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => LuaRuntimeError::QueueFull,
            mpsc::error::TrySendError::Closed(_) => LuaRuntimeError::SupervisorStopped,
        })
    }
}

impl Drop for LuaSupervisor {
    fn drop(&mut self) {
        self.cmd_tx.take();
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

enum LuaCommand {
    LoadOrReload {
        script_id: String,
        source: String,
        reply: oneshot::Sender<Result<LoadReport, LuaRuntimeError>>,
    },
    Unload {
        script_id: String,
        reply: oneshot::Sender<bool>,
    },
    QueryGeneration {
        script_id: String,
        reply: oneshot::Sender<Option<u64>>,
    },
    QueryDependents {
        lib_path: PathBuf,
        reply: oneshot::Sender<Vec<String>>,
    },
    InvokeEvent {
        script_id: String,
        handler_name: String,
        ctx_meta: InteractionMeta,
        args: serde_json::Value,
        reply: oneshot::Sender<Result<InvocationOutcome, LuaRuntimeError>>,
    },
    DispatchOverlaySelect {
        ctx_meta: InteractionMeta,
        overlay_id: String,
        item_id: String,
        index: u16,
        reply: oneshot::Sender<Vec<oneshot::Receiver<Result<InvocationOutcome, LuaRuntimeError>>>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Shared execution guard embedded in every Lua userdata handle of a script generation.
#[derive(Clone)]
struct VmExecutionGuard {
    script_id: String,
    generation: u64,
    staging: Rc<Cell<bool>>,
    cancel_token: CancellationToken,
    live_generations: Rc<RefCell<HashMap<String, u64>>>,
}

impl VmExecutionGuard {
    fn check_side_effect_allowed(&self, op: &str) -> Result<(), LuaHostErr> {
        if self.staging.get() {
            return Err(LuaHostErr::script_error(format!(
                "{op} is disabled during script initialization"
            )));
        }
        if self.cancel_token.is_cancelled() {
            return Err(LuaHostErr::cancelled(format!(
                "script `{}` generation {} was cancelled",
                self.script_id, self.generation
            )));
        }
        let is_live =
            self.live_generations.borrow().get(&self.script_id).copied() == Some(self.generation);
        if !is_live {
            return Err(LuaHostErr::stale_context(format!(
                "script `{}` generation {} was superseded",
                self.script_id, self.generation
            )));
        }
        Ok(())
    }
}

/// Sliding-window per-script UI patch rate limiter.
struct PatchRateLimiter {
    max_per_sec: u32,
    timestamps: VecDeque<Instant>,
}

impl PatchRateLimiter {
    fn new(max_per_sec: u32) -> Self {
        Self {
            max_per_sec: max_per_sec.max(1),
            timestamps: VecDeque::new(),
        }
    }

    fn check_and_record(&mut self) -> Result<(), LuaHostErr> {
        let now = Instant::now();
        let window = Duration::from_secs(1);
        while let Some(&front) = self.timestamps.front() {
            if now.duration_since(front) >= window {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
        if self.timestamps.len() >= usize::try_from(self.max_per_sec).unwrap_or(usize::MAX) {
            return Err(LuaHostErr::budget_exceeded(format!(
                "UI patch rate limit ({}/sec) exceeded",
                self.max_per_sec
            )));
        }
        self.timestamps.push_back(now);
        Ok(())
    }
}

struct PendingInvocation {
    ctx_meta: InteractionMeta,
    args: serde_json::Value,
    reply: oneshot::Sender<Result<InvocationOutcome, LuaRuntimeError>>,
}

struct HandlerSlot {
    script_id: String,
    handler_name: String,
    func_key: Rc<RegistryKey>,
    policy: ConcurrencyPolicy,
    event_mask: u8,
    running: usize,
    pending: Option<PendingInvocation>,
}

struct RegisteredTimerSpec {
    name: String,
    interval_ms: u64,
    policy: ConcurrencyPolicy,
    func_key: Rc<RegistryKey>,
}

struct ScriptInstance {
    script_id: String,
    generation: u64,
    lua: Rc<Lua>,
    active_budget: ActiveBudgetSlot,
    cancel_token: CancellationToken,
    guard: VmExecutionGuard,
    patch_limiter: Rc<RefCell<PatchRateLimiter>>,
    handlers: HashMap<String, Rc<RefCell<HandlerSlot>>>,
    modal_handlers: HashMap<String, Vec<Rc<RefCell<HandlerSlot>>>>,
    timers: Vec<RegisteredTimerSpec>,
    dependencies: Vec<PathBuf>,
}

impl ScriptInstance {
    fn cancel_and_drain(&self) {
        self.cancel_token.cancel();
        for slot_rc in self
            .handlers
            .values()
            .chain(self.modal_handlers.values().flatten())
        {
            let mut slot = slot_rc.borrow_mut();
            if let Some(pending) = slot.pending.take() {
                let _ = pending.reply.send(Err(LuaRuntimeError::Cancelled {
                    script_id: self.script_id.clone(),
                }));
            }
        }
    }
}

struct SupervisorState {
    config: LuaRuntimeConfig,
    bridge: Arc<dyn LuaHostBridge>,
    state_store: Arc<StateStore>,
    scripts: HashMap<String, ScriptInstance>,
    live_generations: Rc<RefCell<HashMap<String, u64>>>,
    generation_counters: HashMap<String, u64>,
}

async fn supervisor_loop(
    config: LuaRuntimeConfig,
    bridge: Arc<dyn LuaHostBridge>,
    state_store: Arc<StateStore>,
    mut cmd_rx: mpsc::Receiver<LuaCommand>,
) {
    let mut state = SupervisorState {
        config,
        bridge,
        state_store,
        scripts: HashMap::new(),
        live_generations: Rc::new(RefCell::new(HashMap::new())),
        generation_counters: HashMap::new(),
    };

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            LuaCommand::LoadOrReload {
                script_id,
                source,
                reply,
            } => {
                let res = handle_load_or_reload(&mut state, &script_id, &source);
                let _ = reply.send(res);
            }
            LuaCommand::Unload { script_id, reply } => {
                let existed = if let Some(old) = state.scripts.remove(&script_id) {
                    state.live_generations.borrow_mut().remove(&script_id);
                    old.cancel_and_drain();
                    drop(old);
                    true
                } else {
                    false
                };
                let _ = reply.send(existed);
            }
            LuaCommand::QueryGeneration { script_id, reply } => {
                let gen_opt = state.scripts.get(&script_id).map(|s| s.generation);
                let _ = reply.send(gen_opt);
            }
            LuaCommand::QueryDependents { lib_path, reply } => {
                let mut dependents: Vec<String> = state
                    .scripts
                    .values()
                    .filter(|inst| inst.dependencies.iter().any(|p| p == &lib_path))
                    .map(|inst| inst.script_id.clone())
                    .collect();
                dependents.sort();
                let _ = reply.send(dependents);
            }
            LuaCommand::InvokeEvent {
                script_id,
                handler_name,
                ctx_meta,
                args,
                reply,
            } => {
                handle_invoke_event(&state, &script_id, &handler_name, ctx_meta, args, reply);
            }
            LuaCommand::DispatchOverlaySelect {
                ctx_meta,
                overlay_id,
                item_id,
                index,
                reply,
            } => {
                let receivers =
                    handle_dispatch_overlay_select(&state, &ctx_meta, &overlay_id, &item_id, index);
                let _ = reply.send(receivers);
            }
            LuaCommand::Shutdown { reply } => {
                for (_, inst) in state.scripts.drain() {
                    inst.cancel_and_drain();
                }
                state.live_generations.borrow_mut().clear();
                let _ = reply.send(());
                break;
            }
        }
    }

    // Ensure every remaining script is cancelled on channel close as well.
    for (_, inst) in state.scripts.drain() {
        inst.cancel_and_drain();
    }
    state.live_generations.borrow_mut().clear();
}

#[derive(Default)]
struct StagingRegistry {
    handlers: Vec<(String, ConcurrencyPolicy, u8, RegistryKey, String)>,
    modal_handlers: Vec<(String, ConcurrencyPolicy, RegistryKey, String)>,
    timers: Vec<(String, u64, ConcurrencyPolicy, RegistryKey, String)>,
    widget_templates: Vec<(LuaWidgetTemplateDef, String, Option<String>)>,
}

#[allow(clippy::too_many_lines)]
fn handle_load_or_reload(
    state: &mut SupervisorState,
    script_id: &str,
    source: &str,
) -> Result<LoadReport, LuaRuntimeError> {
    if script_id.is_empty() {
        return Err(LuaRuntimeError::InitError {
            script_id: script_id.to_owned(),
            line: None,
            message: "script_id cannot be empty".to_owned(),
        });
    }

    if source.len() > state.config.sandbox.max_chunk_bytes {
        return Err(LuaRuntimeError::CompileError {
            script_id: script_id.to_owned(),
            line: None,
            message: format!(
                "script size ({} bytes) exceeds limit ({} bytes)",
                source.len(),
                state.config.sandbox.max_chunk_bytes
            ),
        });
    }

    if let Err(msg) = reject_binary_chunk(source.as_bytes()) {
        return Err(LuaRuntimeError::CompileError {
            script_id: script_id.to_owned(),
            line: None,
            message: msg,
        });
    }

    // 1. Allocate candidate generation & isolated sandboxed VM with staging = true.
    let next_gen = state
        .generation_counters
        .get(script_id)
        .copied()
        .unwrap_or(0)
        .saturating_add(1);

    let vm = create_sandboxed_vm(script_id, &state.config.sandbox).map_err(|e| {
        LuaRuntimeError::RuntimeInit {
            message: format!("failed to construct sandboxed VM for `{script_id}`: {e}"),
        }
    })?;

    let staging_flag = Rc::new(Cell::new(true));
    let cancel_token = CancellationToken::new();
    let guard = VmExecutionGuard {
        script_id: script_id.to_owned(),
        generation: next_gen,
        staging: Rc::clone(&staging_flag),
        cancel_token: cancel_token.clone(),
        live_generations: Rc::clone(&state.live_generations),
    };
    let patch_limiter = Rc::new(RefCell::new(PatchRateLimiter::new(
        state.config.max_ui_patches_per_sec,
    )));
    let registry = Rc::new(RefCell::new(StagingRegistry::default()));

    // Expose `deck` global and a staging-guarded `ctx` global during top-level init so that
    // calling `ctx:host()` / `ctx:ui()` / `ctx:http()` / `deck.state:set()` during init fails
    // explicitly with a clear diagnostic error.
    let deck_handle = DeckHandle {
        guard: guard.clone(),
        state_store: Arc::clone(&state.state_store),
        registry: Rc::clone(&registry),
        module_stack: Rc::clone(&vm.module_stack),
        min_timer_interval_ms: state.config.min_timer_interval_ms,
        max_timers: state.config.max_timers_per_script,
        max_handlers: state.config.max_handlers_per_script,
    };
    let staging_ctx = ScriptContext {
        meta: InteractionMeta::new("staging", "active", 0),
        guard: guard.clone(),
        bridge: Arc::clone(&state.bridge),
        state_store: Arc::clone(&state.state_store),
        http_policy: state.config.http_policy.clone(),
        patch_limiter: Rc::clone(&patch_limiter),
    };

    vm.lua
        .globals()
        .set("deck", deck_handle)
        .map_err(|e| LuaRuntimeError::RuntimeInit {
            message: format!("failed to install `deck` global: {e}"),
        })?;
    install_ui_builder_global(&vm.lua, Rc::clone(&staging_flag)).map_err(|e| {
        LuaRuntimeError::RuntimeInit {
            message: format!("failed to install `ui` global: {e}"),
        }
    })?;
    vm.lua
        .globals()
        .set("ctx", staging_ctx)
        .map_err(|e| LuaRuntimeError::RuntimeInit {
            message: format!("failed to install staging `ctx`: {e}"),
        })?;

    // 2. Compile strictly in Text mode with line-preserving chunk name.
    let chunk_name = format!("@{script_id}.lua");
    let compiled_fn = vm
        .lua
        .load(source)
        .set_name(chunk_name)
        .set_mode(ChunkMode::Text)
        .into_function()
        .map_err(|e| {
            let msg = e.to_string();
            LuaRuntimeError::CompileError {
                script_id: script_id.to_owned(),
                line: extract_lua_line(&msg),
                message: msg,
            }
        })?;

    // 3. Execute top-level chunk under sticky sync budget.
    let init_budget = Arc::new(BudgetTracker::from_config(&state.config.sandbox));
    let init_res: mlua::Result<Value> = {
        arm_main_thread_hook(
            &vm.lua,
            &vm.active_budget,
            state.config.sandbox.hook_instruction_interval,
        );
        let _budget_guard =
            ActiveBudgetGuard::enter(vm.active_budget.clone(), Arc::clone(&init_budget));
        compiled_fn.call::<Value>(())
    };

    let returned_value = match init_res {
        Ok(v) => v,
        Err(e) => {
            // Candidate VM drops on return; previous generation remains untouched!
            if let Some(reason) = extract_budget_exceeded(&e) {
                return Err(LuaRuntimeError::BudgetExceeded {
                    script_id: script_id.to_owned(),
                    reason,
                });
            }
            if is_memory_error(&e) {
                return Err(LuaRuntimeError::MemoryLimitExceeded {
                    script_id: script_id.to_owned(),
                });
            }
            let msg = e.to_string();
            return Err(LuaRuntimeError::InitError {
                script_id: script_id.to_owned(),
                line: extract_lua_line(&msg),
                message: msg,
            });
        }
    };

    // Remove staging `ctx` from globals so runtime handlers receive explicit `ctx` parameter only.
    let _ = vm.lua.globals().set("ctx", Value::Nil);

    // 4. Collect handlers from `deck:on(...)` AND optional returned table `{ on_press = fn }`.
    let mut handlers_map: HashMap<String, Rc<RefCell<HandlerSlot>>> = HashMap::new();
    let mut handler_sources: BTreeMap<String, String> = BTreeMap::new();
    let mut reg_borrow = registry.borrow_mut();

    for (name, policy, event_mask, key, source_path) in reg_borrow.handlers.drain(..) {
        handler_sources.insert(name.clone(), source_path);
        handlers_map.insert(
            name.clone(),
            Rc::new(RefCell::new(HandlerSlot {
                script_id: script_id.to_owned(),
                handler_name: name,
                func_key: Rc::new(key),
                policy,
                event_mask,
                running: 0,
                pending: None,
            })),
        );
    }

    let mut modal_handlers_map: HashMap<String, Vec<Rc<RefCell<HandlerSlot>>>> = HashMap::new();
    for (overlay_id, policy, key, _source_path) in reg_borrow.modal_handlers.drain(..) {
        modal_handlers_map
            .entry(overlay_id.clone())
            .or_default()
            .push(Rc::new(RefCell::new(HandlerSlot {
                script_id: script_id.to_owned(),
                handler_name: format!("modal:{overlay_id}"),
                func_key: Rc::new(key),
                policy,
                event_mask: u8::MAX,
                running: 0,
                pending: None,
            })));
    }

    collect_returned_handlers(
        &vm.lua,
        script_id,
        returned_value,
        state.config.max_handlers_per_script,
        &mut handlers_map,
        &mut handler_sources,
    )?;

    let mut timer_sources: BTreeMap<String, usize> = BTreeMap::new();
    let timers: Vec<RegisteredTimerSpec> = reg_borrow
        .timers
        .drain(..)
        .map(|(name, interval_ms, policy, key, source_path)| {
            *timer_sources.entry(source_path).or_insert(0) += 1;
            RegisteredTimerSpec {
                name,
                interval_ms,
                policy,
                func_key: Rc::new(key),
            }
        })
        .collect();

    let raw_templates = std::mem::take(&mut reg_borrow.widget_templates);
    drop(reg_borrow);

    let top_level_rel = format!("{script_id}.lua");
    let mut templates_per_file: HashMap<String, usize> = HashMap::new();
    for (_, src_path, _) in &raw_templates {
        *templates_per_file.entry(src_path.clone()).or_insert(0) += 1;
    }
    let widget_templates: Vec<LuaWidgetTemplateDef> = raw_templates
        .into_iter()
        .map(|(mut def, src_path, mod_source)| {
            let count_in_file = templates_per_file
                .get(src_path.as_str())
                .copied()
                .unwrap_or(0);
            // Attach full script/module source only for single-template files <= 16 KiB;
            // multi-template or larger files leave `lua_code = None` so Hub generates concise
            // per-template Lua code.
            if count_in_file == 1 {
                if let Some(code) = mod_source {
                    if code.len() <= DEFAULT_MAX_UI_PAYLOAD_BYTES {
                        def.lua_code = Some(code);
                    }
                } else if src_path == top_level_rel && source.len() <= DEFAULT_MAX_UI_PAYLOAD_BYTES
                {
                    def.lua_code = Some(source.to_owned());
                }
            }
            def
        })
        .collect();

    let dependencies = vm.dependencies.borrow().clone();
    let mut handler_names: Vec<String> = handlers_map.keys().cloned().collect();
    handler_names.sort();
    let mut modal_handler_names: Vec<String> = modal_handlers_map.keys().cloned().collect();
    modal_handler_names.sort();
    let timer_count = timers.len();

    // 5. Transactional Commit: flip staging = false, publish new generation, cancel old generation!
    staging_flag.set(false);
    state
        .generation_counters
        .insert(script_id.to_owned(), next_gen);
    state
        .live_generations
        .borrow_mut()
        .insert(script_id.to_owned(), next_gen);

    let new_instance = ScriptInstance {
        script_id: script_id.to_owned(),
        generation: next_gen,
        lua: vm.lua,
        active_budget: vm.active_budget,
        cancel_token,
        guard,
        patch_limiter,
        handlers: handlers_map,
        modal_handlers: modal_handlers_map,
        timers,
        dependencies: dependencies.clone(),
    };

    if let Some(old_instance) = state.scripts.insert(script_id.to_owned(), new_instance) {
        old_instance.cancel_and_drain();
        drop(old_instance);
    }

    // 6. Start registered periodic timers for the newly committed generation.
    if let Some(live_inst) = state.scripts.get(script_id) {
        spawn_script_timers(live_inst, &state.config, &state.bridge, &state.state_store);
    }

    tracing::info!(
        target: "openplaten_lua::supervisor",
        script_id = %script_id,
        generation = next_gen,
        handlers = handler_names.len(),
        modal_handlers = modal_handler_names.len(),
        timers = timer_count,
        widget_templates = widget_templates.len(),
        "committed script generation"
    );

    Ok(LoadReport {
        script_id: script_id.to_owned(),
        generation: next_gen,
        handlers: handler_names,
        modal_handlers: modal_handler_names,
        timer_count,
        dependencies,
        widget_templates,
        handler_sources,
        timer_sources,
    })
}

fn collect_returned_handlers(
    lua: &Lua,
    script_id: &str,
    returned: Value,
    max_handlers: usize,
    out: &mut HashMap<String, Rc<RefCell<HandlerSlot>>>,
    handler_sources: &mut BTreeMap<String, String>,
) -> Result<(), LuaRuntimeError> {
    match returned {
        Value::Nil => Ok(()),
        Value::Table(tbl) => {
            for pair in tbl.pairs::<Value, Value>() {
                let (k, v) = pair.map_err(|e| LuaRuntimeError::InitError {
                    script_id: script_id.to_owned(),
                    line: None,
                    message: format!("failed to iterate returned module table: {e}"),
                })?;
                let Value::String(name_s) = k else {
                    return Err(LuaRuntimeError::InitError {
                        script_id: script_id.to_owned(),
                        line: None,
                        message: "returned handler table keys must be strings".to_owned(),
                    });
                };
                let name = name_s
                    .to_str()
                    .map_err(|e| LuaRuntimeError::InitError {
                        script_id: script_id.to_owned(),
                        line: None,
                        message: format!("non-UTF-8 handler name: {e}"),
                    })?
                    .to_owned();

                let (func, policy) = match v {
                    Value::Function(f) => (f, ConcurrencyPolicy::default()),
                    Value::Table(spec) => {
                        let handler_val = spec
                            .raw_get::<Value>("handler")
                            .ok()
                            .filter(|val| !val.is_nil())
                            .or_else(|| spec.raw_get::<Value>("fn").ok());
                        let Some(Value::Function(f)) = handler_val else {
                            return Err(LuaRuntimeError::InitError {
                                script_id: script_id.to_owned(),
                                line: None,
                                message: format!(
                                    "returned handler table entry `{name}` must contain `handler` or `fn` function"
                                ),
                            });
                        };
                        let pol = parse_concurrency_opt(Some(&spec), ConcurrencyPolicy::default())
                            .map_err(|msg| LuaRuntimeError::InitError {
                                script_id: script_id.to_owned(),
                                line: None,
                                message: msg,
                            })?;
                        (f, pol)
                    }
                    _ => {
                        return Err(LuaRuntimeError::InitError {
                            script_id: script_id.to_owned(),
                            line: None,
                            message: format!(
                                "returned handler `{name}` must be a function or {{ handler = fn, concurrency = ... }}"
                            ),
                        });
                    }
                };

                if !out.contains_key(&name) && out.len() >= max_handlers {
                    return Err(LuaRuntimeError::InitError {
                        script_id: script_id.to_owned(),
                        line: None,
                        message: format!("handler count exceeds limit ({max_handlers})"),
                    });
                }

                let key =
                    lua.create_registry_value(func)
                        .map_err(|e| LuaRuntimeError::InitError {
                            script_id: script_id.to_owned(),
                            line: None,
                            message: format!("failed to register handler `{name}`: {e}"),
                        })?;

                handler_sources.insert(name.clone(), format!("{script_id}.lua"));
                out.insert(
                    name.clone(),
                    Rc::new(RefCell::new(HandlerSlot {
                        script_id: script_id.to_owned(),
                        handler_name: name,
                        func_key: Rc::new(key),
                        policy,
                        event_mask: DEFAULT_EVENT_MASK,
                        running: 0,
                        pending: None,
                    })),
                );
            }
            Ok(())
        }
        other => Err(LuaRuntimeError::InitError {
            script_id: script_id.to_owned(),
            line: None,
            message: format!(
                "script top-level chunk must return nil or a handler table, got {}",
                other.type_name()
            ),
        }),
    }
}

#[derive(Clone)]
struct ExecutionEnv {
    lua: Rc<Lua>,
    active_budget: ActiveBudgetSlot,
    cancel_token: CancellationToken,
    guard: VmExecutionGuard,
    patch_limiter: Rc<RefCell<PatchRateLimiter>>,
    sandbox_config: SandboxConfig,
    http_policy: HttpPolicy,
    async_timeout: Duration,
    bridge: Arc<dyn LuaHostBridge>,
    state_store: Arc<StateStore>,
}

fn handle_invoke_event(
    state: &SupervisorState,
    script_id: &str,
    handler_name: &str,
    ctx_meta: InteractionMeta,
    args: serde_json::Value,
    reply: oneshot::Sender<Result<InvocationOutcome, LuaRuntimeError>>,
) {
    let Some(inst) = state.scripts.get(script_id) else {
        let _ = reply.send(Err(LuaRuntimeError::ScriptNotFound {
            script_id: script_id.to_owned(),
        }));
        return;
    };

    let Some(slot_rc) = inst.handlers.get(handler_name).cloned() else {
        let _ = reply.send(Err(LuaRuntimeError::HandlerNotFound {
            script_id: script_id.to_owned(),
            handler: handler_name.to_owned(),
        }));
        return;
    };

    // Filter handler invocation by its subscribed `events` bitmask (default: press + slider).
    let kind_opt = ctx_meta
        .event_kind
        .as_deref()
        .or_else(|| args.get("kind").and_then(serde_json::Value::as_str));
    if !event_kind_matches_mask(kind_opt, slot_rc.borrow().event_mask) {
        let _ = reply.send(Ok(InvocationOutcome::ok(None)));
        return;
    }

    let env = ExecutionEnv {
        lua: Rc::clone(&inst.lua),
        active_budget: inst.active_budget.clone(),
        cancel_token: inst.cancel_token.clone(),
        guard: inst.guard.clone(),
        patch_limiter: Rc::clone(&inst.patch_limiter),
        sandbox_config: state.config.sandbox.clone(),
        http_policy: state.config.http_policy.clone(),
        async_timeout: state.config.async_timeout,
        bridge: Arc::clone(&state.bridge),
        state_store: Arc::clone(&state.state_store),
    };

    dispatch_into_slot(
        slot_rc,
        env,
        PendingInvocation {
            ctx_meta,
            args,
            reply,
        },
    );
}

fn handle_dispatch_overlay_select(
    state: &SupervisorState,
    ctx_meta: &InteractionMeta,
    overlay_id: &str,
    item_id: &str,
    index: u16,
) -> Vec<oneshot::Receiver<Result<InvocationOutcome, LuaRuntimeError>>> {
    let args = serde_json::json!({
        "overlay_id": overlay_id,
        "id": item_id,
        "item_id": item_id,
        "index": u32::from(index) + 1,
        "zero_index": index,
    });
    let mut script_ids: Vec<&String> = state.scripts.keys().collect();
    script_ids.sort();
    let mut receivers = Vec::new();
    for sid in script_ids {
        let Some(inst) = state.scripts.get(sid) else {
            continue;
        };
        let Some(slots) = inst.modal_handlers.get(overlay_id) else {
            continue;
        };
        let env = ExecutionEnv {
            lua: Rc::clone(&inst.lua),
            active_budget: inst.active_budget.clone(),
            cancel_token: inst.cancel_token.clone(),
            guard: inst.guard.clone(),
            patch_limiter: Rc::clone(&inst.patch_limiter),
            sandbox_config: state.config.sandbox.clone(),
            http_policy: state.config.http_policy.clone(),
            async_timeout: state.config.async_timeout,
            bridge: Arc::clone(&state.bridge),
            state_store: Arc::clone(&state.state_store),
        };
        for slot_rc in slots {
            let (tx, rx) = oneshot::channel();
            dispatch_into_slot(
                Rc::clone(slot_rc),
                env.clone(),
                PendingInvocation {
                    ctx_meta: ctx_meta.clone(),
                    args: args.clone(),
                    reply: tx,
                },
            );
            receivers.push(rx);
        }
    }
    receivers
}

fn dispatch_into_slot(
    slot_rc: Rc<RefCell<HandlerSlot>>,
    env: ExecutionEnv,
    invocation: PendingInvocation,
) {
    let to_spawn = {
        let mut slot = slot_rc.borrow_mut();
        match slot.policy {
            ConcurrencyPolicy::DropIfRunning => {
                if slot.running >= 1 {
                    let _ = invocation.reply.send(Err(LuaRuntimeError::DroppedByPolicy {
                        script_id: slot.script_id.clone(),
                        handler: slot.handler_name.clone(),
                    }));
                    return;
                }
                slot.running += 1;
                Some(invocation)
            }
            ConcurrencyPolicy::ReplacePending => {
                if slot.running == 0 {
                    slot.running += 1;
                    Some(invocation)
                } else {
                    if let Some(prev) = slot.pending.replace(invocation) {
                        let _ = prev.reply.send(Err(LuaRuntimeError::DroppedByPolicy {
                            script_id: slot.script_id.clone(),
                            handler: slot.handler_name.clone(),
                        }));
                    }
                    None
                }
            }
            ConcurrencyPolicy::QueueOne => {
                if slot.running == 0 {
                    slot.running += 1;
                    Some(invocation)
                } else if slot.pending.is_none() {
                    slot.pending = Some(invocation);
                    None
                } else {
                    let _ = invocation.reply.send(Err(LuaRuntimeError::DroppedByPolicy {
                        script_id: slot.script_id.clone(),
                        handler: slot.handler_name.clone(),
                    }));
                    None
                }
            }
            ConcurrencyPolicy::Bounded(limit) => {
                let cap = limit.clamp(1, MAX_HANDLER_CONCURRENCY);
                if slot.running >= cap {
                    let _ = invocation.reply.send(Err(LuaRuntimeError::DroppedByPolicy {
                        script_id: slot.script_id.clone(),
                        handler: slot.handler_name.clone(),
                    }));
                    return;
                }
                slot.running += 1;
                Some(invocation)
            }
        }
    };

    if let Some(inv) = to_spawn {
        spawn_handler_task(slot_rc, env, inv);
    }
}

/// Panic- and cancellation-safe RAII guard ensuring `slot.running` is always decremented and any
/// queued pending invocation is dispatched or cancelled cleanly even if a task aborts/panics.
struct SlotReleaseGuard {
    slot_rc: Rc<RefCell<HandlerSlot>>,
    env: ExecutionEnv,
    released: bool,
}

impl SlotReleaseGuard {
    fn new(slot_rc: Rc<RefCell<HandlerSlot>>, env: ExecutionEnv) -> Self {
        Self {
            slot_rc,
            env,
            released: false,
        }
    }

    fn release_inner(&mut self) -> Option<PendingInvocation> {
        if self.released {
            return None;
        }
        self.released = true;
        let mut slot = self.slot_rc.borrow_mut();
        slot.running = slot.running.saturating_sub(1);
        if self.env.cancel_token.is_cancelled() {
            if let Some(pending) = slot.pending.take() {
                let _ = pending.reply.send(Err(LuaRuntimeError::Cancelled {
                    script_id: slot.script_id.clone(),
                }));
            }
            None
        } else if slot.running == 0 {
            if let Some(next) = slot.pending.take() {
                slot.running += 1;
                Some(next)
            } else {
                None
            }
        } else {
            None
        }
    }
}

impl Drop for SlotReleaseGuard {
    fn drop(&mut self) {
        if let Some(next) = self.release_inner() {
            spawn_handler_task(Rc::clone(&self.slot_rc), self.env.clone(), next);
        }
    }
}

fn spawn_handler_task(
    slot_rc: Rc<RefCell<HandlerSlot>>,
    env: ExecutionEnv,
    invocation: PendingInvocation,
) {
    tokio::task::spawn_local(async move {
        let mut guard = SlotReleaseGuard::new(Rc::clone(&slot_rc), env.clone());
        let func_key = Rc::clone(&slot_rc.borrow().func_key);
        let outcome =
            run_single_invocation(&env, &func_key, invocation.ctx_meta, invocation.args).await;
        let _ = invocation.reply.send(Ok(outcome));

        if let Some(next) = guard.release_inner() {
            spawn_handler_task(slot_rc, env, next);
        }
    });
}

fn spawn_script_timers(
    inst: &ScriptInstance,
    config: &LuaRuntimeConfig,
    bridge: &Arc<dyn LuaHostBridge>,
    state_store: &Arc<StateStore>,
) {
    for timer in &inst.timers {
        let slot_rc = Rc::new(RefCell::new(HandlerSlot {
            script_id: inst.script_id.clone(),
            handler_name: timer.name.clone(),
            func_key: Rc::clone(&timer.func_key),
            policy: timer.policy,
            event_mask: u8::MAX,
            running: 0,
            pending: None,
        }));
        let env = ExecutionEnv {
            lua: Rc::clone(&inst.lua),
            active_budget: inst.active_budget.clone(),
            cancel_token: inst.cancel_token.clone(),
            guard: inst.guard.clone(),
            patch_limiter: Rc::clone(&inst.patch_limiter),
            sandbox_config: config.sandbox.clone(),
            http_policy: config.http_policy.clone(),
            async_timeout: config.async_timeout,
            bridge: Arc::clone(bridge),
            state_store: Arc::clone(state_store),
        };
        let period = Duration::from_millis(timer.interval_ms);
        let cancel = inst.cancel_token.clone();
        let script_id = inst.script_id.clone();
        let timer_name = timer.name.clone();

        tokio::task::spawn_local(async move {
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // First tick completes immediately in Tokio; wait one full period before firing.
            interval.tick().await;

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        break;
                    }
                    _ = interval.tick() => {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let (tx, _rx) = oneshot::channel();
                        let meta = InteractionMeta::new("timer", "active", 0);
                        dispatch_into_slot(
                            Rc::clone(&slot_rc),
                            env.clone(),
                            PendingInvocation {
                                ctx_meta: meta,
                                args: serde_json::json!({ "timer": timer_name }),
                                reply: tx,
                            },
                        );
                    }
                }
            }
            tracing::debug!(
                target: "openplaten_lua::timer",
                script_id = %script_id,
                timer = %timer_name,
                "timer stopped"
            );
        });
    }
}

async fn run_single_invocation(
    env: &ExecutionEnv,
    func_key: &RegistryKey,
    ctx_meta: InteractionMeta,
    args: serde_json::Value,
) -> InvocationOutcome {
    if env.cancel_token.is_cancelled() {
        return InvocationOutcome::err(LuaErrorObj::new(
            LuaErrorCode::Cancelled,
            format!("script `{}` was cancelled", env.guard.script_id),
        ));
    }

    let func: Function = match env.lua.registry_value(func_key) {
        Ok(f) => f,
        Err(e) => {
            return InvocationOutcome::err(LuaErrorObj::new(
                LuaErrorCode::ScriptError,
                format!("failed to resolve handler function: {e}"),
            ));
        }
    };

    let ctx_ud = ScriptContext {
        meta: ctx_meta,
        guard: env.guard.clone(),
        bridge: Arc::clone(&env.bridge),
        state_store: Arc::clone(&env.state_store),
        http_policy: env.http_policy.clone(),
        patch_limiter: Rc::clone(&env.patch_limiter),
    };

    let budget = Arc::new(BudgetTracker::from_config(&env.sandbox_config));
    let lua_args = {
        let _marshal_guard =
            ActiveBudgetGuard::enter(env.active_budget.clone(), Arc::clone(&budget));
        match json_to_lua(&env.lua, &args, 0) {
            Ok(v) => v,
            Err(e) => {
                return InvocationOutcome::err(LuaErrorObj::new(
                    LuaErrorCode::ScriptError,
                    format!("failed to marshal handler args: {e}"),
                ));
            }
        }
    };

    let thread = match env.lua.create_thread(func) {
        Ok(t) => t,
        Err(e) => {
            return InvocationOutcome::err(LuaErrorObj::new(
                LuaErrorCode::ScriptError,
                format!("failed to create handler coroutine: {e}"),
            ));
        }
    };
    let thread_for_hook = thread.clone();
    let async_fut = thread.into_async::<MultiValue>((ctx_ud, lua_args));
    let budgeted_fut = BudgetedFuture {
        inner: Box::pin(async_fut),
        thread: thread_for_hook,
        hook_interval: env.sandbox_config.hook_instruction_interval,
        slot: env.active_budget.clone(),
        tracker: Arc::clone(&budget),
    };

    let cancel = env.cancel_token.clone();
    let timeout_dur = env.async_timeout;

    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            budget.trip("cancelled by hot-reload or unload");
            InvocationOutcome::err(LuaErrorObj::new(
                LuaErrorCode::Cancelled,
                format!("script `{}` generation {} was cancelled", env.guard.script_id, env.guard.generation),
            ))
        }
        timed = tokio::time::timeout(timeout_dur, budgeted_fut) => {
            match timed {
                Ok(Ok(mv)) => interpret_handler_return(&mv),
                Ok(Err(e)) => {
                    if let Some(reason) = extract_budget_exceeded(&e).or_else(|| budget.aborted_reason()) {
                        InvocationOutcome::err(LuaErrorObj::new(LuaErrorCode::BudgetExceeded, reason))
                    } else if is_memory_error(&e) {
                        InvocationOutcome::err(LuaErrorObj::new(
                            LuaErrorCode::BudgetExceeded,
                            "script memory limit exceeded",
                        ))
                    } else {
                        InvocationOutcome::err(LuaErrorObj::new(
                            LuaErrorCode::ScriptError,
                            e.to_string(),
                        ))
                    }
                }
                Err(_) => {
                    budget.trip(format!("async timeout ({}ms) exceeded", timeout_dur.as_millis()));
                    InvocationOutcome::err(LuaErrorObj::new(
                        LuaErrorCode::Timeout,
                        format!("handler timed out after {}ms", timeout_dur.as_millis()),
                    ))
                }
            }
        }
    }
}

fn interpret_handler_return(mv: &MultiValue) -> InvocationOutcome {
    let mut iter = mv.iter();
    let first = iter.next();
    let second = iter.next();

    // Uniform Lua `(nil, { code, message })` error propagation.
    if matches!(first, Some(Value::Nil))
        && let Some(err_val) = second
    {
        if let Some(err_obj) = LuaErrorObj::from_lua_value(err_val) {
            return InvocationOutcome::err(err_obj);
        }
        if let Value::String(s) = err_val {
            return InvocationOutcome::err(LuaErrorObj::new(
                LuaErrorCode::ScriptError,
                s.to_string_lossy(),
            ));
        }
    }

    match first {
        None | Some(Value::Nil) => InvocationOutcome::ok(None),
        Some(val) => match lua_to_json(val) {
            Ok(json) => InvocationOutcome::ok(Some(json)),
            Err(msg) => InvocationOutcome::err(LuaErrorObj::new(LuaErrorCode::ScriptError, msg)),
        },
    }
}

/// Future wrapper that installs a handler's [`BudgetTracker`] and arms `thread.set_hook(...)`
/// around every `poll` slice so sync wall-clock time only measures active Lua execution and
/// `mlua 0.10`'s single active `hook_thread` is always pointed at the executing coroutine.
struct BudgetedFuture<F> {
    inner: Pin<Box<F>>,
    thread: Thread,
    hook_interval: u32,
    slot: ActiveBudgetSlot,
    tracker: Arc<BudgetTracker>,
}

impl<F: Future> Future for BudgetedFuture<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let _guard = ActiveBudgetGuard::enter(self.slot.clone(), Arc::clone(&self.tracker));
        arm_coroutine_hook(&self.thread, &self.slot, self.hook_interval);
        self.inner.as_mut().poll(cx)
    }
}

// ============================================================================
// Lua Userdata API: `deck`, `ctx`, `ctx:host()`, `ctx:ui()`, `ctx:http()`, `ctx:state()`
// ============================================================================

struct DeckHandle {
    guard: VmExecutionGuard,
    state_store: Arc<StateStore>,
    registry: Rc<RefCell<StagingRegistry>>,
    module_stack: Rc<RefCell<Vec<ModuleFrame>>>,
    min_timer_interval_ms: u64,
    max_timers: usize,
    max_handlers: usize,
}

impl DeckHandle {
    fn current_source_frame(&self) -> (String, Option<String>) {
        if let Some(frame) = self.module_stack.borrow().last() {
            (frame.rel_path.clone(), frame.source.clone())
        } else {
            (format!("{}.lua", self.guard.script_id), None)
        }
    }
}

impl UserData for DeckHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("state", |_, this| {
            Ok(StateHandle {
                guard: this.guard.clone(),
                state_store: Arc::clone(&this.state_store),
            })
        });
    }

    #[allow(clippy::too_many_lines)]
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `deck:on(event_name, [opts,] fn)`
        methods.add_method(
            "on",
            |lua, this, (event_name, second, third): (String, Value, Option<Function>)| {
                if !this.guard.staging.get() {
                    return Err(mlua::Error::RuntimeError(
                        "deck:on() can only be called during script initialization".to_owned(),
                    ));
                }
                if event_name.is_empty() {
                    return Err(mlua::Error::RuntimeError(
                        "deck:on() event name cannot be empty".to_owned(),
                    ));
                }

                let (opts_tbl, func) = match (second, third) {
                    (Value::Function(f), None) => (None, f),
                    (Value::Table(t), Some(f)) => (Some(t), f),
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "deck:on() expects (event, fn) or (event, opts, fn)".to_owned(),
                        ));
                    }
                };

                let policy = parse_concurrency_opt(opts_tbl.as_ref(), ConcurrencyPolicy::default())
                    .map_err(mlua::Error::RuntimeError)?;
                let event_mask =
                    parse_events_opt(opts_tbl.as_ref()).map_err(mlua::Error::RuntimeError)?;

                let mut reg = this.registry.borrow_mut();
                if reg.handlers.len() >= this.max_handlers {
                    return Err(mlua::Error::RuntimeError(format!(
                        "maximum handler limit ({}) exceeded",
                        this.max_handlers
                    )));
                }
                let key = lua.create_registry_value(func)?;
                let (source_path, _) = this.current_source_frame();
                reg.handlers
                    .push((event_name, policy, event_mask, key, source_path));
                Ok(())
            },
        );

        // `deck:on_modal(overlay_id, [opts,] handler_fn)`
        methods.add_method(
            "on_modal",
            |lua, this, (overlay_id, second, third): (String, Value, Option<Function>)| {
                if !this.guard.staging.get() {
                    return Err(mlua::Error::RuntimeError(
                        "deck:on_modal() can only be called during script initialization"
                            .to_owned(),
                    ));
                }
                if let Err(msg) = validate_overlay_id_str(&overlay_id, "deck:on_modal() overlay_id")
                {
                    return Err(mlua::Error::RuntimeError(msg));
                }

                let (opts_tbl, func) = match (second, third) {
                    (Value::Function(f), None) => (None, f),
                    (Value::Table(t), Some(f)) => (Some(t), f),
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "deck:on_modal() expects (overlay_id, fn) or (overlay_id, opts, fn)"
                                .to_owned(),
                        ));
                    }
                };

                let policy = parse_concurrency_opt(opts_tbl.as_ref(), ConcurrencyPolicy::default())
                    .map_err(mlua::Error::RuntimeError)?;

                let mut reg = this.registry.borrow_mut();
                if reg.modal_handlers.len() >= this.max_handlers {
                    return Err(mlua::Error::RuntimeError(format!(
                        "maximum modal handler limit ({}) exceeded",
                        this.max_handlers
                    )));
                }
                let key = lua.create_registry_value(func)?;
                let (source_path, _) = this.current_source_frame();
                reg.modal_handlers
                    .push((overlay_id, policy, key, source_path));
                Ok(())
            },
        );

        // `deck:every(interval_ms, [opts,] fn)`
        methods.add_method(
            "every",
            |lua, this, (interval_ms, second, third): (i64, Value, Option<Function>)| {
                if !this.guard.staging.get() {
                    return Err(mlua::Error::RuntimeError(
                        "deck:every() can only be called during script initialization".to_owned(),
                    ));
                }
                let Ok(ms) = u64::try_from(interval_ms) else {
                    return Err(mlua::Error::RuntimeError(
                        "deck:every() interval_ms must be positive".to_owned(),
                    ));
                };
                if ms < this.min_timer_interval_ms {
                    return Err(mlua::Error::RuntimeError(format!(
                        "deck:every() interval ({ms}ms) is below minimum ({}ms)",
                        this.min_timer_interval_ms
                    )));
                }

                let (opts_tbl, func) = match (second, third) {
                    (Value::Function(f), None) => (None, f),
                    (Value::Table(t), Some(f)) => (Some(t), f),
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "deck:every() expects (interval_ms, fn) or (interval_ms, opts, fn)"
                                .to_owned(),
                        ));
                    }
                };

                // Default timer policy is `DropIfRunning` to prevent pile-up.
                let policy =
                    parse_concurrency_opt(opts_tbl.as_ref(), ConcurrencyPolicy::DropIfRunning)
                        .map_err(mlua::Error::RuntimeError)?;
                let mut reg = this.registry.borrow_mut();
                if reg.timers.len() >= this.max_timers {
                    return Err(mlua::Error::RuntimeError(format!(
                        "maximum timer limit ({}) exceeded",
                        this.max_timers
                    )));
                }
                let timer_name = opts_tbl
                    .as_ref()
                    .and_then(|t| match t.raw_get::<Value>("name").ok()? {
                        Value::String(s) => s.to_str().ok().map(|st| st.to_owned()),
                        _ => None,
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("timer_{}", reg.timers.len()));

                let key = lua.create_registry_value(func)?;
                let (source_path, _) = this.current_source_frame();
                reg.timers.push((timer_name, ms, policy, key, source_path));
                Ok(())
            },
        );

        // `deck:define_widget(id, [meta_opts,] builder_fn)`
        methods.add_method(
            "define_widget",
            |lua, this, (widget_id, second, third): (String, Value, Option<Function>)| {
                if !this.guard.staging.get() {
                    return Err(mlua::Error::RuntimeError(
                        "deck:define_widget() can only be called during script initialization"
                            .to_owned(),
                    ));
                }
                let (source_path, mod_source) = this.current_source_frame();
                define_widget_into(
                    lua,
                    widget_id,
                    second,
                    third,
                    |f| {
                        let reg = this.registry.borrow();
                        let existing: Vec<LuaWidgetTemplateDef> = reg
                            .widget_templates
                            .iter()
                            .map(|(def, _, _)| def.clone())
                            .collect();
                        f(&existing)
                    },
                    |def| {
                        let mut reg = this.registry.borrow_mut();
                        if reg.widget_templates.len() >= MAX_WIDGET_TEMPLATES_PER_SCRIPT {
                            return Err(mlua::Error::RuntimeError(format!(
                                "maximum widget template limit ({MAX_WIDGET_TEMPLATES_PER_SCRIPT}) exceeded"
                            )));
                        }
                        if reg.widget_templates.iter().any(|(t, _, _)| t.id == def.id) {
                            return Err(mlua::Error::RuntimeError(format!(
                                "duplicate widget template id `{}`",
                                def.id
                            )));
                        }
                        reg.widget_templates.push((def, source_path, mod_source));
                        Ok(())
                    },
                    MAX_WIDGET_TEMPLATES_PER_SCRIPT,
                )
            },
        );
    }
}

/// Shared validated implementation of `deck:define_widget(id, [meta_opts,] builder_fn)` used by
/// both live script initialization (`DeckHandle`) and ephemeral Studio evaluation
/// (`eval_meta_widget_lua`).
fn define_widget_into<R, W>(
    lua: &Lua,
    widget_id: String,
    second: Value,
    third: Option<Function>,
    check_existing: R,
    commit_def: W,
    max_templates: usize,
) -> mlua::Result<()>
where
    R: FnOnce(&dyn Fn(&[LuaWidgetTemplateDef]) -> mlua::Result<()>) -> mlua::Result<()>,
    W: FnOnce(LuaWidgetTemplateDef) -> mlua::Result<()>,
{
    let (opts_tbl, builder_fn) = match (second, third) {
        (Value::Function(f), None) => (None, f),
        (Value::Table(t), Some(f)) => (Some(t), f),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "deck:define_widget() expects (id, builder_fn) or (id, meta_opts, builder_fn)"
                    .to_owned(),
            ));
        }
    };

    let meta =
        parse_widget_meta_opts(&widget_id, opts_tbl.as_ref()).map_err(mlua::Error::RuntimeError)?;

    check_existing(&|existing| {
        if existing.len() >= max_templates {
            return Err(mlua::Error::RuntimeError(format!(
                "maximum widget template limit ({max_templates}) exceeded"
            )));
        }
        if existing.iter().any(|t| t.id == widget_id) {
            return Err(mlua::Error::RuntimeError(format!(
                "duplicate widget template id `{widget_id}`"
            )));
        }
        Ok(())
    })?;

    // Invoke `builder_fn({})` immediately under the already-armed staging instruction
    // and wall-clock budget (without holding any RefCell borrowed).
    let empty_props = lua.create_table()?;
    let built: Value = builder_fn.call(empty_props)?;
    let Value::UserData(ud) = built else {
        return Err(mlua::Error::RuntimeError(format!(
            "deck:define_widget(`{widget_id}`) builder must return a ui.* node, got {}",
            built.type_name()
        )));
    };
    let root_node = ud.borrow::<UiNode>().map_err(|_| {
        mlua::Error::RuntimeError(format!(
            "deck:define_widget(`{widget_id}`) builder did not return a valid ui.* node"
        ))
    })?;
    let (flat_nodes, mut merged_actions) = root_node
        .flatten_with_actions()
        .map_err(mlua::Error::RuntimeError)?;
    for (k, v) in meta.default_actions {
        merged_actions.insert(k, v);
    }

    commit_def(LuaWidgetTemplateDef {
        id: widget_id,
        name: meta.name,
        description: meta.description,
        col_span: meta.col_span,
        row_span: meta.row_span,
        bg_rgb: meta.bg_rgb,
        fg_rgb: meta.fg_rgb,
        nodes: flat_nodes,
        default_actions: merged_actions,
        lua_code: None,
    })
}

const EVAL_MAX_WIDGET_TEMPLATES: usize = 1;

struct EvalDeckHandle {
    templates: Rc<RefCell<Vec<LuaWidgetTemplateDef>>>,
}

impl UserData for EvalDeckHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method(
            "define_widget",
            |lua, this, (widget_id, second, third): (String, Value, Option<Function>)| {
                if !this.templates.borrow().is_empty() {
                    return Err(mlua::Error::RuntimeError(
                        "Lua source may define at most 1 widget template; expected exactly 1"
                            .to_owned(),
                    ));
                }
                define_widget_into(
                    lua,
                    widget_id,
                    second,
                    third,
                    |f| {
                        let list = this.templates.borrow();
                        f(&list)
                    },
                    |def| {
                        let mut list = this.templates.borrow_mut();
                        if list.len() >= EVAL_MAX_WIDGET_TEMPLATES {
                            return Err(mlua::Error::RuntimeError(
                                "Lua source may define at most 1 widget template; expected exactly 1"
                                    .to_owned(),
                            ));
                        }
                        list.push(def);
                        Ok(())
                    },
                    EVAL_MAX_WIDGET_TEMPLATES,
                )
            },
        );
    }
}

/// Evaluates a single `deck:define_widget(...)` Lua 5.4 template snippet synchronously inside an
/// ephemeral, strictly isolated sandboxed VM with zero OS/FS/network/side-effect capabilities.
///
/// Enforces:
/// - Non-empty UTF-8 text source (`<= 16 KiB`), no embedded NUL bytes, no Lua binary bytecode (`0x1B`).
/// - Per-VM 2 MiB memory limit, 100,000-instruction sticky execution hook (including across `pcall`/
///   `xpcall`/`coroutine`), and 50 ms sync wall-clock cap.
/// - Stripped `io`, `os`, `package`, `debug`, `dofile`, `loadfile`, `load`, `require`, `print`, and
///   `collectgarbage`; exposes ONLY `ui.*` builders and a minimal `deck:define_widget(...)` global.
/// - Requires exactly one `deck:define_widget(...)` definition per evaluation.
pub fn eval_meta_widget_lua(source: &str) -> Result<LuaWidgetTemplateDef, String> {
    if source.trim().is_empty() {
        return Err("Lua source cannot be empty".to_owned());
    }
    if source.len() > MAX_META_WIDGET_EVAL_BYTES {
        return Err(format!(
            "Lua source size ({} bytes) exceeds 16 KiB limit ({MAX_META_WIDGET_EVAL_BYTES} bytes)",
            source.len()
        ));
    }
    reject_binary_chunk(source.as_bytes())?;
    if source.contains('\0') {
        return Err("Lua source cannot contain embedded NUL bytes".to_owned());
    }

    let eval_sandbox = SandboxConfig {
        max_memory_bytes: EVAL_META_WIDGET_MEMORY_BYTES,
        max_sync_duration: EVAL_META_WIDGET_MAX_DURATION,
        hook_instruction_interval: EVAL_META_WIDGET_HOOK_INTERVAL,
        max_sync_instructions: EVAL_META_WIDGET_MAX_INSTRUCTIONS,
        max_total_instructions: EVAL_META_WIDGET_MAX_INSTRUCTIONS,
        max_chunk_bytes: MAX_META_WIDGET_EVAL_BYTES,
        scripts_dir: None,
        log_sink: None,
        ..SandboxConfig::default()
    };

    let vm = create_sandboxed_vm("studio", &eval_sandbox)
        .map_err(|e| format!("failed to construct ephemeral Lua sandbox: {e}"))?;

    // Strip all remaining non-pure globals (including `coroutine` and `table.sort`) so Studio
    // evaluation has zero OS/FS/loader/coroutine/C-sort surface.
    let globals = vm.lua.globals();
    for forbidden in [
        "io",
        "os",
        "package",
        "debug",
        "dofile",
        "loadfile",
        "load",
        "require",
        "print",
        "collectgarbage",
        "coroutine",
    ] {
        globals
            .set(forbidden, Value::Nil)
            .map_err(|e| format!("failed to strip global `{forbidden}`: {e}"))?;
    }
    if let Ok(table_tbl) = globals.get::<Table>("table") {
        table_tbl
            .set("sort", Value::Nil)
            .map_err(|e| format!("failed to strip `table.sort`: {e}"))?;
    }

    let staging_flag = Rc::new(Cell::new(true));
    install_ui_builder_global(&vm.lua, staging_flag)
        .map_err(|e| format!("failed to install `ui` builder global: {e}"))?;

    let templates: Rc<RefCell<Vec<LuaWidgetTemplateDef>>> = Rc::new(RefCell::new(Vec::new()));
    globals
        .set(
            "deck",
            EvalDeckHandle {
                templates: Rc::clone(&templates),
            },
        )
        .map_err(|e| format!("failed to install `deck` global: {e}"))?;

    let compiled_fn = vm
        .lua
        .load(source)
        .set_name("studio")
        .set_mode(ChunkMode::Text)
        .into_function()
        .map_err(|e| clean_eval_lua_error(&e, None))?;

    let eval_budget = Arc::new(BudgetTracker::from_config(&eval_sandbox));
    let exec_res: mlua::Result<Value> = {
        arm_main_thread_hook(
            &vm.lua,
            &vm.active_budget,
            eval_sandbox.hook_instruction_interval,
        );
        let _budget_guard =
            ActiveBudgetGuard::enter(vm.active_budget.clone(), Arc::clone(&eval_budget));
        compiled_fn.call::<Value>(())
    };

    if let Err(err) = exec_res {
        return Err(clean_eval_lua_error(&err, Some(&eval_budget)));
    }

    let mut defs = templates.borrow_mut();
    match defs.len() {
        0 => Err(
            "Lua source must call deck:define_widget(id, opts, builder_fn) to define a widget template"
                .to_owned(),
        ),
        1 => {
            let mut def = defs.remove(0);
            def.lua_code = Some(source.to_owned());
            Ok(def)
        }
        n => Err(format!(
            "Lua source defined {n} widget templates; expected exactly 1"
        )),
    }
}

fn clean_eval_lua_error(err: &mlua::Error, budget: Option<&BudgetTracker>) -> String {
    if let Some(reason) =
        extract_budget_exceeded(err).or_else(|| budget.and_then(BudgetTracker::aborted_reason))
    {
        return format!("execution budget exceeded: {reason}");
    }
    if is_memory_error(err) {
        return "memory limit (2 MiB) exceeded".to_owned();
    }

    let full = err.to_string();
    let primary = full
        .split("\nstack traceback:")
        .next()
        .unwrap_or(&full)
        .trim();
    let stripped = primary
        .strip_prefix("syntax error: ")
        .or_else(|| primary.strip_prefix("runtime error: "))
        .or_else(|| primary.strip_prefix("error in callback: "))
        .unwrap_or(primary)
        .trim();

    let (rewritten, had_line_prefix) = rewrite_lua_chunk_line_prefix(stripped);
    if had_line_prefix {
        return rewritten;
    }

    if let Some(line_no) = extract_lua_line(&full) {
        format!("line {line_no}: {rewritten}")
    } else {
        rewritten
    }
}

fn rewrite_lua_chunk_line_prefix(msg: &str) -> (String, bool) {
    // Lua formats string chunks as `[string "studio"]:12: <message>`.
    if let Some(after_open) = msg.strip_prefix("[string \"")
        && let Some(close_idx) = after_open.find("\"]:")
    {
        let after_close = &after_open[close_idx + 3..];
        if let Some((line_digits, rest)) = after_close.split_once(':')
            && !line_digits.is_empty()
            && line_digits.bytes().all(|b| b.is_ascii_digit())
        {
            return (format!("line {line_digits}: {}", rest.trim_start()), true);
        }
    }
    // Also handle `studio:12: <message>` or `@studio.lua:12: <message>`.
    if let Some(after_name) = msg
        .strip_prefix("studio:")
        .or_else(|| msg.strip_prefix("@studio:"))
        && let Some((line_digits, rest)) = after_name.split_once(':')
        && !line_digits.is_empty()
        && line_digits.bytes().all(|b| b.is_ascii_digit())
    {
        return (format!("line {line_digits}: {}", rest.trim_start()), true);
    }
    (msg.to_owned(), false)
}

struct ScriptContext {
    meta: InteractionMeta,
    guard: VmExecutionGuard,
    bridge: Arc<dyn LuaHostBridge>,
    state_store: Arc<StateStore>,
    http_policy: HttpPolicy,
    patch_limiter: Rc<RefCell<PatchRateLimiter>>,
}

impl UserData for ScriptContext {
    #[allow(clippy::too_many_lines)]
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("host", |_, this, target_opt: Option<String>| {
            if this.guard.staging.get() {
                return Err(mlua::Error::RuntimeError(
                    "ctx:host() is disabled during script initialization".to_owned(),
                ));
            }
            let target_id = match target_opt {
                None => this.meta.active_target_id.clone(),
                Some(ref s) if s.is_empty() || s == "active" => this.meta.active_target_id.clone(),
                Some(explicit) => explicit,
            };
            Ok(HostHandle {
                target_id,
                meta: this.meta.clone(),
                guard: this.guard.clone(),
                bridge: Arc::clone(&this.bridge),
            })
        });

        methods.add_method("ui", |_, this, ()| {
            if this.guard.staging.get() {
                return Err(mlua::Error::RuntimeError(
                    "ctx:ui() is disabled during script initialization".to_owned(),
                ));
            }
            let deck_id = match this.meta.deck_id.as_str() {
                "" | "timer" | "staging" => None,
                other => Some(other.to_owned()),
            };
            Ok(UiHandle {
                deck_id,
                guard: this.guard.clone(),
                bridge: Arc::clone(&this.bridge),
                http_policy: this.http_policy.clone(),
                patch_limiter: Rc::clone(&this.patch_limiter),
            })
        });

        methods.add_method("http", |_, this, ()| {
            if this.guard.staging.get() {
                return Err(mlua::Error::RuntimeError(
                    "ctx:http() is disabled during script initialization".to_owned(),
                ));
            }
            Ok(HttpHandle {
                guard: this.guard.clone(),
                bridge: Arc::clone(&this.bridge),
                policy: this.http_policy.clone(),
            })
        });

        methods.add_method("state", |_, this, ()| {
            Ok(StateHandle {
                guard: this.guard.clone(),
                state_store: Arc::clone(&this.state_store),
            })
        });

        methods.add_method("meta", |lua, this, ()| {
            let tbl = lua.create_table()?;
            tbl.set("deck_id", this.meta.deck_id.as_str())?;
            tbl.set("interaction_id", this.meta.interaction_id.to_string())?;
            tbl.set("scene_revision", this.meta.scene_revision)?;
            tbl.set("active_target_id", this.meta.active_target_id.as_str())?;
            tbl.set("target_session", this.meta.target_session)?;
            if let Some(ref wid) = this.meta.widget_id {
                tbl.set("widget_id", wid.as_str())?;
            }
            if let Some(ref kind) = this.meta.event_kind {
                tbl.set("event_kind", kind.as_str())?;
            }
            Ok(tbl)
        });

        methods.add_async_method("get_media", |lua, this, ()| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ctx:get_media()") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge.get_media().await;
                if let Err(err) = guard.check_side_effect_allowed("ctx:get_media()") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(Some(snap)) => {
                        let tbl = lua.create_table()?;
                        tbl.set("title", snap.title)?;
                        tbl.set("artist", snap.artist)?;
                        tbl.set("album", snap.album)?;
                        tbl.set("is_playing", snap.is_playing)?;
                        if let Some(ref sid) = snap.source_id {
                            tbl.set("source_id", sid.as_str())?;
                        }
                        if let Some(ref sapp) = snap.source_app {
                            tbl.set("source_app", sapp.as_str())?;
                        }
                        tbl.set("source_label", snap.source_label)?;
                        if let Some(ref art_hash) = snap.art_hash16 {
                            tbl.set("art_hash16", art_hash.as_str())?;
                        }
                        if let Some(w) = snap.art_src_w {
                            tbl.set("art_src_w", w)?;
                        }
                        if let Some(h) = snap.art_src_h {
                            tbl.set("art_src_h", h)?;
                        }
                        tbl.set("art_target_dim", snap.art_target_dim)?;
                        Ok((Value::Table(tbl), Value::Nil))
                    }
                    Ok(None) => Ok((Value::Nil, Value::Nil)),
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method(
            "exec",
            |lua,
             this,
             (program, args_opt, opts_opt): (mlua::String, Option<Table>, Option<Table>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let parsed = parse_exec_request(&program, args_opt.as_ref(), opts_opt.as_ref());
                async move {
                    if let Err(err) = guard.check_side_effect_allowed("ctx:exec()") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    let req = match parsed {
                        Ok(r) => r,
                        Err(e) => return lua_err_pair(&lua, e.into_error_obj()),
                    };
                    let timeout_ms = req
                        .timeout_ms
                        .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
                        .clamp(100, MAX_EXEC_TIMEOUT_MS);
                    let fut = bridge.exec_process(req);
                    let Ok(res) = tokio::time::timeout(
                        Duration::from_millis(timeout_ms + 250),
                        fut,
                    )
                    .await
                    else {
                        return lua_err_pair(
                            &lua,
                            LuaHostErr::timeout("ctx:exec() timed out").into_error_obj(),
                        );
                    };
                    if let Err(err) = guard.check_side_effect_allowed("ctx:exec()") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    match res {
                        Ok(resp) => {
                            let tbl = lua.create_table()?;
                            tbl.set("ok", resp.ok)?;
                            if let Some(code) = resp.exit_code {
                                tbl.set("exit_code", code)?;
                            }
                            tbl.set("stdout", resp.stdout)?;
                            tbl.set("stderr", resp.stderr)?;
                            Ok((Value::Table(tbl), Value::Nil))
                        }
                        Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                    }
                }
            },
        );
    }
}

fn parse_exec_request(
    program: &mlua::String,
    args_tbl: Option<&Table>,
    opts_tbl: Option<&Table>,
) -> Result<ExecRequest, LuaHostErr> {
    let prog_str = bounded_lua_string(program, MAX_EXEC_PROGRAM_BYTES, "exec program")?;
    let prog_trimmed = prog_str.trim();
    if prog_trimmed.is_empty() || prog_trimmed.contains('\0') {
        return Err(LuaHostErr::script_error(
            "ctx:exec() program must be a non-empty string without NUL bytes",
        ));
    }

    let mut args = Vec::new();
    if let Some(tbl) = args_tbl {
        let len = tbl.raw_len();
        if len > MAX_EXEC_ARGS {
            return Err(LuaHostErr::script_error(format!(
                "ctx:exec() accepts at most {MAX_EXEC_ARGS} arguments"
            )));
        }
        for i in 1..=len {
            let val: Value = tbl
                .raw_get(i)
                .map_err(|e| LuaHostErr::script_error(e.to_string()))?;
            let Value::String(s) = val else {
                return Err(LuaHostErr::script_error(format!(
                    "ctx:exec() argument #{i} must be a string"
                )));
            };
            let arg_str = bounded_lua_string(&s, MAX_EXEC_ARG_BYTES, "exec arg")?;
            if arg_str.contains('\0') {
                return Err(LuaHostErr::script_error(
                    "ctx:exec() arguments cannot contain NUL bytes",
                ));
            }
            args.push(arg_str);
        }
    }

    let mut timeout_ms = Some(DEFAULT_EXEC_TIMEOUT_MS);
    let mut max_output_bytes = Some(DEFAULT_EXEC_MAX_OUTPUT_BYTES);
    if let Some(opts) = opts_tbl {
        if let Ok(Some(ms)) = opts.get::<Option<i64>>("timeout_ms") {
            let clamped = u64::try_from(ms.max(100))
                .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
                .min(MAX_EXEC_TIMEOUT_MS);
            timeout_ms = Some(clamped);
        }
        if let Ok(Some(cap)) = opts.get::<Option<i64>>("max_output_bytes") {
            let clamped = usize::try_from(cap.max(1024))
                .unwrap_or(DEFAULT_EXEC_MAX_OUTPUT_BYTES)
                .min(MAX_EXEC_MAX_OUTPUT_BYTES);
            max_output_bytes = Some(clamped);
        }
    }

    Ok(ExecRequest {
        program: prog_trimmed.to_owned(),
        args,
        timeout_ms,
        max_output_bytes,
    })
}

struct HostHandle {
    target_id: String,
    meta: InteractionMeta,
    guard: VmExecutionGuard,
    bridge: Arc<dyn LuaHostBridge>,
}

impl HostHandle {
    async fn execute_cmd(
        lua: Lua,
        guard: VmExecutionGuard,
        bridge: Arc<dyn LuaHostBridge>,
        meta: InteractionMeta,
        target_id: String,
        cmd: HostActionCmd,
    ) -> mlua::Result<(Value, Value)> {
        if let Err(err) = guard.check_side_effect_allowed("ctx:host()") {
            return lua_err_pair(&lua, err.into_error_obj());
        }
        if meta.is_expired() {
            return lua_err_pair(
                &lua,
                LuaErrorObj::new(LuaErrorCode::Timeout, "interaction deadline expired"),
            );
        }

        let res = bridge.host_action(&meta, &target_id, cmd).await;

        // Post-await generation check: superseded generation must not observe/propagate results.
        if let Err(err) = guard.check_side_effect_allowed("ctx:host()") {
            return lua_err_pair(&lua, err.into_error_obj());
        }

        match res {
            Ok(serde_json::Value::Null) => Ok((Value::Boolean(true), Value::Nil)),
            Ok(json) => {
                let val = json_to_lua(&lua, &json, 0)?;
                Ok((val, Value::Nil))
            }
            Err(err) => lua_err_pair(&lua, err.into_error_obj()),
        }
    }
}

impl UserData for HostHandle {
    #[allow(clippy::too_many_lines)]
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_async_method(
            "hotkey",
            |lua, this, (spec, mods_opt): (Value, Option<Value>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let meta = this.meta.clone();
                let target_id = this.target_id.clone();
                let parsed = parse_hotkey_args(&spec, mods_opt.as_ref());
                async move {
                    let cmd = match parsed {
                        Ok(c) => c,
                        Err(e) => return lua_err_pair(&lua, e.into_error_obj()),
                    };
                    HostHandle::execute_cmd(lua, guard, bridge, meta, target_id, cmd).await
                }
            },
        );

        methods.add_async_method("type", |lua, this, text: String| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let meta = this.meta.clone();
            let target_id = this.target_id.clone();
            async move {
                HostHandle::execute_cmd(
                    lua,
                    guard,
                    bridge,
                    meta,
                    target_id,
                    HostActionCmd::TypeText { text },
                )
                .await
            }
        });

        methods.add_async_method("launch", |lua, this, app: String| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let meta = this.meta.clone();
            let target_id = this.target_id.clone();
            async move {
                HostHandle::execute_cmd(
                    lua,
                    guard,
                    bridge,
                    meta,
                    target_id,
                    HostActionCmd::Launch { app },
                )
                .await
            }
        });

        methods.add_async_method("media", |lua, this, cmd: String| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let meta = this.meta.clone();
            let target_id = this.target_id.clone();
            async move {
                HostHandle::execute_cmd(
                    lua,
                    guard,
                    bridge,
                    meta,
                    target_id,
                    HostActionCmd::Media { cmd },
                )
                .await
            }
        });

        methods.add_async_method(
            "volume_set",
            |lua, this, (level, target): (f64, Option<String>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let meta = this.meta.clone();
                let target_id = this.target_id.clone();
                async move {
                    if !level.is_finite() || !(0.0..=1.0).contains(&level) {
                        return lua_err_pair(
                            &lua,
                            LuaErrorObj::new(
                                LuaErrorCode::ScriptError,
                                "volume_set level must be a finite number in 0.0..=1.0",
                            ),
                        );
                    }
                    HostHandle::execute_cmd(
                        lua,
                        guard,
                        bridge,
                        meta,
                        target_id,
                        HostActionCmd::VolumeSet { level, target },
                    )
                    .await
                }
            },
        );

        methods.add_async_method("audio_outputs", |lua, this, ()| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let meta = this.meta.clone();
            let target_id = this.target_id.clone();
            async move {
                HostHandle::execute_cmd(
                    lua,
                    guard,
                    bridge,
                    meta,
                    target_id,
                    HostActionCmd::AudioOutputs,
                )
                .await
            }
        });

        methods.add_async_method("stats", |lua, this, ()| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let meta = this.meta.clone();
            let target_id = this.target_id.clone();
            async move {
                HostHandle::execute_cmd(lua, guard, bridge, meta, target_id, HostActionCmd::Stats)
                    .await
            }
        });

        methods.add_async_method(
            "action",
            |lua, this, (action, params_opt): (String, Option<Value>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let meta = this.meta.clone();
                let target_id = this.target_id.clone();
                let params_res = match params_opt {
                    None | Some(Value::Nil) => Ok(serde_json::Value::Null),
                    Some(v) => lua_to_json(&v),
                };
                async move {
                    let params = match params_res {
                        Ok(p) => p,
                        Err(msg) => {
                            return lua_err_pair(
                                &lua,
                                LuaErrorObj::new(LuaErrorCode::ScriptError, msg),
                            );
                        }
                    };
                    HostHandle::execute_cmd(
                        lua,
                        guard,
                        bridge,
                        meta,
                        target_id,
                        HostActionCmd::Custom { action, params },
                    )
                    .await
                }
            },
        );
    }
}

struct UiHandle {
    deck_id: Option<String>,
    guard: VmExecutionGuard,
    bridge: Arc<dyn LuaHostBridge>,
    http_policy: HttpPolicy,
    patch_limiter: Rc<RefCell<PatchRateLimiter>>,
}

impl UserData for UiHandle {
    #[allow(clippy::too_many_lines)]
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_async_method(
            "patch",
            |lua, this, (widget_id, patch_val): (String, Value)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let limiter = Rc::clone(&this.patch_limiter);
                let patch_res = lua_to_json(&patch_val);
                async move {
                    if let Err(err) = guard.check_side_effect_allowed("ctx:ui():patch") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    if widget_id.contains('\0') {
                        return lua_err_pair(
                            &lua,
                            LuaErrorObj::new(
                                LuaErrorCode::ScriptError,
                                "widget_id cannot contain embedded NUL bytes",
                            ),
                        );
                    }
                    if let Some(key) = widget_id.strip_prefix("lua:") {
                        if !crate::ui_builder::DataBinding::is_valid_lua_key(key) {
                            return lua_err_pair(
                                &lua,
                                LuaErrorObj::new(
                                    LuaErrorCode::ScriptError,
                                    format!(
                                        "invalid lua:<key> binding `{widget_id}` (key must be 1..={} ASCII [a-z0-9._:-])",
                                        crate::ui_builder::MAX_LUA_BINDING_KEY_LEN
                                    ),
                                ),
                            );
                        }
                    } else if widget_id.is_empty() || widget_id.len() > MAX_WIDGET_ID_LEN {
                        return lua_err_pair(
                            &lua,
                            LuaErrorObj::new(
                                LuaErrorCode::ScriptError,
                                format!("widget_id length must be 1..={MAX_WIDGET_ID_LEN}"),
                            ),
                        );
                    }
                    let mut patch_json = match validate_ui_object_payload(patch_res, "ui:patch") {
                        Ok(v) => v,
                        Err(err) => return lua_err_pair(&lua, err),
                    };
                    if let Some(obj) = patch_json.as_object_mut() {
                        for field in ["label", "sublabel"] {
                            if obj
                                .get(field)
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|s| s.contains('\0'))
                            {
                                return lua_err_pair(
                                    &lua,
                                    LuaErrorObj::new(
                                        LuaErrorCode::ScriptError,
                                        format!("`{field}` cannot contain embedded NUL bytes"),
                                    ),
                                );
                            }
                        }
                        if let Err(msg) = normalize_patch_icon_field(obj) {
                            return lua_err_pair(
                                &lua,
                                LuaErrorObj::new(LuaErrorCode::ScriptError, msg),
                            );
                        }
                    }
                    if let Err(err) = limiter.borrow_mut().check_and_record() {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }

                    let res = bridge.ui_patch(&widget_id, patch_json).await;
                    if let Err(err) = guard.check_side_effect_allowed("ctx:ui():patch") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    match res {
                        Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                        Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                    }
                }
            },
        );

        methods.add_async_method(
            "toast",
            |lua, this, (message, duration_ms): (String, Option<u32>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let limiter = Rc::clone(&this.patch_limiter);
                async move {
                    if let Err(err) = guard.check_side_effect_allowed("ctx:ui():toast") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    if message.is_empty() || message.len() > MAX_MESSAGE_LEN {
                        return lua_err_pair(
                            &lua,
                            LuaErrorObj::new(
                                LuaErrorCode::ScriptError,
                                format!("ui:toast message length must be 1..={MAX_MESSAGE_LEN}"),
                            ),
                        );
                    }
                    if let Err(err) = limiter.borrow_mut().check_and_record() {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    let res = bridge
                        .ui_toast(&message, duration_ms.unwrap_or(DEFAULT_TOAST_DURATION_MS))
                        .await;
                    if let Err(err) = guard.check_side_effect_allowed("ctx:ui():toast") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    match res {
                        Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                        Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                    }
                }
            },
        );

        methods.add_async_method("switch_tab", |lua, this, tab_id: String| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let limiter = Rc::clone(&this.patch_limiter);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():switch_tab") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                if tab_id.is_empty() || tab_id.len() > MAX_WIDGET_ID_LEN {
                    return lua_err_pair(
                        &lua,
                        LuaErrorObj::new(
                            LuaErrorCode::ScriptError,
                            format!("ui:switch_tab tab_id length must be 1..={MAX_WIDGET_ID_LEN}"),
                        ),
                    );
                }
                if let Err(err) = limiter.borrow_mut().check_and_record() {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge.ui_switch_tab(&tab_id).await;
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():switch_tab") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method("upload_image", |lua, this, opts_tbl: Table| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let policy = this.http_policy.clone();
            let limiter = Rc::clone(&this.patch_limiter);
            let parsed = parse_upload_image_opts(&opts_tbl, &policy);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ui:upload_image()") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let opts = match parsed {
                    Ok(o) => o,
                    Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
                };
                if let Err(err) = limiter.borrow_mut().check_and_record() {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge.upload_image(opts).await;
                if let Err(err) = guard.check_side_effect_allowed("ui:upload_image()") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(info) => {
                        let tbl = lua.create_table()?;
                        tbl.set("hash16", info.hash16)?;
                        tbl.set("width", info.width)?;
                        tbl.set("height", info.height)?;
                        tbl.set("byte_len", info.byte_len)?;
                        Ok((Value::Table(tbl), Value::Nil))
                    }
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method("push_layer", |lua, this, layer_val: Value| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let limiter = Rc::clone(&this.patch_limiter);
            let layer_res = lua_to_json(&layer_val);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():push_layer") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let layer_json = match validate_ui_object_payload(layer_res, "ui:push_layer") {
                    Ok(v) => v,
                    Err(err) => return lua_err_pair(&lua, err),
                };
                if let Err(err) = limiter.borrow_mut().check_and_record() {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge.ui_push_layer(layer_json).await;
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():push_layer") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method("pop_layer", |lua, this, tab_id: Option<String>| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let limiter = Rc::clone(&this.patch_limiter);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():pop_layer") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let tab = tab_id.unwrap_or_else(|| "active".to_owned());
                if tab.is_empty() || tab.len() > MAX_WIDGET_ID_LEN {
                    return lua_err_pair(
                        &lua,
                        LuaErrorObj::new(
                            LuaErrorCode::ScriptError,
                            format!("ui:pop_layer tab_id length must be 1..={MAX_WIDGET_ID_LEN}"),
                        ),
                    );
                }
                if let Err(err) = limiter.borrow_mut().check_and_record() {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge.ui_pop_layer(&tab).await;
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():pop_layer") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method("push_overlay", |lua, this, overlay_val: Value| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let limiter = Rc::clone(&this.patch_limiter);
            let overlay_res = lua_to_json(&overlay_val);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():push_overlay") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let overlay_json = match validate_ui_object_payload(overlay_res, "ui:push_overlay")
                {
                    Ok(v) => v,
                    Err(err) => return lua_err_pair(&lua, err),
                };
                if let Err(err) = limiter.borrow_mut().check_and_record() {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge.ui_push_overlay(overlay_json).await;
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():push_overlay") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method("modal", |lua, this, opts_tbl: Table| {
            let deck_id = this.deck_id.clone();
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let limiter = Rc::clone(&this.patch_limiter);
            let parsed = parse_modal_opts(&opts_tbl);
            async move {
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():modal") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let (overlay, broadcast) = match parsed {
                    Ok(v) => v,
                    Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
                };
                if let Err(err) = limiter.borrow_mut().check_and_record() {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                let res = bridge
                    .show_overlay(deck_id.as_deref(), broadcast, overlay)
                    .await;
                if let Err(err) = guard.check_side_effect_allowed("ctx:ui():modal") {
                    return lua_err_pair(&lua, err.into_error_obj());
                }
                match res {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                }
            }
        });

        methods.add_async_method(
            "dismiss_modal",
            |lua, this, (overlay_id_opt, opts_opt): (Option<mlua::String>, Option<Table>)| {
                let deck_id = this.deck_id.clone();
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let limiter = Rc::clone(&this.patch_limiter);
                let parsed_id = match overlay_id_opt {
                    None => Ok(None),
                    Some(s) => bounded_lua_string(&s, MAX_OVERLAY_ID_LEN, "ui:dismiss_modal id")
                        .map_err(|e| LuaHostErr::script_error(e.message))
                        .and_then(|id| {
                            validate_overlay_id_str(&id, "ui:dismiss_modal overlay_id")
                                .map_err(LuaHostErr::script_error)
                                .map(|()| Some(id))
                        }),
                };
                let parsed_broadcast =
                    parse_opt_bool_field(opts_opt.as_ref(), "broadcast", "ui:dismiss_modal");
                async move {
                    if let Err(err) = guard.check_side_effect_allowed("ctx:ui():dismiss_modal") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    let overlay_id = match parsed_id {
                        Ok(id) => id,
                        Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
                    };
                    let broadcast = match parsed_broadcast {
                        Ok(b) => b,
                        Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
                    };
                    if let Err(err) = limiter.borrow_mut().check_and_record() {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    let res = bridge
                        .dismiss_overlay(deck_id.as_deref(), broadcast, overlay_id)
                        .await;
                    if let Err(err) = guard.check_side_effect_allowed("ctx:ui():dismiss_modal") {
                        return lua_err_pair(&lua, err.into_error_obj());
                    }
                    match res {
                        Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                        Err(err) => lua_err_pair(&lua, err.into_error_obj()),
                    }
                }
            },
        );
    }
}

fn validate_overlay_id_str(id: &str, label: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_OVERLAY_ID_LEN {
        return Err(format!(
            "{label} length must be in 1..={MAX_OVERLAY_ID_LEN}"
        ));
    }
    if id.chars().any(char::is_control) {
        return Err(format!("{label} cannot contain control characters"));
    }
    Ok(())
}

fn parse_modal_opt_text(
    tbl: &Table,
    key: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Option<String>, LuaHostErr> {
    let val = tbl.raw_get::<Value>(key).unwrap_or(Value::Nil);
    match val {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let text = bounded_lua_string(&s, max_bytes, label)
                .map_err(|e| LuaHostErr::script_error(e.message))?;
            if text.contains('\0') {
                return Err(LuaHostErr::script_error(format!(
                    "{label} cannot contain embedded NUL bytes"
                )));
            }
            if text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(text))
            }
        }
        _ => Err(LuaHostErr::script_error(format!(
            "{label} must be a string"
        ))),
    }
}

fn parse_opt_bool_field(tbl: Option<&Table>, key: &str, label: &str) -> Result<bool, LuaHostErr> {
    let Some(t) = tbl else {
        return Ok(false);
    };
    match t.raw_get::<Value>(key).unwrap_or(Value::Nil) {
        Value::Nil => Ok(false),
        Value::Boolean(b) => Ok(b),
        _ => Err(LuaHostErr::script_error(format!(
            "{label} `{key}` must be a boolean"
        ))),
    }
}

fn parse_events_opt(opts: Option<&Table>) -> Result<u8, String> {
    let Some(tbl) = opts else {
        return Ok(DEFAULT_EVENT_MASK);
    };
    let val = tbl.raw_get::<Value>("events").unwrap_or(Value::Nil);
    match val {
        Value::Nil => Ok(DEFAULT_EVENT_MASK),
        Value::Table(arr) => {
            let len = arr.raw_len();
            if len == 0 {
                return Err("deck:on() `events` array cannot be empty".to_owned());
            }
            if len > 8 {
                return Err("deck:on() `events` array accepts at most 8 entries".to_owned());
            }
            let mut mask = 0u8;
            for idx in 1..=len {
                let entry = arr.raw_get::<Value>(idx).unwrap_or(Value::Nil);
                let Value::String(s) = entry else {
                    return Err(format!("deck:on() events[{idx}] must be a string"));
                };
                let name = s
                    .to_str()
                    .map_err(|e| format!("invalid event name in deck:on(): {e}"))?;
                match name.as_ref() {
                    "press" => mask |= EVENT_MASK_PRESS,
                    "short_click" => mask |= EVENT_MASK_SHORT_CLICK,
                    "long_press" => mask |= EVENT_MASK_LONG_PRESS,
                    "slider" | "slider_move" | "slider_end" => mask |= EVENT_MASK_SLIDER,
                    other => {
                        return Err(format!(
                            "unknown event kind `{other}` in deck:on() `events` (expected press, short_click, long_press, or slider)"
                        ));
                    }
                }
            }
            Ok(mask)
        }
        _ => Err("deck:on() `events` option must be an array of strings".to_owned()),
    }
}

fn parse_modal_opts(tbl: &Table) -> Result<(OverlayShow, bool), LuaHostErr> {
    let broadcast = parse_opt_bool_field(Some(tbl), "broadcast", "ui:modal")?;
    let overlay_id = match tbl.raw_get::<Value>("id").unwrap_or(Value::Nil) {
        Value::String(s) => bounded_lua_string(&s, MAX_OVERLAY_ID_LEN, "ui:modal id")
            .map_err(|e| LuaHostErr::script_error(e.message))?,
        Value::Nil => match tbl.raw_get::<Value>("overlay_id").unwrap_or(Value::Nil) {
            Value::String(s) => bounded_lua_string(&s, MAX_OVERLAY_ID_LEN, "ui:modal overlay_id")
                .map_err(|e| LuaHostErr::script_error(e.message))?,
            _ => {
                return Err(LuaHostErr::script_error(
                    "ui:modal requires a non-empty `id` string",
                ));
            }
        },
        _ => {
            return Err(LuaHostErr::script_error("ui:modal `id` must be a string"));
        }
    };
    validate_overlay_id_str(&overlay_id, "ui:modal id").map_err(LuaHostErr::script_error)?;

    let title = parse_modal_opt_text(tbl, "title", MAX_OVERLAY_TITLE_LEN, "ui:modal title")?
        .ok_or_else(|| LuaHostErr::script_error("ui:modal requires a non-empty `title` string"))?;

    let subtitle = parse_modal_opt_text(
        tbl,
        "subtitle",
        MAX_OVERLAY_SUBTITLE_LEN,
        "ui:modal subtitle",
    )?;

    let timeout_ms = match tbl.raw_get::<Value>("timeout_ms").unwrap_or(Value::Nil) {
        Value::Nil => None,
        Value::Integer(n) => {
            let Ok(ms) = u32::try_from(n) else {
                return Err(LuaHostErr::script_error(format!(
                    "ui:modal timeout_ms must be in 0..={MAX_OVERLAY_TIMEOUT_MS}"
                )));
            };
            if ms > MAX_OVERLAY_TIMEOUT_MS {
                return Err(LuaHostErr::script_error(format!(
                    "ui:modal timeout_ms ({ms}) exceeds limit ({MAX_OVERLAY_TIMEOUT_MS})"
                )));
            }
            Some(ms)
        }
        _ => {
            return Err(LuaHostErr::script_error(
                "ui:modal timeout_ms must be an integer",
            ));
        }
    };

    let Value::Table(items_tbl) = tbl.raw_get::<Value>("items").unwrap_or(Value::Nil) else {
        return Err(LuaHostErr::script_error(
            "ui:modal requires an `items` array table",
        ));
    };
    let count = items_tbl.raw_len();
    if count == 0 || count > MAX_OVERLAY_ITEMS {
        return Err(LuaHostErr::script_error(format!(
            "ui:modal items count ({count}) must be in 1..={MAX_OVERLAY_ITEMS}"
        )));
    }

    let mut items = Vec::with_capacity(count);
    for idx in 1..=count {
        let item_val = items_tbl.raw_get::<Value>(idx).unwrap_or(Value::Nil);
        let Value::Table(item_tbl) = item_val else {
            return Err(LuaHostErr::script_error(format!(
                "ui:modal items[{idx}] must be a table"
            )));
        };
        items.push(parse_modal_item(&item_tbl, idx)?);
    }

    Ok((
        OverlayShow {
            overlay_id,
            title,
            subtitle,
            items,
            timeout_ms,
        },
        broadcast,
    ))
}

fn parse_modal_item(item_tbl: &Table, idx: usize) -> Result<OverlayItem, LuaHostErr> {
    let item_id = match item_tbl.raw_get::<Value>("id").unwrap_or(Value::Nil) {
        Value::String(s) => {
            bounded_lua_string(&s, MAX_OVERLAY_ID_LEN, &format!("ui:modal items[{idx}].id"))
                .map_err(|e| LuaHostErr::script_error(e.message))?
        }
        _ => {
            return Err(LuaHostErr::script_error(format!(
                "ui:modal items[{idx}] requires a non-empty `id` string"
            )));
        }
    };
    validate_overlay_id_str(&item_id, &format!("ui:modal items[{idx}].id"))
        .map_err(LuaHostErr::script_error)?;

    let label = parse_modal_opt_text(
        item_tbl,
        "label",
        MAX_OVERLAY_TITLE_LEN,
        &format!("ui:modal items[{idx}].label"),
    )?
    .ok_or_else(|| {
        LuaHostErr::script_error(format!(
            "ui:modal items[{idx}] requires a non-empty `label` string"
        ))
    })?;

    let sublabel = parse_modal_opt_text(
        item_tbl,
        "sublabel",
        MAX_OVERLAY_SUBTITLE_LEN,
        &format!("ui:modal items[{idx}].sublabel"),
    )?;
    let badge = parse_modal_opt_text(
        item_tbl,
        "badge",
        MAX_OVERLAY_BADGE_LEN,
        &format!("ui:modal items[{idx}].badge"),
    )?;

    let accent_val = match item_tbl
        .raw_get::<Value>("accent_rgb")
        .unwrap_or(Value::Nil)
    {
        Value::Nil => item_tbl.raw_get::<Value>("accent").unwrap_or(Value::Nil),
        v => v,
    };
    let accent_rgb = match accent_val {
        Value::Nil => None,
        Value::Integer(n) => {
            let Ok(rgb) = u32::try_from(n) else {
                return Err(LuaHostErr::script_error(format!(
                    "ui:modal items[{idx}].accent must be in 0..=0x00FFFFFF"
                )));
            };
            if rgb > 0x00FF_FFFF {
                return Err(LuaHostErr::script_error(format!(
                    "ui:modal items[{idx}].accent exceeds 0x00FFFFFF"
                )));
            }
            Some(rgb)
        }
        _ => {
            return Err(LuaHostErr::script_error(format!(
                "ui:modal items[{idx}].accent must be an RGB integer"
            )));
        }
    };

    let disabled = match item_tbl.raw_get::<Value>("disabled").unwrap_or(Value::Nil) {
        Value::Nil => None,
        Value::Boolean(b) => Some(b),
        _ => {
            return Err(LuaHostErr::script_error(format!(
                "ui:modal items[{idx}].disabled must be a boolean"
            )));
        }
    };

    Ok(OverlayItem {
        id: item_id,
        label,
        sublabel,
        badge,
        accent_rgb,
        disabled,
    })
}

fn validate_ui_object_payload(
    parsed: Result<serde_json::Value, String>,
    op: &str,
) -> Result<serde_json::Value, LuaErrorObj> {
    let json = match parsed {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return Err(LuaErrorObj::new(
                LuaErrorCode::ScriptError,
                format!("{op} requires a table/object payload"),
            ));
        }
        Err(msg) => {
            return Err(LuaErrorObj::new(LuaErrorCode::ScriptError, msg));
        }
    };
    let encoded_len = serde_json::to_vec(&json)
        .map_err(|e| LuaErrorObj::new(LuaErrorCode::ScriptError, format!("{op}: {e}")))?
        .len();
    if encoded_len > DEFAULT_MAX_UI_PAYLOAD_BYTES {
        return Err(LuaErrorObj::new(
            LuaErrorCode::BudgetExceeded,
            format!(
                "{op} payload ({encoded_len} bytes) exceeds limit ({DEFAULT_MAX_UI_PAYLOAD_BYTES} bytes)"
            ),
        ));
    }
    Ok(json)
}

struct HttpHandle {
    guard: VmExecutionGuard,
    bridge: Arc<dyn LuaHostBridge>,
    policy: HttpPolicy,
}

impl HttpHandle {
    async fn execute_request(
        lua: Lua,
        guard: VmExecutionGuard,
        bridge: Arc<dyn LuaHostBridge>,
        policy: HttpPolicy,
        raw_opts: HttpRequestOpts,
    ) -> mlua::Result<(Value, Value)> {
        if let Err(err) = guard.check_side_effect_allowed("ctx:http()") {
            return lua_err_pair(&lua, err.into_error_obj());
        }
        let validated = match policy.validate_request(raw_opts) {
            Ok(v) => v,
            Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
        };
        let max_resp = validated
            .max_response_bytes
            .unwrap_or(policy.max_response_bytes);

        let res = bridge.http_request(validated).await;

        if let Err(err) = guard.check_side_effect_allowed("ctx:http()") {
            return lua_err_pair(&lua, err.into_error_obj());
        }

        let resp = match res {
            Ok(r) => match policy.validate_response(r, max_resp) {
                Ok(ok_r) => ok_r,
                Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
            },
            Err(err) => return lua_err_pair(&lua, err.into_error_obj()),
        };

        let tbl = lua.create_table()?;
        tbl.set("status", resp.status)?;
        tbl.set("body", resp.body)?;
        let hdrs = lua.create_table()?;
        for (k, v) in resp.headers {
            hdrs.set(k, v)?;
        }
        tbl.set("headers", hdrs)?;
        Ok((Value::Table(tbl), Value::Nil))
    }
}

impl UserData for HttpHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_async_method("request", |lua, this, opts_tbl: Table| {
            let guard = this.guard.clone();
            let bridge = Arc::clone(&this.bridge);
            let policy = this.policy.clone();
            let parsed = parse_http_opts(&opts_tbl, &policy, None, None, None);
            async move {
                let opts = match parsed {
                    Ok(o) => o,
                    Err(e) => return lua_err_pair(&lua, e.into_error_obj()),
                };
                HttpHandle::execute_request(lua, guard, bridge, policy, opts).await
            }
        });

        methods.add_async_method(
            "get",
            |lua, this, (url, opts_opt): (mlua::String, Option<Table>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let policy = this.policy.clone();
                let parsed = (|| -> Result<HttpRequestOpts, LuaHostErr> {
                    let url_str = bounded_lua_string(&url, MAX_HTTP_URL_BYTES, "HTTP URL")?;
                    match opts_opt {
                        Some(ref t) => {
                            parse_http_opts(t, &policy, Some("GET"), Some(url_str), None)
                        }
                        None => Ok(HttpRequestOpts {
                            method: "GET".to_owned(),
                            url: url_str,
                            headers: std::collections::BTreeMap::new(),
                            body: None,
                            timeout_ms: None,
                            max_response_bytes: None,
                            follow_redirects: false,
                        }),
                    }
                })();
                async move {
                    let opts = match parsed {
                        Ok(o) => o,
                        Err(e) => return lua_err_pair(&lua, e.into_error_obj()),
                    };
                    HttpHandle::execute_request(lua, guard, bridge, policy, opts).await
                }
            },
        );

        methods.add_async_method(
            "post",
            |lua,
             this,
             (url, body_opt, opts_opt): (mlua::String, Option<mlua::String>, Option<Table>)| {
                let guard = this.guard.clone();
                let bridge = Arc::clone(&this.bridge);
                let policy = this.policy.clone();
                let parsed = (|| -> Result<HttpRequestOpts, LuaHostErr> {
                    let url_str = bounded_lua_string(&url, MAX_HTTP_URL_BYTES, "HTTP URL")?;
                    let body = match body_opt {
                        Some(ref b) => Some(bounded_lua_string(
                            b,
                            policy.max_request_bytes,
                            "HTTP request body",
                        )?),
                        None => None,
                    };
                    match opts_opt {
                        Some(ref t) => {
                            parse_http_opts(t, &policy, Some("POST"), Some(url_str), body)
                        }
                        None => Ok(HttpRequestOpts {
                            method: "POST".to_owned(),
                            url: url_str,
                            headers: std::collections::BTreeMap::new(),
                            body,
                            timeout_ms: None,
                            max_response_bytes: None,
                            follow_redirects: false,
                        }),
                    }
                })();
                async move {
                    let opts = match parsed {
                        Ok(o) => o,
                        Err(e) => return lua_err_pair(&lua, e.into_error_obj()),
                    };
                    HttpHandle::execute_request(lua, guard, bridge, policy, opts).await
                }
            },
        );
    }
}

struct StateHandle {
    guard: VmExecutionGuard,
    state_store: Arc<StateStore>,
}

impl UserData for StateHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("get", |lua, this, key: String| {
            match this.state_store.get(&this.guard.script_id, &key) {
                Some((_, val)) => Ok((json_to_lua(lua, &val, 0)?, Value::Nil)),
                None => Ok((Value::Nil, Value::Nil)),
            }
        });

        methods.add_method("set", |lua, this, (key, val): (String, Value)| {
            if let Err(err) = this.guard.check_side_effect_allowed("state:set") {
                return lua_err_pair(lua, err.into_error_obj());
            }
            let json = match lua_to_json(&val) {
                Ok(j) => j,
                Err(msg) => {
                    return lua_err_pair(lua, LuaErrorObj::new(LuaErrorCode::ScriptError, msg));
                }
            };
            match this.state_store.set(&this.guard.script_id, &key, json) {
                Ok(ver) => Ok((
                    Value::Integer(i64::try_from(ver).unwrap_or(i64::MAX)),
                    Value::Nil,
                )),
                Err(err) => lua_err_pair(lua, err.into_error_obj()),
            }
        });

        methods.add_method("delete", |lua, this, key: String| {
            if let Err(err) = this.guard.check_side_effect_allowed("state:delete") {
                return lua_err_pair(lua, err.into_error_obj());
            }
            let existed = this
                .state_store
                .delete(&this.guard.script_id, &key)
                .is_some();
            Ok((Value::Boolean(existed), Value::Nil))
        });

        methods.add_method("keys", |lua, this, ()| {
            let keys = this.state_store.keys(&this.guard.script_id);
            let tbl = lua.create_table()?;
            for (idx, k) in keys.into_iter().enumerate() {
                tbl.set(idx + 1, k)?;
            }
            Ok((Value::Table(tbl), Value::Nil))
        });

        methods.add_method("version", |_, this, ()| {
            let ver = this.state_store.version(&this.guard.script_id);
            Ok(i64::try_from(ver).unwrap_or(i64::MAX))
        });
    }
}

// ============================================================================
// Argument Parsing & Safe Lua <-> JSON Marshaling
// ============================================================================

#[allow(clippy::needless_pass_by_value)]
fn lua_err_pair(lua: &Lua, err: LuaErrorObj) -> mlua::Result<(Value, Value)> {
    let tbl = err.to_lua_table(lua)?;
    Ok((Value::Nil, Value::Table(tbl)))
}

fn raw_get_u64(tbl: &Table, key: &str) -> Option<u64> {
    match tbl.raw_get::<Value>(key).ok()? {
        Value::Integer(i) => u64::try_from(i).ok(),
        _ => None,
    }
}

fn raw_get_usize(tbl: &Table, key: &str) -> Option<usize> {
    match tbl.raw_get::<Value>(key).ok()? {
        Value::Integer(i) => usize::try_from(i).ok(),
        _ => None,
    }
}

fn raw_get_bool(tbl: &Table, key: &str) -> Option<bool> {
    match tbl.raw_get::<Value>(key).ok()? {
        Value::Boolean(b) => Some(b),
        _ => None,
    }
}

fn parse_concurrency_opt(
    opts: Option<&Table>,
    default_policy: ConcurrencyPolicy,
) -> Result<ConcurrencyPolicy, String> {
    let Some(tbl) = opts else {
        return Ok(default_policy);
    };
    let val: Value = tbl.raw_get("concurrency").unwrap_or(Value::Nil);
    match val {
        Value::Nil => Ok(default_policy),
        Value::String(s) => {
            let name = s
                .to_str()
                .map_err(|e| format!("invalid concurrency option: {e}"))?;
            match name.as_ref() {
                "drop_if_running" => Ok(ConcurrencyPolicy::DropIfRunning),
                "replace_pending" => Ok(ConcurrencyPolicy::ReplacePending),
                "queue_one" => Ok(ConcurrencyPolicy::QueueOne),
                other => Err(format!("unknown concurrency policy `{other}`")),
            }
        }
        Value::Table(sub) => {
            if let Some(n) = raw_get_usize(&sub, "bounded") {
                if n == 0 || n > MAX_HANDLER_CONCURRENCY {
                    return Err(format!(
                        "bounded concurrency must be in 1..={MAX_HANDLER_CONCURRENCY}"
                    ));
                }
                Ok(ConcurrencyPolicy::Bounded(n))
            } else {
                Err("concurrency table must be `{ bounded = N }`".to_owned())
            }
        }
        _ => Err("concurrency option must be a string or `{ bounded = N }`".to_owned()),
    }
}

fn bounded_lua_string(
    s: &mlua::String,
    max_bytes: usize,
    label: &str,
) -> Result<String, LuaHostErr> {
    let bytes = s.as_bytes();
    if bytes.len() > max_bytes {
        return Err(LuaHostErr::budget_exceeded(format!(
            "{label} ({} bytes) exceeds limit ({max_bytes} bytes)",
            bytes.len()
        )));
    }
    let st = std::str::from_utf8(&bytes)
        .map_err(|e| LuaHostErr::script_error(format!("{label} is not valid UTF-8: {e}")))?;
    Ok(st.to_owned())
}

fn raw_get_bounded_string(
    tbl: &Table,
    key: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Option<String>, LuaHostErr> {
    let val = tbl.raw_get::<Value>(key).unwrap_or(Value::Nil);
    match val {
        Value::String(s) => bounded_lua_string(&s, max_bytes, label).map(Some),
        _ => Ok(None),
    }
}

fn parse_bounded_mods_table(
    mods_tbl: &Table,
    remaining_bytes: &mut usize,
) -> Result<Vec<String>, LuaHostErr> {
    let raw_len = mods_tbl.raw_len();
    if raw_len > MAX_HOTKEY_MODS {
        return Err(LuaHostErr::budget_exceeded(format!(
            "hotkey modifier count ({raw_len}) exceeds limit ({MAX_HOTKEY_MODS})"
        )));
    }
    let mut mods = Vec::with_capacity(raw_len);
    for idx in 1..=raw_len {
        let val = mods_tbl.raw_get::<Value>(idx).unwrap_or(Value::Nil);
        let Value::String(ms) = val else {
            return Err(LuaHostErr::script_error("hotkey modifiers must be strings"));
        };
        let bytes = ms.as_bytes();
        if bytes.len() > *remaining_bytes {
            return Err(LuaHostErr::budget_exceeded(format!(
                "hotkey total byte size exceeds limit ({MAX_HOTKEY_TOTAL_BYTES} bytes)"
            )));
        }
        let m = std::str::from_utf8(&bytes)
            .map_err(|e| LuaHostErr::script_error(format!("invalid modifier string: {e}")))?;
        *remaining_bytes -= bytes.len();
        mods.push(m.to_owned());
    }
    Ok(mods)
}

fn parse_hotkey_args(spec: &Value, mods_opt: Option<&Value>) -> Result<HostActionCmd, LuaHostErr> {
    match spec {
        Value::String(s) => {
            let mut remaining = MAX_HOTKEY_TOTAL_BYTES;
            let raw_bytes = s.as_bytes();
            if raw_bytes.len() > remaining {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "hotkey string ({} bytes) exceeds limit ({MAX_HOTKEY_TOTAL_BYTES} bytes)",
                    raw_bytes.len()
                )));
            }
            let raw = std::str::from_utf8(&raw_bytes)
                .map_err(|e| LuaHostErr::script_error(format!("invalid hotkey string: {e}")))?;
            remaining -= raw_bytes.len();

            if let Some(mods_val) = mods_opt
                && !mods_val.is_nil()
            {
                let Value::Table(mods_tbl) = mods_val else {
                    return Err(LuaHostErr::script_error(
                        "hotkey modifiers argument must be a table of strings",
                    ));
                };
                if raw.trim().is_empty() {
                    return Err(LuaHostErr::script_error("hotkey key cannot be empty"));
                }
                let mods = parse_bounded_mods_table(mods_tbl, &mut remaining)?;
                return Ok(HostActionCmd::Hotkey {
                    key: raw.trim().to_owned(),
                    mods,
                });
            }

            // Parse shorthand like `"ctrl+shift+m"`.
            let parts: Vec<String> = raw
                .split('+')
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect();
            let Some((key, mods)) = parts.split_last() else {
                return Err(LuaHostErr::script_error("hotkey string cannot be empty"));
            };
            if mods.len() > MAX_HOTKEY_MODS {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "hotkey modifier count ({}) exceeds limit ({MAX_HOTKEY_MODS})",
                    mods.len()
                )));
            }
            Ok(HostActionCmd::Hotkey {
                key: key.clone(),
                mods: mods.to_vec(),
            })
        }
        Value::Table(tbl) => {
            let key = raw_get_bounded_string(tbl, "key", MAX_HOTKEY_TOTAL_BYTES, "hotkey key")?
                .ok_or_else(|| LuaHostErr::script_error("hotkey table missing `key` string"))?;
            if key.trim().is_empty() {
                return Err(LuaHostErr::script_error("hotkey key cannot be empty"));
            }
            let mut remaining = MAX_HOTKEY_TOTAL_BYTES.saturating_sub(key.len());
            let mods = match tbl.raw_get::<Value>("mods").unwrap_or(Value::Nil) {
                Value::Nil => Vec::new(),
                Value::Table(mods_tbl) => parse_bounded_mods_table(&mods_tbl, &mut remaining)?,
                _ => {
                    return Err(LuaHostErr::script_error(
                        "hotkey `mods` field must be a table of strings",
                    ));
                }
            };
            Ok(HostActionCmd::Hotkey { key, mods })
        }
        _ => Err(LuaHostErr::script_error(
            "hotkey expects a string (`\"ctrl+shift+m\"`) or `{ key = ..., mods = ... }` table",
        )),
    }
}

fn parse_upload_dim(tbl: &Table, key: &str) -> Result<u16, LuaHostErr> {
    match tbl.raw_get::<Value>(key).unwrap_or(Value::Nil) {
        Value::Nil => Ok(DEFAULT_UPLOAD_IMAGE_DIM),
        Value::Integer(i) => {
            let clamped = i.clamp(1, i64::from(MAX_UPLOAD_IMAGE_DIM));
            Ok(clamped as u16)
        }
        _ => Err(LuaHostErr::script_error(format!(
            "upload_image `{key}` must be an integer"
        ))),
    }
}

fn parse_upload_source(tbl: &Table) -> Result<(Option<String>, Option<Vec<u8>>), LuaHostErr> {
    let url = match tbl.raw_get::<Value>("url").unwrap_or(Value::Nil) {
        Value::Nil => None,
        Value::String(s) => Some(bounded_lua_string(&s, MAX_HTTP_URL_BYTES, "image URL")?),
        _ => {
            return Err(LuaHostErr::script_error(
                "upload_image `url` must be a string",
            ));
        }
    };
    let bytes = match tbl.raw_get::<Value>("bytes").unwrap_or(Value::Nil) {
        Value::Nil => None,
        Value::String(s) => {
            let raw = s.as_bytes();
            if raw.is_empty() {
                return Err(LuaHostErr::script_error(
                    "upload_image `bytes` cannot be empty",
                ));
            }
            if raw.len() > MAX_UPLOAD_IMAGE_BYTES {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "upload_image `bytes` ({} bytes) exceeds limit ({MAX_UPLOAD_IMAGE_BYTES} bytes)",
                    raw.len()
                )));
            }
            Some(raw.to_vec())
        }
        _ => {
            return Err(LuaHostErr::script_error(
                "upload_image `bytes` must be a raw string",
            ));
        }
    };
    match (&url, &bytes) {
        (Some(_), Some(_)) => Err(LuaHostErr::script_error(
            "upload_image accepts either `url` or `bytes`, not both",
        )),
        (None, None) => Err(LuaHostErr::script_error(
            "upload_image requires either `url` or `bytes`",
        )),
        _ => Ok((url, bytes)),
    }
}

fn parse_upload_image_opts(
    tbl: &Table,
    policy: &HttpPolicy,
) -> Result<UploadImageOpts, LuaHostErr> {
    let (url, bytes) = parse_upload_source(tbl)?;
    let width = parse_upload_dim(tbl, "width")?;
    let height = parse_upload_dim(tbl, "height")?;

    let fit = match raw_get_bounded_string(tbl, "fit", 16, "upload_image `fit`")? {
        None => "contain".to_owned(),
        Some(raw) => {
            let lower = raw.trim().to_ascii_lowercase();
            match lower.as_str() {
                "cover" | "contain" | "stretch" => lower,
                _ => {
                    return Err(LuaHostErr::script_error(format!(
                        "unsupported upload_image `fit` `{raw}` (expected cover, contain, or stretch)"
                    )));
                }
            }
        }
    };

    let format = match raw_get_bounded_string(tbl, "format", 16, "upload_image `format`")? {
        None => "rgb565".to_owned(),
        Some(raw) => {
            let lower = raw.trim().to_ascii_lowercase();
            match lower.as_str() {
                "rgb565" | "rgb565a8" => lower,
                _ => {
                    return Err(LuaHostErr::script_error(format!(
                        "unsupported upload_image `format` `{raw}` (expected rgb565 or rgb565a8)"
                    )));
                }
            }
        }
    };

    let raw_timeout_ms = raw_get_u64(tbl, "timeout_ms");
    let (validated_url, timeout_ms) = if let Some(raw_url) = url {
        let req = policy.validate_request(HttpRequestOpts {
            method: "GET".to_owned(),
            url: raw_url,
            headers: std::collections::BTreeMap::new(),
            body: None,
            timeout_ms: raw_timeout_ms,
            max_response_bytes: None,
            follow_redirects: false,
        })?;
        (Some(req.url), req.timeout_ms)
    } else {
        (None, raw_timeout_ms)
    };

    Ok(UploadImageOpts {
        url: validated_url,
        bytes,
        width: Some(width),
        height: Some(height),
        fit: Some(fit),
        format: Some(format),
        timeout_ms,
    })
}

fn parse_http_opts(
    tbl: &Table,
    policy: &HttpPolicy,
    default_method: Option<&str>,
    default_url: Option<String>,
    default_body: Option<String>,
) -> Result<HttpRequestOpts, LuaHostErr> {
    let method = raw_get_bounded_string(tbl, "method", 16, "HTTP method")?
        .or_else(|| default_method.map(ToOwned::to_owned))
        .unwrap_or_else(|| "GET".to_owned());

    let url = raw_get_bounded_string(tbl, "url", MAX_HTTP_URL_BYTES, "HTTP URL")?
        .or(default_url)
        .ok_or_else(|| LuaHostErr::script_error("http request requires `url`"))?;

    let body = raw_get_bounded_string(tbl, "body", policy.max_request_bytes, "HTTP request body")?
        .or(default_body);
    let timeout_ms = raw_get_u64(tbl, "timeout_ms");
    let max_response_bytes = raw_get_usize(tbl, "max_response_bytes");
    let follow_redirects = raw_get_bool(tbl, "follow_redirects").unwrap_or(false);

    // Bound header count AND cumulative raw Lua string byte size BEFORE allocating Rust strings.
    let mut headers = std::collections::BTreeMap::new();
    let mut total_header_bytes: usize = 0;
    if let Ok(Value::Table(hdr_tbl)) = tbl.raw_get::<Value>("headers") {
        for pair in hdr_tbl.pairs::<Value, Value>() {
            if headers.len() >= policy.max_headers {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "HTTP request exceeded maximum header count ({})",
                    policy.max_headers
                )));
            }
            let (k_val, v_val) = pair
                .map_err(|e| LuaHostErr::script_error(format!("invalid HTTP header entry: {e}")))?;
            let (Value::String(ks), Value::String(vs)) = (k_val, v_val) else {
                return Err(LuaHostErr::script_error(
                    "HTTP header keys and values must be strings",
                ));
            };
            let k_bytes = ks.as_bytes();
            let v_bytes = vs.as_bytes();
            if k_bytes.len() > policy.max_header_key_bytes {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "HTTP header name ({} bytes) exceeds limit ({} bytes)",
                    k_bytes.len(),
                    policy.max_header_key_bytes
                )));
            }
            if v_bytes.len() > policy.max_header_value_bytes {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "HTTP header value ({} bytes) exceeds limit ({} bytes)",
                    v_bytes.len(),
                    policy.max_header_value_bytes
                )));
            }
            total_header_bytes = total_header_bytes
                .saturating_add(k_bytes.len())
                .saturating_add(v_bytes.len());
            if total_header_bytes > policy.max_headers_total_bytes {
                return Err(LuaHostErr::budget_exceeded(format!(
                    "HTTP request cumulative header size exceeds limit ({} bytes)",
                    policy.max_headers_total_bytes
                )));
            }
            let k = std::str::from_utf8(&k_bytes)
                .map_err(|e| LuaHostErr::script_error(format!("invalid HTTP header key: {e}")))?
                .to_owned();
            let v = std::str::from_utf8(&v_bytes)
                .map_err(|e| LuaHostErr::script_error(format!("invalid HTTP header value: {e}")))?
                .to_owned();
            headers.insert(k, v);
        }
    }

    Ok(HttpRequestOpts {
        method,
        url,
        headers,
        body,
        timeout_ms,
        max_response_bytes,
        follow_redirects,
    })
}

/// Converts a [`serde_json::Value`] into a native [`mlua::Value`] (with `Null` -> `Value::Nil`),
/// enforcing [`MAX_JSON_DEPTH`] to prevent stack overflow on deeply nested JSON payloads.
pub(crate) fn json_to_lua(lua: &Lua, val: &serde_json::Value, depth: usize) -> mlua::Result<Value> {
    if depth > MAX_JSON_DEPTH {
        return Err(mlua::Error::RuntimeError(format!(
            "JSON nesting depth exceeds limit ({MAX_JSON_DEPTH})"
        )));
    }
    match val {
        serde_json::Value::Null => Ok(Value::Nil),
        serde_json::Value::Bool(b) => Ok(Value::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Integer(i))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(Value::Integer(i))
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    Ok(Value::Number(u as f64))
                }
            } else if let Some(f) = n.as_f64() {
                Ok(Value::Number(f))
            } else {
                Ok(Value::Nil)
            }
        }
        serde_json::Value::String(s) => Ok(Value::String(lua.create_string(s)?)),
        serde_json::Value::Array(items) => {
            let tbl = lua.create_table_with_capacity(items.len(), 0)?;
            for (idx, item) in items.iter().enumerate() {
                tbl.raw_set(idx + 1, json_to_lua(lua, item, depth + 1)?)?;
            }
            Ok(Value::Table(tbl))
        }
        serde_json::Value::Object(map) => {
            let tbl = lua.create_table_with_capacity(0, map.len())?;
            for (k, v) in map {
                tbl.raw_set(k.as_str(), json_to_lua(lua, v, depth + 1)?)?;
            }
            Ok(Value::Table(tbl))
        }
    }
}

/// Node and byte budget preventing exponential shared-reference DAG OOM during `lua_to_json`.
struct JsonBudget {
    remaining_nodes: usize,
    remaining_bytes: usize,
}

impl JsonBudget {
    const fn new() -> Self {
        Self {
            remaining_nodes: MAX_JSON_NODES,
            remaining_bytes: MAX_JSON_BYTES,
        }
    }

    fn charge_node(&mut self) -> Result<(), String> {
        if self.remaining_nodes == 0 {
            return Err(format!(
                "Lua-to-JSON node budget exceeded ({MAX_JSON_NODES} nodes; shared DAG or oversized table rejected)"
            ));
        }
        self.remaining_nodes -= 1;
        Ok(())
    }

    fn charge_bytes(&mut self, len: usize) -> Result<(), String> {
        if len > self.remaining_bytes {
            return Err(format!(
                "Lua-to-JSON byte budget exceeded ({MAX_JSON_BYTES} bytes)"
            ));
        }
        self.remaining_bytes -= len;
        Ok(())
    }
}

/// Safely converts a [`mlua::Value`] into a [`serde_json::Value`] with recursion depth, total node,
/// and cumulative byte budgets (defeating both cyclic tables and exponential shared-reference DAGs).
pub(crate) fn lua_to_json(val: &Value) -> Result<serde_json::Value, String> {
    let mut budget = JsonBudget::new();
    lua_to_json_inner(val, 0, &mut budget)
}

fn lua_to_json_inner(
    val: &Value,
    depth: usize,
    budget: &mut JsonBudget,
) -> Result<serde_json::Value, String> {
    if depth > MAX_JSON_DEPTH {
        return Err(format!(
            "value nesting depth exceeds limit ({MAX_JSON_DEPTH}); cyclic tables are not permitted"
        ));
    }
    budget.charge_node()?;
    match val {
        Value::Nil => Ok(serde_json::Value::Null),
        Value::Boolean(b) => Ok(serde_json::Value::Bool(*b)),
        Value::Integer(i) => Ok(serde_json::Value::Number((*i).into())),
        Value::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .ok_or_else(|| "non-finite float (NaN/Inf) cannot be serialized to JSON".to_owned()),
        Value::String(s) => {
            let st = s
                .to_str()
                .map_err(|e| format!("non-UTF-8 string cannot be serialized to JSON: {e}"))?;
            budget.charge_bytes(st.len())?;
            Ok(serde_json::Value::String(st.to_owned()))
        }
        Value::Table(tbl) => table_to_json(tbl, depth + 1, budget),
        other => Err(format!(
            "unsupported Lua value type `{}` for JSON serialization",
            other.type_name()
        )),
    }
}

fn table_to_json(
    tbl: &Table,
    next_depth: usize,
    budget: &mut JsonBudget,
) -> Result<serde_json::Value, String> {
    let mut is_array = true;
    let mut max_idx: usize = 0;
    let mut count: usize = 0;
    let mut entries: Vec<(Value, Value)> = Vec::new();

    for pair in tbl.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|e| format!("failed to iterate Lua table: {e}"))?;
        count += 1;
        if count > budget.remaining_nodes {
            return Err(format!(
                "Lua-to-JSON node budget exceeded ({MAX_JSON_NODES} nodes; oversized table rejected)"
            ));
        }
        match &k {
            Value::Integer(i) if *i >= 1 => {
                if let Ok(u) = usize::try_from(*i) {
                    max_idx = max_idx.max(u);
                } else {
                    is_array = false;
                }
            }
            _ => {
                is_array = false;
            }
        }
        entries.push((k, v));
    }

    if count == 0 {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }

    if is_array && max_idx == count {
        let mut arr = vec![serde_json::Value::Null; count];
        for (k, v) in entries {
            if let Value::Integer(i) = k {
                let idx = usize::try_from(i - 1).map_err(|_| "invalid array index".to_owned())?;
                arr[idx] = lua_to_json_inner(&v, next_depth, budget)?;
            }
        }
        return Ok(serde_json::Value::Array(arr));
    }

    let mut obj = serde_json::Map::with_capacity(entries.len());
    for (k, v) in entries {
        let key_str = match k {
            Value::String(s) => s
                .to_str()
                .map(|st| st.to_owned())
                .map_err(|e| format!("non-UTF-8 table key: {e}"))?,
            Value::Integer(i) => i.to_string(),
            Value::Number(n) if n.is_finite() => n.to_string(),
            other => {
                return Err(format!(
                    "unsupported table key type `{}` for JSON object",
                    other.type_name()
                ));
            }
        };
        budget.charge_bytes(key_str.len())?;
        obj.insert(key_str, lua_to_json_inner(&v, next_depth, budget)?);
    }
    Ok(serde_json::Value::Object(obj))
}
