//! Sandboxed, async Lua 5.4 (`mlua`) scripting runtime for `OpenPlaten`.
//!
//! Architecture reference: `docs/ARCHITECTURE.md` (§6.2 & §6.3).
//!
//! # Core Guarantees
//! - **Dedicated OS Thread + `LocalSet`:** `mlua` is compiled *without* the `send` mutex wrapper;
//!   all Lua VMs live inside a `tokio::runtime::Builder::new_current_thread()` + `LocalSet` on
//!   a dedicated supervisor thread communicating with async Hub callers via bounded channels.
//! - **One VM Per Script & Transactional Hot-Reload:** Each script owns an isolated Lua 5.4 VM,
//!   generation counter, and `CancellationToken`. Reloads validate a candidate VM with external
//!   side effects disabled (`staging = true`) before atomically publishing the new generation and
//!   cancelling the old generation; Rust-owned [`StateStore`] survives reloads cleanly.
//! - **Allowlist Sandbox & Sticky Budgets:** Globals are constructed from an explicit allowlist
//!   (blocking `io`, `debug`, `collectgarbage`, `dofile`, `loadfile`, `package`, `string.dump`,
//!   `os.execute`/`os.getenv`, binary `load`, and path-escaping `require`). Sticky instruction
//!   and sync wall-clock budgets across all coroutines (paired with yieldable `pcall`/`xpcall`/
//!   `coroutine.resume` wrappers) terminate runaway scripts including `while true do pcall(f) end`.
//!
//! # Lua Yield-Across-C-Boundary Note
//! Async host/UI/HTTP methods yield the calling Lua coroutine. Standard Lua C iterators such as
//! `table.sort` comparators and `string.gsub` function replacements cannot yield across C frames.

pub mod bridge;
pub mod error;
pub mod runtime;
pub mod sandbox;
pub mod ui_builder;

pub use bridge::{
    BoxFuture, DEFAULT_EXEC_MAX_OUTPUT_BYTES, DEFAULT_EXEC_TIMEOUT_MS,
    DEFAULT_HTTP_DEFAULT_TIMEOUT_MS, DEFAULT_HTTP_MAX_HEADER_KEY_BYTES,
    DEFAULT_HTTP_MAX_HEADER_VALUE_BYTES, DEFAULT_HTTP_MAX_HEADERS,
    DEFAULT_HTTP_MAX_HEADERS_TOTAL_BYTES, DEFAULT_HTTP_MAX_REQUEST_BYTES,
    DEFAULT_HTTP_MAX_RESPONSE_BYTES, DEFAULT_HTTP_MAX_TIMEOUT_MS, DEFAULT_STATE_MAX_ENTRIES,
    DEFAULT_STATE_MAX_KEY_BYTES, DEFAULT_STATE_MAX_SCOPES, DEFAULT_STATE_MAX_VALUE_BYTES,
    DEFAULT_UPLOAD_IMAGE_DIM, ExecRequest, ExecResponse, HostActionCmd, HttpPolicy,
    HttpRequestOpts, HttpResponse, InteractionMeta, LuaHostBridge, LuaMediaSnapshot,
    MAX_EXEC_ARG_BYTES, MAX_EXEC_ARGS, MAX_EXEC_MAX_OUTPUT_BYTES, MAX_EXEC_PROGRAM_BYTES,
    MAX_EXEC_TIMEOUT_MS, MAX_UPLOAD_IMAGE_BYTES, MAX_UPLOAD_IMAGE_DIM, StateStore,
    StateStoreConfig, UploadImageOpts, UploadedImageInfo,
};
pub use error::{LuaErrorCode, LuaErrorObj, LuaHostErr, LuaRuntimeError, extract_lua_line};
pub use openplaten_assets::IconSpec;
pub use runtime::{
    ConcurrencyPolicy, DEFAULT_ASYNC_TIMEOUT, DEFAULT_COMMAND_QUEUE_CAPACITY,
    DEFAULT_HANDLER_CONCURRENCY, DEFAULT_MAX_HANDLERS_PER_SCRIPT, DEFAULT_MAX_TIMERS_PER_SCRIPT,
    DEFAULT_MAX_UI_PATCHES_PER_SEC, DEFAULT_MAX_UI_PAYLOAD_BYTES, DEFAULT_MIN_TIMER_INTERVAL_MS,
    InvocationOutcome, LoadReport, LuaRuntimeConfig, LuaSupervisor, MAX_HANDLER_CONCURRENCY,
    MAX_HOTKEY_MODS, MAX_HOTKEY_TOTAL_BYTES, MAX_META_WIDGET_EVAL_BYTES, eval_meta_widget_lua,
};
pub use sandbox::{
    BudgetTracker, DEFAULT_HOOK_INSTRUCTION_INTERVAL, DEFAULT_MAX_CHUNK_BYTES,
    DEFAULT_MAX_MEMORY_BYTES, DEFAULT_MAX_PATTERN_LEN, DEFAULT_MAX_STRING_LEN,
    DEFAULT_MAX_SYNC_DURATION, DEFAULT_MAX_SYNC_INSTRUCTIONS, DEFAULT_MAX_TOTAL_INSTRUCTIONS,
    LUA_BYTECODE_PREFIX, LogSink, MAX_PATTERN_OPTIONAL_QUANTIFIERS, MAX_PATTERN_SUBJECT_LEN,
    MAX_PATTERN_UNBOUNDED_QUANTIFIERS, MAX_TABLE_OP_SPAN, SandboxConfig, check_lua_syntax,
    reject_binary_chunk, resolve_sandboxed_module_path,
};
pub use ui_builder::{
    DataBinding, FlexAlignCross, FlexAlignMain, IconPos, ImageFit, LAYOUT_FLAG_SCROLL_TEXT,
    LAYOUT_FLAG_SQUARE, LuaCompositeNode, LuaNodeKind, LuaWidgetTemplateDef,
    MAX_LUA_BINDING_KEY_LEN, MAX_TEMPLATE_COL_SPAN, MAX_TEMPLATE_DESC_LEN, MAX_TEMPLATE_ROW_SPAN,
    MAX_UI_BORDER_PX, MAX_UI_DEPTH, MAX_UI_GAP_PX, MAX_UI_GROW, MAX_UI_H_PX,
    MAX_UI_HEAP_BYTES_PER_INIT, MAX_UI_LINES, MAX_UI_NODES, MAX_UI_NODES_CONSTRUCTED_PER_INIT,
    MAX_UI_PAD_PX, MAX_UI_PAD_X_PX, MAX_UI_PAD_Y_PX, MAX_UI_RADIUS_PX, MAX_UI_RGB, MAX_UI_W_PX,
    MAX_WIDGET_TEMPLATES_PER_SCRIPT, TextAlign,
};
