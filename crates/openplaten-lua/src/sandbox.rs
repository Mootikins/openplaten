//! Allowlist Lua 5.4 sandbox, sticky budget enforcement, text-only `load`, and canonicalized `require`.
//!
//! Matches `docs/ARCHITECTURE.md` §6.2.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlua::{
    ChunkMode, Function, HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Thread, Value,
    VmState,
};

use crate::error::{BudgetExceededMarker, extract_budget_exceeded, is_memory_error};

/// Default per-VM Lua memory limit (16 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 16 * 1024 * 1024;
/// Default synchronous CPU wall-clock budget per resume slice (30 ms).
pub const DEFAULT_MAX_SYNC_DURATION: Duration = Duration::from_millis(30);
/// Default Lua VM instruction hook interval.
pub const DEFAULT_HOOK_INSTRUCTION_INTERVAL: u32 = 10_000;
/// Default maximum Lua instructions per synchronous resume slice.
pub const DEFAULT_MAX_SYNC_INSTRUCTIONS: u64 = 500_000;
/// Default maximum cumulative Lua instructions across a single handler invocation.
pub const DEFAULT_MAX_TOTAL_INSTRUCTIONS: u64 = 5_000_000;
/// Default maximum output/subject byte length for bounded `string.*` operations (64 KiB).
pub const DEFAULT_MAX_STRING_LEN: usize = 64 * 1024;
/// Default maximum Lua pattern byte length for `string.find`/`match`/`gmatch`/`gsub`.
pub const DEFAULT_MAX_PATTERN_LEN: usize = 128;
/// Maximum subject byte length for non-plain Lua pattern matching (mitigates C `ReDoS`).
pub const MAX_PATTERN_SUBJECT_LEN: usize = 1_024;
/// Maximum unbounded repetition quantifiers (`*`, `+`, `-`) permitted in a single Lua pattern.
pub const MAX_PATTERN_UNBOUNDED_QUANTIFIERS: usize = 1;
/// Maximum optional quantifiers (`?`) permitted in a single Lua pattern.
pub const MAX_PATTERN_OPTIONAL_QUANTIFIERS: usize = 2;
/// Instruction cost charged on each protected call boundary (`pcall`/`xpcall`/`coroutine.resume`)
/// so repeated short `pcall`s cannot evade budget enforcement by resetting the VM hook counter.
const PROTECTED_CALL_INSTRUCTION_COST: u64 = 100;
/// Maximum element span permitted in `table.move`, `table.insert`, `table.remove`, and `table.concat`.
pub const MAX_TABLE_OP_SPAN: usize = 65_536;
/// Default maximum source byte size accepted by `load()` and `require()` (256 KiB).
pub const DEFAULT_MAX_CHUNK_BYTES: usize = 256 * 1024;
/// Maximum byte length of a single `print(...)` log line.
const MAX_PRINT_LINE_BYTES: usize = 4096;
/// Maximum `os.date()` format string byte length.
const MAX_OS_DATE_FORMAT_BYTES: usize = 256;

/// Lua 5.4 binary bytecode signature prefix (`\x1bLua`).
pub const LUA_BYTECODE_PREFIX: u8 = 0x1B;

/// Optional sink for script `print(...)` output (in addition to `tracing`).
pub type LogSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Security and resource limits for a sandboxed per-script Lua 5.4 VM.
#[derive(Clone)]
pub struct SandboxConfig {
    /// Per-VM memory limit passed to `lua.set_memory_limit` (default: 16 MiB).
    pub max_memory_bytes: usize,
    /// Maximum synchronous wall-clock time allowed per poll/resume slice (default: 30 ms).
    pub max_sync_duration: Duration,
    /// Instruction hook cadence (default: every 10,000 VM instructions).
    pub hook_instruction_interval: u32,
    /// Maximum Lua VM instructions allowed per synchronous resume slice.
    pub max_sync_instructions: u64,
    /// Maximum cumulative Lua VM instructions allowed across one handler invocation.
    pub max_total_instructions: u64,
    /// Maximum byte length for bounded `string.*` operations.
    pub max_string_len: usize,
    /// Maximum Lua pattern byte length for `string.find`/`match`/`gmatch`/`gsub`.
    pub max_pattern_len: usize,
    /// Maximum chunk byte length for `load()` and `require()`.
    pub max_chunk_bytes: usize,
    /// Optional scripts root directory; `require()` is strictly confined to
    /// `<scripts_dir>/components/` (`components.*`) and `<scripts_dir>/lib/` (`lib.*` or bare names).
    pub scripts_dir: Option<PathBuf>,
    /// Optional callback invoked on Lua `print(...)`.
    pub log_sink: Option<LogSink>,
}

impl std::fmt::Debug for SandboxConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxConfig")
            .field("max_memory_bytes", &self.max_memory_bytes)
            .field("max_sync_duration", &self.max_sync_duration)
            .field("hook_instruction_interval", &self.hook_instruction_interval)
            .field("max_sync_instructions", &self.max_sync_instructions)
            .field("max_total_instructions", &self.max_total_instructions)
            .field("max_string_len", &self.max_string_len)
            .field("max_pattern_len", &self.max_pattern_len)
            .field("max_chunk_bytes", &self.max_chunk_bytes)
            .field("scripts_dir", &self.scripts_dir)
            .field("log_sink", &self.log_sink.is_some())
            .finish()
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_sync_duration: DEFAULT_MAX_SYNC_DURATION,
            hook_instruction_interval: DEFAULT_HOOK_INSTRUCTION_INTERVAL,
            max_sync_instructions: DEFAULT_MAX_SYNC_INSTRUCTIONS,
            max_total_instructions: DEFAULT_MAX_TOTAL_INSTRUCTIONS,
            max_string_len: DEFAULT_MAX_STRING_LEN,
            max_pattern_len: DEFAULT_MAX_PATTERN_LEN,
            max_chunk_bytes: DEFAULT_MAX_CHUNK_BYTES,
            scripts_dir: None,
            log_sink: None,
        }
    }
}

/// Sticky per-invocation execution budget tracker shared across all coroutines of a callback.
///
/// Once either instruction budget or wall-clock sync budget is exceeded, `aborted` flips to `true`
/// permanently for that invocation so every subsequent hook tick and wrapped `pcall`/`xpcall`/
/// `coroutine.resume` re-raises immediately—defeating `while true do pcall(f) end`.
#[derive(Debug)]
pub struct BudgetTracker {
    aborted: AtomicBool,
    aborted_reason: Mutex<Option<String>>,
    slice_started: Mutex<Instant>,
    max_sync_duration: Duration,
    slice_instructions_remaining: AtomicU64,
    max_sync_instructions: u64,
    total_instructions_remaining: AtomicU64,
    hook_step: u64,
}

impl BudgetTracker {
    /// Creates a new [`BudgetTracker`] from `config`.
    #[must_use]
    pub fn from_config(config: &SandboxConfig) -> Self {
        Self {
            aborted: AtomicBool::new(false),
            aborted_reason: Mutex::new(None),
            slice_started: Mutex::new(Instant::now()),
            max_sync_duration: config.max_sync_duration,
            slice_instructions_remaining: AtomicU64::new(config.max_sync_instructions),
            max_sync_instructions: config.max_sync_instructions,
            total_instructions_remaining: AtomicU64::new(config.max_total_instructions),
            hook_step: u64::from(config.hook_instruction_interval.max(1)),
        }
    }

    /// Starts a fresh synchronous execution slice (called before each coroutine `poll`).
    ///
    /// Resets per-slice wall-clock and instruction budgets while preserving cumulative total
    /// instruction limits and any sticky `aborted` flag.
    pub fn begin_sync_slice(&self) {
        if self.is_aborted() {
            return;
        }
        let mut started = self
            .slice_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *started = Instant::now();
        self.slice_instructions_remaining
            .store(self.max_sync_instructions, Ordering::Relaxed);
    }

    /// Returns `true` if this budget has been stickily tripped.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Returns the reason the budget was tripped, if aborted.
    #[must_use]
    pub fn aborted_reason(&self) -> Option<String> {
        if !self.is_aborted() {
            return None;
        }
        self.aborted_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .or_else(|| Some("execution budget exceeded".to_owned()))
    }

    /// Permanently trips this budget tracker.
    pub fn trip(&self, reason: impl Into<String>) {
        let mut guard = self
            .aborted_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(reason.into());
        }
        self.aborted.store(true, Ordering::Release);
    }

    /// Checks whether this tracker is already stickily aborted and raises if so.
    pub(crate) fn check_aborted(&self) -> mlua::Result<()> {
        if self.is_aborted() {
            let reason = self
                .aborted_reason()
                .unwrap_or_else(|| "execution budget exceeded".to_owned());
            return Err(BudgetExceededMarker::into_mlua_error(reason));
        }
        Ok(())
    }

    /// Checks wall-clock sync deadline and charges `cost` instructions against both slice and
    /// total budgets, tripping the sticky `aborted` flag immediately if either limit is exceeded.
    pub(crate) fn charge_and_check(&self, cost: u64) -> mlua::Result<()> {
        self.check_aborted()?;

        // Decrement per-slice instruction budget.
        let prev_slice = self.slice_instructions_remaining.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |cur| Some(cur.saturating_sub(cost)),
        );
        if matches!(prev_slice, Ok(cur) if cur <= cost) {
            let reason = format!(
                "synchronous instruction limit ({}) exceeded",
                self.max_sync_instructions
            );
            self.trip(&reason);
            return Err(BudgetExceededMarker::into_mlua_error(reason));
        }

        // Decrement cumulative handler instruction budget.
        let prev_total = self.total_instructions_remaining.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |cur| Some(cur.saturating_sub(cost)),
        );
        if matches!(prev_total, Ok(cur) if cur <= cost) {
            let reason = "total handler instruction limit exceeded".to_owned();
            self.trip(&reason);
            return Err(BudgetExceededMarker::into_mlua_error(reason));
        }

        // Check per-slice wall-clock duration.
        let elapsed = {
            let started = self
                .slice_started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            started.elapsed()
        };
        if elapsed >= self.max_sync_duration {
            let reason = format!(
                "synchronous wall-clock budget ({}ms) exceeded",
                self.max_sync_duration.as_millis()
            );
            self.trip(&reason);
            return Err(BudgetExceededMarker::into_mlua_error(reason));
        }

        Ok(())
    }

    /// Called by the Lua VM instruction hook every `hook_step` instructions.
    pub(crate) fn tick(&self) -> mlua::Result<()> {
        self.charge_and_check(self.hook_step)
    }

    /// Called on every `pcall`, `xpcall`, `coroutine.resume`, and `coroutine.wrap` boundary so
    /// repeated short protected calls cannot evade instruction or wall-clock limits via hook resets.
    pub(crate) fn charge_protected_call(&self) -> mlua::Result<()> {
        self.charge_and_check(PROTECTED_CALL_INSTRUCTION_COST)
    }
}

/// Per-VM slot holding the currently executing coroutine's [`BudgetTracker`] plus a fail-closed
/// post-bootstrap flag so untrusted Lua code can never run outside an active budget guard.
#[derive(Clone)]
pub(crate) struct ActiveBudgetSlot {
    tracker: Rc<RefCell<Option<Arc<BudgetTracker>>>>,
    bootstrapped: Rc<Cell<bool>>,
}

impl ActiveBudgetSlot {
    fn new() -> Self {
        Self {
            tracker: Rc::new(RefCell::new(None)),
            bootstrapped: Rc::new(Cell::new(false)),
        }
    }

    fn mark_bootstrapped(&self) {
        self.bootstrapped.set(true);
    }

    fn tick(&self) -> mlua::Result<()> {
        let current = self.tracker.borrow().clone();
        if let Some(budget) = current {
            budget.tick()
        } else if self.bootstrapped.get() {
            Err(BudgetExceededMarker::into_mlua_error(
                "Lua execution attempted outside active budget guard",
            ))
        } else {
            Ok(())
        }
    }

    fn check_aborted(&self) -> mlua::Result<()> {
        let current = self.tracker.borrow().clone();
        if let Some(budget) = current {
            budget.charge_protected_call()
        } else if self.bootstrapped.get() {
            Err(BudgetExceededMarker::into_mlua_error(
                "Lua execution attempted outside active budget guard",
            ))
        } else {
            Ok(())
        }
    }
}

/// RAII guard that binds a [`BudgetTracker`] as active for the duration of one sync slice / poll.
pub(crate) struct ActiveBudgetGuard {
    slot: ActiveBudgetSlot,
    previous: Option<Arc<BudgetTracker>>,
}

impl ActiveBudgetGuard {
    pub(crate) fn enter(slot: ActiveBudgetSlot, tracker: Arc<BudgetTracker>) -> Self {
        tracker.begin_sync_slice();
        let previous = slot.tracker.borrow_mut().replace(tracker);
        Self { slot, previous }
    }
}

impl Drop for ActiveBudgetGuard {
    fn drop(&mut self) {
        *self.slot.tracker.borrow_mut() = self.previous.take();
    }
}

/// Active `require()` module frame tracked without exposing Lua `debug`.
#[derive(Clone, Debug)]
pub(crate) struct ModuleFrame {
    /// Relative path inside `scripts_dir` using forward slashes (e.g. `"components/pomodoro.lua"`).
    pub(crate) rel_path: String,
    /// Optional UTF-8 module source (retained only when within template source size limits).
    pub(crate) source: Option<String>,
}

/// Components returned by [`create_sandboxed_vm`].
pub(crate) struct SandboxedVm {
    pub(crate) lua: Rc<Lua>,
    pub(crate) active_budget: ActiveBudgetSlot,
    pub(crate) dependencies: Rc<RefCell<Vec<PathBuf>>>,
    pub(crate) module_stack: Rc<RefCell<Vec<ModuleFrame>>>,
}

/// Explicit allowlist of top-level global identifiers permitted inside sandboxed script VMs.
const ALLOWED_GLOBALS: &[&str] = &[
    "_G",
    "_VERSION",
    "assert",
    "coroutine",
    "error",
    "getmetatable",
    "ipairs",
    "json",
    "load",
    "math",
    "next",
    "os",
    "pairs",
    "pcall",
    "print",
    "rawequal",
    "rawget",
    "rawlen",
    "rawset",
    "require",
    "select",
    "setmetatable",
    "string",
    "table",
    "tonumber",
    "tostring",
    "type",
    "utf8",
    "xpcall",
];

/// Creates a hardened Lua 5.4 VM implementing every sandbox constraint in `docs/ARCHITECTURE.md` §6.2.
pub(crate) fn create_sandboxed_vm(
    script_id: &str,
    config: &SandboxConfig,
) -> mlua::Result<SandboxedVm> {
    // Open ONLY safe base libraries (explicitly excluding IO, DEBUG, PACKAGE).
    let stdlib = StdLib::COROUTINE
        | StdLib::TABLE
        | StdLib::STRING
        | StdLib::UTF8
        | StdLib::MATH
        | StdLib::OS;
    let lua = Lua::new_with(stdlib, LuaOptions::default())?;
    let active_budget = ActiveBudgetSlot::new();
    let dependencies: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let module_stack: Rc<RefCell<Vec<ModuleFrame>>> = Rc::new(RefCell::new(Vec::new()));

    // 1. Harden `os` to ONLY { time, date, clock, difftime }.
    install_safe_os(&lua)?;

    // 2. Harden `string`: strip `dump`, bound expensive operations & ReDoS patterns, lock string metatable.
    install_safe_string(&lua, config.max_string_len, config.max_pattern_len)?;

    // 3. Harden `table`: bound `sort`, `move`, `insert`, `remove`, and `concat` via `raw_len()` + span cap.
    install_safe_table(&lua, config.max_string_len, &active_budget)?;

    // 4. Install redirected `print` (propagates budget/memory errors, byte-safe truncation).
    install_redirected_print(&lua, script_id, config.log_sink.clone())?;

    // 5. Install hardened text-only `load`.
    install_text_only_load(&lua, config.max_chunk_bytes)?;

    // 6. Install canonicalized `require` confined strictly to `<scripts_dir>/components/` & `lib/`.
    install_canonicalized_require(
        &lua,
        config.scripts_dir.clone(),
        config.max_chunk_bytes,
        Rc::clone(&dependencies),
        Rc::clone(&module_stack),
    )?;

    // 7. Wrap `pcall`, `xpcall`, `coroutine.resume`, and `coroutine.wrap` in yieldable Lua
    //    wrappers with a pre-allocated `<close>` hook-rearm guard so sticky budget aborts and
    //    `MemoryError`s can never disarm the parent coroutine hook.
    let interval = config.hook_instruction_interval.max(1);
    install_sticky_budget_wrappers(&lua, &active_budget, interval)?;

    // 8. Wrap `setmetatable` to block `__gc` finalizers (preventing unbudgeted GC-time execution).
    install_safe_setmetatable(&lua)?;

    // 8b. Install bounded `json.decode` / `json.encode` helpers for userspace scripts.
    install_safe_json(&lua, config.max_string_len)?;

    // 9. Strict allowlist sweep over `_G` to guarantee no extra globals survive.
    enforce_global_allowlist(&lua)?;

    // 10. Mark VM bootstrapped (fail-closed if hook fires without active budget) and arm main hook.
    active_budget.mark_bootstrapped();
    arm_main_thread_hook(&lua, &active_budget, interval);

    // 11. Enforce per-VM memory cap AFTER base runtime setup so small test caps work cleanly.
    lua.set_memory_limit(config.max_memory_bytes)?;

    Ok(SandboxedVm {
        lua: Rc::new(lua),
        active_budget,
        dependencies,
        module_stack,
    })
}

/// Validates that a Lua source buffer is text-only (rejecting binary `0x1B` bytecode chunks).
pub fn reject_binary_chunk(source: &[u8]) -> Result<(), String> {
    if source.first() == Some(&LUA_BYTECODE_PREFIX) {
        return Err("binary Lua bytecode chunks are forbidden in sandbox".to_owned());
    }
    Ok(())
}

/// Validates that `source` is valid UTF-8 Lua 5.4 text syntax (rejecting binary bytecode chunks)
/// without executing any Lua code.
pub fn check_lua_syntax(chunk_name: &str, source: &str) -> Result<(), (Option<u32>, String)> {
    if let Err(msg) = reject_binary_chunk(source.as_bytes()) {
        return Err((None, msg));
    }
    let lua = Lua::new_with(StdLib::NONE, LuaOptions::default()).map_err(|e| {
        (
            None,
            format!("failed to initialize Lua syntax checker: {e}"),
        )
    })?;
    let _ = lua.set_memory_limit(2 * 1024 * 1024);
    lua.load(source)
        .set_name(format!("@{chunk_name}"))
        .set_mode(ChunkMode::Text)
        .into_function()
        .map(|_| ())
        .map_err(|e| {
            let msg = e.to_string();
            (crate::error::extract_lua_line(&msg), msg)
        })
}

fn install_safe_os(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let orig_os: Table = globals.get("os")?;
    let safe_os = lua.create_table()?;

    for name in ["time", "clock", "difftime"] {
        let f: Function = orig_os.get(name)?;
        safe_os.set(name, f)?;
    }

    let orig_date: Function = orig_os.get("date")?;
    let safe_date = lua.create_function(move |_, args: MultiValue| {
        if let Some(Value::String(fmt)) = args.front()
            && fmt.as_bytes().len() > MAX_OS_DATE_FORMAT_BYTES
        {
            return Err(mlua::Error::RuntimeError(format!(
                "os.date format length exceeds {MAX_OS_DATE_FORMAT_BYTES} bytes"
            )));
        }
        orig_date.call::<MultiValue>(args)
    })?;
    safe_os.set("date", safe_date)?;

    globals.set("os", safe_os)?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn install_safe_string(
    lua: &Lua,
    max_string_len: usize,
    max_pattern_len: usize,
) -> mlua::Result<()> {
    let globals = lua.globals();
    let orig_string: Table = globals.get("string")?;
    let safe_string = lua.create_table()?;

    // Copy safe non-allocating / simple string functions (explicitly EXCLUDING `dump`).
    for name in [
        "byte", "char", "len", "lower", "packsize", "reverse", "sub", "unpack", "upper",
    ] {
        let f: Function = orig_string.get(name)?;
        safe_string.set(name, f)?;
    }

    // Bounded `string.pack(fmt, ...)`.
    let orig_pack: Function = orig_string.get("pack")?;
    let safe_pack = lua.create_function(move |_, args: MultiValue| {
        if let Some(Value::String(fmt)) = args.front() {
            let bytes = fmt.as_bytes();
            if bytes.len() > max_string_len {
                return Err(mlua::Error::RuntimeError(format!(
                    "string.pack format exceeds sandbox limit ({max_string_len} bytes)"
                )));
            }
            validate_pack_format(&bytes, max_string_len)?;
        }
        let res: mlua::String = orig_pack.call(args)?;
        if res.as_bytes().len() > max_string_len {
            return Err(mlua::Error::RuntimeError(format!(
                "string.pack output exceeds sandbox limit ({max_string_len} bytes)"
            )));
        }
        Ok(res)
    })?;
    safe_string.set("pack", safe_pack)?;

    // Bounded `string.rep(s, n [, sep])`.
    // Reject `n < 0` or `n > max_string_len` BEFORE computing `s.len() * n` because Lua 5.4's
    // `lstrlib.c` loops `n` times even when `s == ""`!
    let orig_rep: Function = orig_string.get("rep")?;
    let safe_rep = lua.create_function(
        move |_, (s, n, sep): (mlua::String, i64, Option<mlua::String>)| {
            if n < 0 {
                return Err(mlua::Error::RuntimeError(
                    "string.rep count cannot be negative in sandbox".to_owned(),
                ));
            }
            let Ok(count) = usize::try_from(n) else {
                return Err(mlua::Error::RuntimeError(format!(
                    "string.rep count ({n}) exceeds sandbox limit ({max_string_len})"
                )));
            };
            if count > max_string_len {
                return Err(mlua::Error::RuntimeError(format!(
                    "string.rep count ({count}) exceeds sandbox limit ({max_string_len})"
                )));
            }
            if count == 0 {
                return orig_rep.call::<mlua::String>((s, 0_i64, sep));
            }
            let s_len = s.as_bytes().len();
            let sep_len = sep.as_ref().map_or(0, |v| v.as_bytes().len());
            let total = s_len
                .saturating_mul(count)
                .saturating_add(sep_len.saturating_mul(count.saturating_sub(1)));
            if total > max_string_len {
                return Err(mlua::Error::RuntimeError(format!(
                    "string.rep output ({total} bytes) exceeds sandbox limit ({max_string_len} bytes)"
                )));
            }
            orig_rep.call::<mlua::String>((s, n, sep))
        },
    )?;
    safe_string.set("rep", safe_rep)?;

    // Bounded `string.format(fmt, ...)`.
    let orig_format: Function = orig_string.get("format")?;
    let safe_format = lua.create_function(move |_, args: MultiValue| {
        if let Some(Value::String(fmt)) = args.front() {
            let bytes = fmt.as_bytes();
            if bytes.len() > max_string_len {
                return Err(mlua::Error::RuntimeError(format!(
                    "string.format template exceeds sandbox limit ({max_string_len} bytes)"
                )));
            }
            // Reject huge numeric width/precision specifiers before Lua allocates.
            validate_format_widths(&bytes, max_string_len)?;
        }
        let res: mlua::String = orig_format.call(args)?;
        if res.as_bytes().len() > max_string_len {
            return Err(mlua::Error::RuntimeError(format!(
                "string.format output exceeds sandbox limit ({max_string_len} bytes)"
            )));
        }
        Ok(res)
    })?;
    safe_string.set("format", safe_format)?;

    // Bounded `string.find(s, pat [, init [, plain]])` with ReDoS defenses when `plain` is falsy.
    let orig_find: Function = orig_string.get("find")?;
    let safe_find = lua.create_function(move |_, args: MultiValue| {
        let is_plain = match args.get(3) {
            None | Some(Value::Nil | Value::Boolean(false)) => false,
            Some(_) => true,
        };
        let subj_cap = if is_plain {
            max_string_len
        } else {
            max_string_len.min(MAX_PATTERN_SUBJECT_LEN)
        };
        if let Some(Value::String(subj)) = args.front()
            && subj.as_bytes().len() > subj_cap
        {
            return Err(mlua::Error::RuntimeError(format!(
                "string.find subject exceeds sandbox limit ({subj_cap} bytes)"
            )));
        }
        if let Some(Value::String(pat)) = args.get(1) {
            let pat_bytes = pat.as_bytes();
            if is_plain {
                if pat_bytes.len() > max_pattern_len {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.find pattern exceeds sandbox limit ({max_pattern_len} bytes)"
                    )));
                }
            } else {
                validate_lua_pattern(&pat_bytes, max_pattern_len)?;
            }
        }
        orig_find.call::<MultiValue>(args)
    })?;
    safe_string.set("find", safe_find)?;

    // Bounded `string.match` and `string.gmatch` (always pattern mode -> ReDoS defenses apply).
    for name in ["match", "gmatch"] {
        let orig_fn: Function = orig_string.get(name)?;
        let fn_name = name.to_owned();
        let subj_cap = max_string_len.min(MAX_PATTERN_SUBJECT_LEN);
        let wrapped = lua.create_function(move |_, args: MultiValue| {
            let mut iter = args.iter();
            if let Some(Value::String(subj)) = iter.next()
                && subj.as_bytes().len() > subj_cap
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "string.{fn_name} subject exceeds sandbox limit ({subj_cap} bytes)"
                )));
            }
            if let Some(Value::String(pat)) = iter.next() {
                validate_lua_pattern(&pat.as_bytes(), max_pattern_len)?;
            }
            orig_fn.call::<MultiValue>(args)
        })?;
        safe_string.set(name, wrapped)?;
    }

    // Bounded `string.gsub` (always pattern mode -> ReDoS defenses + output byte cap).
    let orig_gsub: Function = orig_string.get("gsub")?;
    let gsub_subj_cap = max_string_len.min(MAX_PATTERN_SUBJECT_LEN);
    let safe_gsub = lua.create_function(move |_, args: MultiValue| {
        let mut iter = args.iter();
        if let Some(Value::String(subj)) = iter.next()
            && subj.as_bytes().len() > gsub_subj_cap
        {
            return Err(mlua::Error::RuntimeError(format!(
                "string.gsub subject exceeds sandbox limit ({gsub_subj_cap} bytes)"
            )));
        }
        if let Some(Value::String(pat)) = iter.next() {
            validate_lua_pattern(&pat.as_bytes(), max_pattern_len)?;
        }
        let res: MultiValue = orig_gsub.call(args)?;
        if let Some(Value::String(out)) = res.front()
            && out.as_bytes().len() > max_string_len
        {
            return Err(mlua::Error::RuntimeError(format!(
                "string.gsub output exceeds sandbox limit ({max_string_len} bytes)"
            )));
        }
        Ok(res)
    })?;
    safe_string.set("gsub", safe_gsub)?;

    globals.set("string", safe_string.clone())?;

    // Lock the shared string metatable so `("x"):dump()` is blocked AND scripts cannot mutate
    // `getmetatable("").__index`!
    let lock_mt: Function = lua
        .load(
            r#"
            return function(safe_str)
                local mt = getmetatable("")
                if mt then
                    mt.__index = safe_str
                    mt.__metatable = "protected"
                end
            end
            "#,
        )
        .set_mode(ChunkMode::Text)
        .eval()?;
    lock_mt.call::<()>(safe_string)?;

    Ok(())
}

fn validate_format_widths(fmt: &[u8], max_string_len: usize) -> mlua::Result<()> {
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] == b'%' {
            i += 1;
            if i < fmt.len() && fmt[i] == b'%' {
                i += 1;
                continue;
            }
            // Skip flags
            while i < fmt.len() && matches!(fmt[i], b'-' | b'+' | b' ' | b'#' | b'0') {
                i += 1;
            }
            // Parse width digits
            let mut num: usize = 0;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                num = num
                    .saturating_mul(10)
                    .saturating_add(usize::from(fmt[i] - b'0'));
                if num > max_string_len {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.format width exceeds sandbox limit ({max_string_len})"
                    )));
                }
                i += 1;
            }
            if i < fmt.len() && fmt[i] == b'.' {
                i += 1;
                let mut prec: usize = 0;
                while i < fmt.len() && fmt[i].is_ascii_digit() {
                    prec = prec
                        .saturating_mul(10)
                        .saturating_add(usize::from(fmt[i] - b'0'));
                    if prec > max_string_len {
                        return Err(mlua::Error::RuntimeError(format!(
                            "string.format precision exceeds sandbox limit ({max_string_len})"
                        )));
                    }
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    Ok(())
}

fn validate_lua_pattern(pat: &[u8], max_pattern_len: usize) -> mlua::Result<()> {
    if pat.len() > max_pattern_len {
        return Err(mlua::Error::RuntimeError(format!(
            "pattern exceeds sandbox limit ({max_pattern_len} bytes)"
        )));
    }
    let mut i = 0;
    let mut unbounded_quantifiers: usize = 0;
    let mut optional_quantifiers: usize = 0;
    let mut prev_was_quantifier = false;
    let mut group_has_quantifier: Vec<bool> = Vec::new();
    let mut prev_closed_group_had_quantifier = false;

    while i < pat.len() {
        let b = pat[i];
        match b {
            b'%' => {
                // Skip escaped character or `%bxy` / `%f[...]`
                i += 2;
                prev_was_quantifier = false;
                prev_closed_group_had_quantifier = false;
            }
            b'[' => {
                // Advance past character class `[...]` (quantifiers inside sets are literal)
                i += 1;
                if i < pat.len() && pat[i] == b'^' {
                    i += 1;
                }
                if i < pat.len() && pat[i] == b']' {
                    i += 1;
                }
                while i < pat.len() && pat[i] != b']' {
                    if pat[i] == b'%' && i + 1 < pat.len() {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < pat.len() {
                    i += 1;
                }
                prev_was_quantifier = false;
                prev_closed_group_had_quantifier = false;
            }
            b'(' => {
                group_has_quantifier.push(false);
                prev_was_quantifier = false;
                prev_closed_group_had_quantifier = false;
                i += 1;
            }
            b')' => {
                prev_closed_group_had_quantifier = group_has_quantifier.pop().unwrap_or(false);
                if prev_closed_group_had_quantifier
                    && let Some(parent) = group_has_quantifier.last_mut()
                {
                    *parent = true;
                }
                prev_was_quantifier = false;
                i += 1;
            }
            b'*' | b'+' | b'-' | b'?' => {
                if prev_was_quantifier {
                    return Err(mlua::Error::RuntimeError(
                        "adjacent repetition quantifiers are forbidden in sandbox patterns"
                            .to_owned(),
                    ));
                }
                if prev_closed_group_had_quantifier {
                    return Err(mlua::Error::RuntimeError(
                        "nested repetition quantifiers are forbidden in sandbox patterns"
                            .to_owned(),
                    ));
                }
                if b == b'?' {
                    optional_quantifiers += 1;
                    if optional_quantifiers > MAX_PATTERN_OPTIONAL_QUANTIFIERS {
                        return Err(mlua::Error::RuntimeError(format!(
                            "pattern exceeds maximum optional quantifier limit ({MAX_PATTERN_OPTIONAL_QUANTIFIERS})"
                        )));
                    }
                } else {
                    unbounded_quantifiers += 1;
                    if unbounded_quantifiers > MAX_PATTERN_UNBOUNDED_QUANTIFIERS {
                        return Err(mlua::Error::RuntimeError(format!(
                            "pattern exceeds maximum unbounded quantifier limit ({MAX_PATTERN_UNBOUNDED_QUANTIFIERS})"
                        )));
                    }
                }
                if let Some(cur) = group_has_quantifier.last_mut() {
                    *cur = true;
                }
                prev_was_quantifier = true;
                prev_closed_group_had_quantifier = false;
                i += 1;
            }
            _ => {
                prev_was_quantifier = false;
                prev_closed_group_had_quantifier = false;
                i += 1;
            }
        }
    }
    Ok(())
}

fn validate_pack_format(fmt: &[u8], max_string_len: usize) -> mlua::Result<()> {
    let mut i = 0;
    let mut estimated: usize = 0;
    while i < fmt.len() {
        let ch = fmt[i];
        i += 1;
        if matches!(ch, b'c' | b'i' | b'I' | b's' | b'X') {
            let mut n: usize = 0;
            let mut has_digits = false;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                has_digits = true;
                n = n
                    .saturating_mul(10)
                    .saturating_add(usize::from(fmt[i] - b'0'));
                if n > max_string_len {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.pack specifier size exceeds sandbox limit ({max_string_len} bytes)"
                    )));
                }
                i += 1;
            }
            if has_digits && ch == b'c' {
                estimated = estimated.saturating_add(n);
            }
        } else if ch == b'x' {
            estimated = estimated.saturating_add(1);
        }
        if estimated > max_string_len {
            return Err(mlua::Error::RuntimeError(format!(
                "string.pack estimated output exceeds sandbox limit ({max_string_len} bytes)"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn install_safe_table(
    lua: &Lua,
    max_string_len: usize,
    active_budget: &ActiveBudgetSlot,
) -> mlua::Result<()> {
    let globals = lua.globals();
    let orig_table: Table = globals.get("table")?;
    let safe_table = lua.create_table()?;

    for name in ["pack", "unpack"] {
        let f: Function = orig_table.get(name)?;
        safe_table.set(name, f)?;
    }

    // Bounded `table.sort(list [, comp])`: rejects tables with metatables (defeats hostile
    // `__len` / `__index` C-loop bypass), enforces `raw_len() <= MAX_TABLE_OP_SPAN`, rejects
    // non-Lua C comparators (e.g. `rawequal`), and wraps Lua comparators in a sticky budget check.
    let orig_sort: Function = orig_table.get("sort")?;
    let sort_budget = active_budget.clone();
    let safe_sort =
        lua.create_function(move |lua, (list, comp_opt): (Table, Option<Function>)| {
            sort_budget.check_aborted()?;
            if list.metatable().is_some() {
                return Err(mlua::Error::RuntimeError(
                    "table.sort does not permit tables with metatables in sandbox".to_owned(),
                ));
            }
            let len = list.raw_len();
            if len > MAX_TABLE_OP_SPAN {
                return Err(mlua::Error::RuntimeError(format!(
                    "table.sort length ({len}) exceeds sandbox limit ({MAX_TABLE_OP_SPAN})"
                )));
            }
            if let Some(comp) = comp_opt {
                if comp.info().what != "Lua" {
                    return Err(mlua::Error::RuntimeError(
                        "table.sort comparator must be a Lua function in sandbox".to_owned(),
                    ));
                }
                let cmp_budget = sort_budget.clone();
                let checked_comp = lua.create_function(move |_, (a, b): (Value, Value)| {
                    cmp_budget.check_aborted()?;
                    comp.call::<bool>((a, b))
                })?;
                orig_sort.call::<()>((list, checked_comp))
            } else {
                orig_sort.call::<()>(list)
            }
        })?;
    safe_table.set("sort", safe_sort)?;

    // Bounded `table.move(a1, f, e, t [, a2])` using raw ops & span cap (blocks `10^12` hangs).
    let safe_move = lua.create_function(
        move |_, (a1, f, e, t, a2_opt): (Table, i64, i64, i64, Option<Table>)| {
            let dst = a2_opt.unwrap_or_else(|| a1.clone());
            if e >= f {
                let span = i128::from(e) - i128::from(f) + 1;
                if span > i128::try_from(MAX_TABLE_OP_SPAN).unwrap_or(i128::MAX) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "table.move span ({span}) exceeds sandbox limit ({MAX_TABLE_OP_SPAN})"
                    )));
                }
                let end_dst = i128::from(t) + span - 1;
                if i64::try_from(end_dst).is_err() {
                    return Err(mlua::Error::RuntimeError(
                        "table.move destination index overflow".to_owned(),
                    ));
                }
                let count = usize::try_from(span).unwrap_or(0);
                if t > f {
                    for offset in (0..count).rev() {
                        let off = i64::try_from(offset).unwrap_or(0);
                        let val: Value = a1.raw_get(f + off)?;
                        dst.raw_set(t + off, val)?;
                    }
                } else {
                    for offset in 0..count {
                        let off = i64::try_from(offset).unwrap_or(0);
                        let val: Value = a1.raw_get(f + off)?;
                        dst.raw_set(t + off, val)?;
                    }
                }
            }
            Ok(dst)
        },
    )?;
    safe_table.set("move", safe_move)?;

    // Bounded `table.insert(list, [pos,] value)` using `raw_len()` (never invokes `__len`).
    let safe_insert = lua.create_function(move |_, args: MultiValue| {
        let mut iter = args.into_iter();
        let Some(Value::Table(list)) = iter.next() else {
            return Err(mlua::Error::RuntimeError(
                "bad argument #1 to 'insert' (table expected)".to_owned(),
            ));
        };
        let len = list.raw_len();
        if len >= MAX_TABLE_OP_SPAN {
            return Err(mlua::Error::RuntimeError(format!(
                "table.insert length ({len}) exceeds sandbox limit ({MAX_TABLE_OP_SPAN})"
            )));
        }
        let first = iter.next();
        let second = iter.next();
        if iter.next().is_some() {
            return Err(mlua::Error::RuntimeError(
                "wrong number of arguments to 'insert'".to_owned(),
            ));
        }
        match (first, second) {
            (Some(val), None) => {
                list.raw_set(len + 1, val)?;
                Ok(())
            }
            (Some(Value::Integer(pos)), Some(val)) => {
                let max_pos = i64::try_from(len + 1).unwrap_or(i64::MAX);
                if pos < 1 || pos > max_pos {
                    return Err(mlua::Error::RuntimeError(
                        "bad argument #2 to 'insert' (position out of bounds)".to_owned(),
                    ));
                }
                let pos_u = usize::try_from(pos).unwrap_or(1);
                for idx in (pos_u..=len).rev() {
                    let elem: Value = list.raw_get(idx)?;
                    list.raw_set(idx + 1, elem)?;
                }
                list.raw_set(pos_u, val)?;
                Ok(())
            }
            _ => Err(mlua::Error::RuntimeError(
                "wrong arguments to 'insert'".to_owned(),
            )),
        }
    })?;
    safe_table.set("insert", safe_insert)?;

    // Bounded `table.remove(list [, pos])` using `raw_len()` (never invokes `__len`).
    let safe_remove = lua.create_function(move |_, (list, pos_opt): (Table, Option<i64>)| {
        let len = list.raw_len();
        if len > MAX_TABLE_OP_SPAN {
            return Err(mlua::Error::RuntimeError(format!(
                "table.remove length ({len}) exceeds sandbox limit ({MAX_TABLE_OP_SPAN})"
            )));
        }
        let len_i64 = i64::try_from(len).unwrap_or(i64::MAX);
        let pos = pos_opt.unwrap_or(len_i64);
        if pos != len_i64 && (pos < 1 || pos > len_i64 + 1) {
            return Err(mlua::Error::RuntimeError(
                "bad argument #2 to 'remove' (position out of bounds)".to_owned(),
            ));
        }
        if pos < 1 || pos > len_i64 {
            return Ok(Value::Nil);
        }
        let pos_u = usize::try_from(pos).unwrap_or(1);
        let removed: Value = list.raw_get(pos_u)?;
        for idx in pos_u..len {
            let next_val: Value = list.raw_get(idx + 1)?;
            list.raw_set(idx, next_val)?;
        }
        list.raw_set(len, Value::Nil)?;
        Ok(removed)
    })?;
    safe_table.set("remove", safe_remove)?;

    // Bounded `table.concat(list [, sep [, i [, j]]])` using `raw_len()` & byte cap.
    let safe_concat = lua.create_function(
        move |lua,
              (list, sep_opt, i_opt, j_opt): (
            Table,
            Option<mlua::String>,
            Option<i64>,
            Option<i64>,
        )| {
            let len = list.raw_len();
            let sep_bytes = sep_opt.as_ref().map_or_default(|s| s.as_bytes().to_vec());
            let start = i_opt.unwrap_or(1);
            let end = j_opt.unwrap_or_else(|| i64::try_from(len).unwrap_or(i64::MAX));
            if start > end {
                return lua.create_string("");
            }
            let span = i128::from(end) - i128::from(start) + 1;
            if span > i128::try_from(MAX_TABLE_OP_SPAN).unwrap_or(i128::MAX) {
                return Err(mlua::Error::RuntimeError(format!(
                    "table.concat span ({span}) exceeds sandbox limit ({MAX_TABLE_OP_SPAN})"
                )));
            }
            let mut buf: Vec<u8> = Vec::new();
            let mut idx = start;
            while idx <= end {
                if idx > start {
                    if buf.len().saturating_add(sep_bytes.len()) > max_string_len {
                        return Err(mlua::Error::RuntimeError(format!(
                            "table.concat output exceeds sandbox limit ({max_string_len} bytes)"
                        )));
                    }
                    buf.extend_from_slice(&sep_bytes);
                }
                let val: Value = list.raw_get(idx)?;
                let piece: Vec<u8> = match val {
                    Value::String(s) => s.as_bytes().to_vec(),
                    Value::Integer(n) => n.to_string().into_bytes(),
                    Value::Number(f) => f.to_string().into_bytes(),
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "invalid value ({}) at index {idx} in table for 'concat'",
                            other.type_name()
                        )));
                    }
                };
                if buf.len().saturating_add(piece.len()) > max_string_len {
                    return Err(mlua::Error::RuntimeError(format!(
                        "table.concat output exceeds sandbox limit ({max_string_len} bytes)"
                    )));
                }
                buf.extend_from_slice(&piece);
                if idx == i64::MAX {
                    break;
                }
                idx += 1;
            }
            lua.create_string(&buf)
        },
    )?;
    safe_table.set("concat", safe_concat)?;

    globals.set("table", safe_table)?;
    Ok(())
}

fn install_safe_setmetatable(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let orig_setmetatable: Function = globals.get("setmetatable")?;
    let safe_setmetatable = lua.create_function(move |_, (tbl, mt): (Table, Value)| {
        if let Value::Table(ref mt_tbl) = mt {
            let gc_val: Value = mt_tbl.raw_get("__gc")?;
            if !gc_val.is_nil() {
                return Err(mlua::Error::RuntimeError(
                    "metatable `__gc` finalizers are forbidden in sandbox".to_owned(),
                ));
            }
        }
        orig_setmetatable.call::<Value>((tbl, mt))
    })?;
    globals.set("setmetatable", safe_setmetatable)?;
    Ok(())
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn install_redirected_print(
    lua: &Lua,
    script_id: &str,
    log_sink: Option<LogSink>,
) -> mlua::Result<()> {
    let script_id_owned = script_id.to_owned();
    let tostring_fn: Function = lua.globals().get("tostring")?;
    let print_fn = lua.create_function(move |_, args: MultiValue| {
        let mut out = String::new();
        for (idx, val) in args.into_iter().enumerate() {
            if idx > 0 {
                if out.len() >= MAX_PRINT_LINE_BYTES {
                    out.push_str("...");
                    break;
                }
                out.push('\t');
            }
            let piece: String = match tostring_fn.call::<String>(val) {
                Ok(s) => s,
                Err(e) => {
                    if extract_budget_exceeded(&e).is_some() || is_memory_error(&e) {
                        return Err(e);
                    }
                    "<unprintable>".to_owned()
                }
            };
            if out.len().saturating_add(piece.len()) > MAX_PRINT_LINE_BYTES {
                let remaining = MAX_PRINT_LINE_BYTES.saturating_sub(out.len());
                out.push_str(truncate_utf8_bytes(&piece, remaining));
                out.push_str("...");
                break;
            }
            out.push_str(&piece);
        }
        tracing::info!(target: "openplaten_lua::script", script_id = %script_id_owned, "{out}");
        if let Some(sink) = &log_sink {
            sink(&script_id_owned, &out);
        }
        Ok(())
    })?;
    lua.globals().set("print", print_fn)?;
    Ok(())
}

fn install_text_only_load(lua: &Lua, max_chunk_bytes: usize) -> mlua::Result<()> {
    let safe_load = lua.create_function(
        move |lua,
              (chunk, chunkname, mode, env): (
            Value,
            Option<String>,
            Option<String>,
            Option<Table>,
        )| {
            // Strictly allow text mode ONLY (`nil` or `"t"`). Reject `"b"`, `"bt"`, `"tb"`, etc.
            if let Some(ref m) = mode
                && m != "t"
            {
                return Ok((
                    Value::Nil,
                    Some(format!(
                        "load mode `{m}` is forbidden; only text mode (`\"t\"`) is allowed"
                    )),
                ));
            }

            let Value::String(s) = chunk else {
                return Ok((
                    Value::Nil,
                    Some("load only accepts string chunks in sandbox".to_owned()),
                ));
            };

            let bytes = s.as_bytes();
            if bytes.len() > max_chunk_bytes {
                return Ok((
                    Value::Nil,
                    Some(format!(
                        "chunk size ({} bytes) exceeds limit ({max_chunk_bytes} bytes)",
                        bytes.len()
                    )),
                ));
            }
            if let Err(msg) = reject_binary_chunk(&bytes) {
                return Ok((Value::Nil, Some(msg)));
            }

            let name = chunkname.unwrap_or_else(|| "=(load)".to_owned());
            let mut builder = lua.load(&*bytes).set_name(name).set_mode(ChunkMode::Text);
            if let Some(env_tbl) = env {
                builder = builder.set_environment(env_tbl);
            }

            match builder.into_function() {
                Ok(func) => Ok((Value::Function(func), None)),
                Err(err) => Ok((Value::Nil, Some(err.to_string()))),
            }
        },
    )?;

    lua.globals().set("load", safe_load)?;
    Ok(())
}

struct ModuleStackGuard {
    stack: Rc<RefCell<Vec<ModuleFrame>>>,
}

impl Drop for ModuleStackGuard {
    fn drop(&mut self) {
        self.stack.borrow_mut().pop();
    }
}

fn canonical_relative_posix_path(canon_root: &Path, canon_file: &Path) -> Option<String> {
    let rel = canon_file.strip_prefix(canon_root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => parts.push(seg.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn install_canonicalized_require(
    lua: &Lua,
    scripts_dir: Option<PathBuf>,
    max_chunk_bytes: usize,
    dependencies: Rc<RefCell<Vec<PathBuf>>>,
    module_stack: Rc<RefCell<Vec<ModuleFrame>>>,
) -> mlua::Result<()> {
    let loaded_cache = lua.create_table()?;
    let loading_set: Rc<RefCell<HashSet<PathBuf>>> = Rc::new(RefCell::new(HashSet::new()));

    let require_fn = lua.create_function(move |lua, modname: String| {
        let Some(ref root) = scripts_dir else {
            return Err(mlua::Error::RuntimeError(
                "require is disabled (no scripts_dir configured)".to_owned(),
            ));
        };

        let resolved_path =
            resolve_sandboxed_module_path(root, &modname).map_err(mlua::Error::RuntimeError)?;

        let cache_key = resolved_path.to_string_lossy().into_owned();
        if let Ok(cached) = loaded_cache.get::<Value>(cache_key.as_str())
            && !cached.is_nil()
        {
            return Ok(cached);
        }

        if !loading_set.borrow_mut().insert(resolved_path.clone()) {
            return Err(mlua::Error::RuntimeError(format!(
                "circular require detected for `{modname}`"
            )));
        }

        let load_res = (|| -> mlua::Result<Value> {
            let meta = std::fs::metadata(&resolved_path).map_err(|e| {
                mlua::Error::RuntimeError(format!("failed to read module `{modname}`: {e}"))
            })?;
            if meta.len() > u64::try_from(max_chunk_bytes).unwrap_or(u64::MAX) {
                return Err(mlua::Error::RuntimeError(format!(
                    "module `{modname}` exceeds max chunk size ({max_chunk_bytes} bytes)"
                )));
            }

            let bytes = std::fs::read(&resolved_path).map_err(|e| {
                mlua::Error::RuntimeError(format!("failed to read module `{modname}`: {e}"))
            })?;
            reject_binary_chunk(&bytes).map_err(mlua::Error::RuntimeError)?;

            let rel_path = std::fs::canonicalize(root)
                .ok()
                .and_then(|canon_root| canonical_relative_posix_path(&canon_root, &resolved_path))
                .unwrap_or_else(|| format!("lib/{modname}.lua"));
            let module_source = if bytes.len() <= crate::runtime::DEFAULT_MAX_UI_PAYLOAD_BYTES {
                std::str::from_utf8(&bytes).ok().map(str::to_owned)
            } else {
                None
            };

            let chunk_name = format!("@{rel_path}");
            let func = lua
                .load(&bytes)
                .set_name(chunk_name)
                .set_mode(ChunkMode::Text)
                .into_function()?;

            module_stack.borrow_mut().push(ModuleFrame {
                rel_path,
                source: module_source,
            });
            let _frame_guard = ModuleStackGuard {
                stack: Rc::clone(&module_stack),
            };

            let result: Value = func.call(modname.clone())?;
            let stored = if result.is_nil() {
                Value::Boolean(true)
            } else {
                result
            };
            loaded_cache.set(cache_key.as_str(), stored.clone())?;

            let mut deps = dependencies.borrow_mut();
            if !deps.contains(&resolved_path) {
                deps.push(resolved_path.clone());
            }
            Ok(stored)
        })();

        loading_set.borrow_mut().remove(&resolved_path);
        load_res
    })?;

    lua.globals().set("require", require_fn)?;
    Ok(())
}

fn resolve_under_subdir(
    canon_scripts: &Path,
    subdir: &str,
    rel_parts: &[&str],
    modname: &str,
) -> Result<PathBuf, String> {
    let target_dir = canon_scripts.join(subdir);
    let canon_sub = std::fs::canonicalize(&target_dir).map_err(|_| {
        format!(
            "scripts {subdir} directory `{}` does not exist",
            target_dir.display()
        )
    })?;
    if !canon_sub.starts_with(canon_scripts) {
        return Err(format!(
            "scripts {subdir} directory resolves outside scripts_dir (symlink escape blocked)"
        ));
    }

    // Try `<sub_dir>/<parts>.lua`, then `<sub_dir>/<parts>/init.lua`.
    let mut direct = None;
    if !rel_parts.is_empty() {
        let mut p = canon_sub.clone();
        for (idx, part) in rel_parts.iter().enumerate() {
            if idx + 1 == rel_parts.len() {
                p.push(format!("{part}.lua"));
            } else {
                p.push(part);
            }
        }
        direct = Some(p);
    }

    let mut init_path = canon_sub.clone();
    for part in rel_parts {
        init_path.push(part);
    }
    init_path.push("init.lua");

    let candidate = if let Some(p) = direct.filter(|p| p.exists()) {
        p
    } else if init_path.exists() {
        init_path
    } else {
        return Err(format!("module `{modname}` not found in scripts/{subdir}"));
    };

    let canon_candidate = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("failed to canonicalize module `{modname}`: {e}"))?;

    if !canon_candidate.starts_with(&canon_sub) || !canon_candidate.starts_with(canon_scripts) {
        return Err(format!(
            "module `{modname}` resolves outside scripts/{subdir} (symlink escape blocked)"
        ));
    }
    if !canon_candidate.is_file() {
        return Err(format!("module `{modname}` is not a regular file"));
    }

    Ok(canon_candidate)
}

/// Resolves a Lua module name strictly inside `<scripts_dir>/components/` (for `components.*`)
/// or `<scripts_dir>/lib/` (for `lib.*` or bare module names), rejecting `..`, absolute paths,
/// null bytes, invalid characters, and symlinks escaping `<scripts_dir>`.
pub fn resolve_sandboxed_module_path(scripts_dir: &Path, modname: &str) -> Result<PathBuf, String> {
    if modname.is_empty() || modname.len() > 256 {
        return Err("invalid module name length".to_owned());
    }
    if modname.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7F) {
        return Err("module name contains control or null bytes".to_owned());
    }
    if modname.contains("..")
        || modname.starts_with('/')
        || modname.starts_with('\\')
        || modname.starts_with('.')
        || modname.ends_with('.')
        || modname.contains(':')
        || modname.contains('\\')
    {
        return Err(format!(
            "module `{modname}` rejected: path traversal or absolute path is forbidden"
        ));
    }

    let mut rel_parts: Vec<&str> = Vec::new();
    for segment in modname.split(['.', '/']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!("module `{modname}` contains invalid path segment"));
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "module `{modname}` contains disallowed characters in segment `{segment}`"
            ));
        }
        rel_parts.push(segment);
    }

    let canon_scripts = std::fs::canonicalize(scripts_dir).map_err(|_| {
        format!(
            "scripts directory `{}` does not exist",
            scripts_dir.display()
        )
    })?;

    match rel_parts.as_slice() {
        ["components", rest @ ..] => {
            if rest.is_empty() {
                return Err(format!(
                    "module `{modname}` must specify a module inside components/"
                ));
            }
            resolve_under_subdir(&canon_scripts, "components", rest, modname)
        }
        ["lib", rest @ ..] if !rest.is_empty() => {
            resolve_under_subdir(&canon_scripts, "lib", rest, modname)
        }
        _ => resolve_under_subdir(&canon_scripts, "lib", &rel_parts, modname),
    }
}

/// Arms the sticky instruction/wall-clock budget hook on the main Lua state thread.
pub(crate) fn arm_main_thread_hook(lua: &Lua, active_budget: &ActiveBudgetSlot, interval: u32) {
    let hook_slot = active_budget.clone();
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(interval.max(1)),
        move |_lua, _debug| {
            hook_slot.tick()?;
            Ok(VmState::Continue)
        },
    );
}

/// Arms the sticky instruction/wall-clock budget hook on a specific Lua coroutine [`Thread`].
///
/// Required in `mlua 0.10` because `ExtraData::hook_thread` is checked in `hook_proc` and
/// hooks on any other thread are automatically cleared by `mlua`.
pub(crate) fn arm_coroutine_hook(thread: &Thread, active_budget: &ActiveBudgetSlot, interval: u32) {
    let hook_slot = active_budget.clone();
    thread.set_hook(
        HookTriggers::new().every_nth_instruction(interval.max(1)),
        move |_lua, _debug| {
            hook_slot.tick()?;
            Ok(VmState::Continue)
        },
    );
}

/// Wraps `pcall`, `xpcall`, `coroutine.resume`, and `coroutine.wrap` in pure-Lua yieldable
/// wrappers backed by private upvalues and a pre-allocated zero-allocation Lua 5.4 `<close>`
/// guard so sticky budget aborts and `MemoryError`s can never disarm the parent coroutine hook.
#[allow(clippy::too_many_lines)]
fn install_sticky_budget_wrappers(
    lua: &Lua,
    active_budget: &ActiveBudgetSlot,
    hook_interval: u32,
) -> mlua::Result<()> {
    let check_slot = active_budget.clone();
    let check_budget = lua.create_function(move |_, ()| check_slot.check_aborted())?;

    let arm_slot = active_budget.clone();
    let arm_thread_hook = lua.create_function(move |_, val: Value| {
        if let Value::Thread(t) = val {
            arm_coroutine_hook(&t, &arm_slot, hook_interval);
        }
        Ok(())
    })?;

    let install_fn: Function = lua
        .load(
            r"
            return function(check_budget, arm_thread_hook)
                local raw_pcall = pcall
                local raw_xpcall = xpcall
                local raw_pack = table.pack
                local raw_unpack = table.unpack
                local raw_resume = coroutine.resume
                local raw_close = coroutine.close
                local raw_create = coroutine.create
                local raw_running = coroutine.running
                local raw_error = error
                local raw_setmetatable = setmetatable

                -- Pre-allocated zero-allocation `<close>` guard: even if `raw_pack` or
                -- `raw_resume` raises a `MemoryError`, Lua 5.4 unconditionally invokes `__close`
                -- on scope exit, re-arming the currently running thread's instruction hook.
                local rearm_guard = raw_setmetatable({}, {
                    __close = function()
                        local cur = raw_running()
                        if cur then
                            arm_thread_hook(cur)
                        end
                    end
                })

                pcall = function(fn, ...)
                    local _ <close> = rearm_guard
                    check_budget()
                    local res = raw_pack(raw_pcall(fn, ...))
                    local cur = raw_running()
                    if cur then
                        arm_thread_hook(cur)
                    end
                    check_budget()
                    return raw_unpack(res, 1, res.n)
                end

                xpcall = function(fn, msgh, ...)
                    local _ <close> = rearm_guard
                    check_budget()
                    local res = raw_pack(raw_xpcall(fn, msgh, ...))
                    local cur = raw_running()
                    if cur then
                        arm_thread_hook(cur)
                    end
                    check_budget()
                    return raw_unpack(res, 1, res.n)
                end

                coroutine.resume = function(co, ...)
                    local _ <close> = rearm_guard
                    check_budget()
                    arm_thread_hook(co)
                    local res = raw_pack(raw_resume(co, ...))
                    local cur = raw_running()
                    if cur then
                        arm_thread_hook(cur)
                    end
                    check_budget()
                    return raw_unpack(res, 1, res.n)
                end

                if raw_close then
                    coroutine.close = function(co)
                        local _ <close> = rearm_guard
                        check_budget()
                        arm_thread_hook(co)
                        local res = raw_pack(raw_close(co))
                        local cur = raw_running()
                        if cur then
                            arm_thread_hook(cur)
                        end
                        check_budget()
                        return raw_unpack(res, 1, res.n)
                    end
                end

                coroutine.wrap = function(fn)
                    local co = raw_create(fn)
                    return function(...)
                        local _ <close> = rearm_guard
                        check_budget()
                        arm_thread_hook(co)
                        local res = raw_pack(raw_resume(co, ...))
                        local cur = raw_running()
                        if cur then
                            arm_thread_hook(cur)
                        end
                        check_budget()
                        if not res[1] then
                            raw_error(res[2], 2)
                        end
                        return raw_unpack(res, 2, res.n)
                    end
                end
            end
            ",
        )
        .set_mode(ChunkMode::Text)
        .eval()?;

    install_fn.call::<()>((check_budget, arm_thread_hook))?;
    Ok(())
}

fn enforce_global_allowlist(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let allowed: HashSet<&str> = ALLOWED_GLOBALS.iter().copied().collect();
    let mut keys_to_remove: Vec<Value> = Vec::new();

    for pair in globals.pairs::<Value, Value>() {
        let (k, _) = pair?;
        let keep = match &k {
            Value::String(s) => s.to_str().is_ok_and(|name| allowed.contains(&*name)),
            _ => false,
        };
        if !keep {
            keys_to_remove.push(k);
        }
    }

    for k in keys_to_remove {
        globals.set(k, Value::Nil)?;
    }
    Ok(())
}

fn install_safe_json(lua: &Lua, max_string_len: usize) -> mlua::Result<()> {
    let json_tbl = lua.create_table()?;
    let decode_cap = max_string_len.max(1024);
    let encode_cap = max_string_len.max(1024);

    let decode_fn = lua.create_function(move |lua, raw: mlua::String| {
        let bytes = raw.as_bytes();
        if bytes.len() > decode_cap {
            return Ok((
                Value::Nil,
                Value::String(lua.create_string(format!(
                    "json.decode input exceeds max size ({decode_cap} bytes)"
                ))?),
            ));
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok((
                Value::Nil,
                Value::String(lua.create_string("json.decode input is not valid UTF-8")?),
            ));
        };
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(val) => match crate::runtime::json_to_lua(lua, &val, 0) {
                Ok(lua_val) => Ok((lua_val, Value::Nil)),
                Err(err) => Ok((
                    Value::Nil,
                    Value::String(lua.create_string(err.to_string())?),
                )),
            },
            Err(err) => Ok((
                Value::Nil,
                Value::String(lua.create_string(err.to_string())?),
            )),
        }
    })?;

    let encode_fn = lua.create_function(move |lua, val: Value| {
        let json_val = match crate::runtime::lua_to_json(&val) {
            Ok(v) => v,
            Err(err) => return Ok((Value::Nil, Value::String(lua.create_string(err)?))),
        };
        match serde_json::to_string(&json_val) {
            Ok(encoded) => {
                if encoded.len() > encode_cap {
                    return Ok((
                        Value::Nil,
                        Value::String(lua.create_string(format!(
                            "json.encode output exceeds max size ({encode_cap} bytes)"
                        ))?),
                    ));
                }
                Ok((Value::String(lua.create_string(encoded)?), Value::Nil))
            }
            Err(err) => Ok((
                Value::Nil,
                Value::String(lua.create_string(err.to_string())?),
            )),
        }
    })?;

    json_tbl.set("decode", decode_fn)?;
    json_tbl.set("encode", encode_fn)?;
    lua.globals().set("json", json_tbl)?;
    Ok(())
}
