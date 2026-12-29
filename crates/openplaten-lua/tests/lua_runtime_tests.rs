//! Comprehensive adversarial and functional tests for `openplaten-lua` (`docs/ARCHITECTURE.md` §6.2 & §6.3).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openplaten_agent::{AgentError, Capability};
use openplaten_lua::{
    BoxFuture, ExecRequest, ExecResponse, HostActionCmd, HttpPolicy, HttpRequestOpts, HttpResponse,
    InteractionMeta, LuaErrorCode, LuaHostBridge, LuaHostErr, LuaMediaSnapshot, LuaRuntimeConfig,
    LuaRuntimeError, LuaSupervisor, StateStoreConfig, UploadImageOpts, UploadedImageInfo,
};
use openplaten_protocol::OverlayShow;
use tokio::sync::Notify;

// ============================================================================
// Deterministic Mock Host Bridge
// ============================================================================

#[derive(Debug, Clone)]
struct RecordedHostCall {
    target_id: String,
    cmd: HostActionCmd,
}

#[derive(Debug, Clone)]
struct RecordedUiPatch {
    widget_id: String,
    patch: serde_json::Value,
}

#[derive(Default)]
struct MockBridgeState {
    host_calls: Vec<RecordedHostCall>,
    ui_patches: Vec<RecordedUiPatch>,
    toasts: Vec<(String, u32)>,
    tabs: Vec<String>,
    layers: Vec<serde_json::Value>,
    pops: Vec<String>,
    overlays: Vec<serde_json::Value>,
    modal_shows: Vec<(Option<String>, bool, OverlayShow)>,
    modal_dismisses: Vec<(Option<String>, bool, Option<String>)>,
    modal_show_err: Option<LuaHostErr>,
    http_calls: Vec<HttpRequestOpts>,
    upload_calls: Vec<UploadImageOpts>,
    media_snapshot: Option<LuaMediaSnapshot>,
    /// Per-target simulated delay.
    target_delays: HashMap<String, Duration>,
    /// Per-target canned result or error.
    target_results: HashMap<String, Result<serde_json::Value, LuaHostErr>>,
    /// Optional HTTP response override.
    http_response: Option<Result<HttpResponse, LuaHostErr>>,
}

struct MockLuaHostBridge {
    inner: Mutex<MockBridgeState>,
    /// Optional barrier triggered when a host call starts, plus release notify.
    on_call_started: Option<Arc<Notify>>,
    release_call: Option<Arc<Notify>>,
    in_flight: AtomicUsize,
    max_concurrent: AtomicUsize,
}

impl MockLuaHostBridge {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(MockBridgeState::default()),
            on_call_started: None,
            release_call: None,
            in_flight: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
        })
    }

    fn with_gate() -> (Arc<Self>, Arc<Notify>, Arc<Notify>) {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let bridge = Arc::new(Self {
            inner: Mutex::new(MockBridgeState::default()),
            on_call_started: Some(Arc::clone(&started)),
            release_call: Some(Arc::clone(&release)),
            in_flight: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
        });
        (bridge, started, release)
    }

    fn set_target_delay(&self, target: &str, delay: Duration) {
        self.inner
            .lock()
            .expect("lock")
            .target_delays
            .insert(target.to_owned(), delay);
    }

    fn set_target_result(&self, target: &str, res: Result<serde_json::Value, LuaHostErr>) {
        self.inner
            .lock()
            .expect("lock")
            .target_results
            .insert(target.to_owned(), res);
    }

    fn set_http_response(&self, res: Result<HttpResponse, LuaHostErr>) {
        self.inner.lock().expect("lock").http_response = Some(res);
    }

    fn host_calls(&self) -> Vec<RecordedHostCall> {
        self.inner.lock().expect("lock").host_calls.clone()
    }

    fn ui_patches(&self) -> Vec<RecordedUiPatch> {
        self.inner.lock().expect("lock").ui_patches.clone()
    }

    fn http_calls(&self) -> Vec<HttpRequestOpts> {
        self.inner.lock().expect("lock").http_calls.clone()
    }

    fn max_concurrent(&self) -> usize {
        self.max_concurrent.load(Ordering::SeqCst)
    }
}

impl LuaHostBridge for MockLuaHostBridge {
    fn host_action<'a>(
        &'a self,
        _ctx_meta: &'a InteractionMeta,
        target_id: &'a str,
        cmd: HostActionCmd,
    ) -> BoxFuture<'a, Result<serde_json::Value, LuaHostErr>> {
        Box::pin(async move {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(cur, Ordering::SeqCst);

            let (delay, canned) = {
                let mut g = self.inner.lock().expect("lock");
                g.host_calls.push(RecordedHostCall {
                    target_id: target_id.to_owned(),
                    cmd: cmd.clone(),
                });
                (
                    g.target_delays.get(target_id).copied(),
                    g.target_results.get(target_id).cloned(),
                )
            };

            if let Some(started) = &self.on_call_started {
                started.notify_one();
            }
            if let Some(release) = &self.release_call {
                release.notified().await;
            }
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }

            self.in_flight.fetch_sub(1, Ordering::SeqCst);

            if let Some(res) = canned {
                return res;
            }
            Ok(serde_json::json!({ "ok": true, "target": target_id }))
        })
    }

    fn ui_patch<'a>(
        &'a self,
        widget_id: &'a str,
        patch_json: serde_json::Value,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner
                .lock()
                .expect("lock")
                .ui_patches
                .push(RecordedUiPatch {
                    widget_id: widget_id.to_owned(),
                    patch: patch_json,
                });
            Ok(())
        })
    }

    fn ui_toast<'a>(
        &'a self,
        message: &'a str,
        duration_ms: u32,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner
                .lock()
                .expect("lock")
                .toasts
                .push((message.to_owned(), duration_ms));
            Ok(())
        })
    }

    fn ui_switch_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner
                .lock()
                .expect("lock")
                .tabs
                .push(tab_id.to_owned());
            Ok(())
        })
    }

    fn ui_push_layer(
        &self,
        layer_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner.lock().expect("lock").layers.push(layer_json);
            Ok(())
        })
    }

    fn ui_pop_layer<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner
                .lock()
                .expect("lock")
                .pops
                .push(tab_id.to_owned());
            Ok(())
        })
    }

    fn ui_push_overlay(
        &self,
        overlay_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner.lock().expect("lock").overlays.push(overlay_json);
            Ok(())
        })
    }

    fn show_overlay<'a>(
        &'a self,
        deck_id: Option<&'a str>,
        broadcast: bool,
        overlay: OverlayShow,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            let mut g = self.inner.lock().expect("lock");
            if let Some(err) = g.modal_show_err.clone() {
                return Err(err);
            }
            g.modal_shows
                .push((deck_id.map(str::to_owned), broadcast, overlay));
            Ok(())
        })
    }

    fn dismiss_overlay<'a>(
        &'a self,
        deck_id: Option<&'a str>,
        broadcast: bool,
        overlay_id: Option<String>,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner.lock().expect("lock").modal_dismisses.push((
                deck_id.map(str::to_owned),
                broadcast,
                overlay_id,
            ));
            Ok(())
        })
    }

    fn http_request(
        &self,
        opts: HttpRequestOpts,
    ) -> BoxFuture<'_, Result<HttpResponse, LuaHostErr>> {
        Box::pin(async move {
            let override_res = {
                let mut g = self.inner.lock().expect("lock");
                g.http_calls.push(opts);
                g.http_response.clone()
            };
            if let Some(res) = override_res {
                return res;
            }
            Ok(HttpResponse {
                status: 200,
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "application/json".to_owned(),
                )]),
                body: r#"{"ok":true}"#.to_owned(),
            })
        })
    }

    fn upload_image(
        &self,
        opts: UploadImageOpts,
    ) -> BoxFuture<'_, Result<UploadedImageInfo, LuaHostErr>> {
        Box::pin(async move {
            let w = opts.width.unwrap_or(96);
            let h = opts.height.unwrap_or(96);
            self.inner.lock().expect("lock").upload_calls.push(opts);
            Ok(UploadedImageInfo {
                hash16: "0123456789abcdef0123456789abcdef".to_owned(),
                width: w,
                height: h,
                byte_len: usize::from(w) * usize::from(h) * 2 + 12,
            })
        })
    }

    fn get_media(&self) -> BoxFuture<'_, Result<Option<LuaMediaSnapshot>, LuaHostErr>> {
        let snap = self.inner.lock().expect("lock").media_snapshot.clone();
        Box::pin(async move { Ok(snap) })
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("openplaten-lua-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("lib")).expect("create temp scripts/lib dir");
        Self { path: dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ============================================================================
// 1. Allowlist Sandbox, Text-Only `load`, and Canonicalized `require`
// ============================================================================

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sandbox_blocks_dangerous_globals_binary_load_and_path_escaping_require() {
    let temp = TempDirGuard::new("sandbox");
    // Legitimate library inside `<scripts_dir>/lib/helpers.lua`.
    std::fs::write(
        temp.path.join("lib").join("helpers.lua"),
        "return { double = function(x) return x * 2 end }",
    )
    .expect("write helper");
    // Secret file outside `lib/` that must NOT be loadable via `..`.
    std::fs::write(temp.path.join("escape.lua"), "return 'pwned'").expect("write escape");
    // Binary bytecode file inside `lib/` that must be rejected.
    std::fs::write(
        temp.path.join("lib").join("evil_bin.lua"),
        b"\x1bLua\x54\x00\x19\x93\r\n\x1a\n",
    )
    .expect("write binary lib");

    let logs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let logs_clone = Arc::clone(&logs);

    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(temp.path.clone());
    cfg.sandbox.log_sink = Some(Arc::new(move |sid, msg| {
        logs_clone
            .lock()
            .expect("lock")
            .push((sid.to_owned(), msg.to_owned()));
    }));

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, bridge).expect("spawn supervisor");

    let script = r#"
        local helpers = require("helpers")

        return {
            audit = function(ctx)
                print("audit-log", 123)

                -- Blocked globals must be nil
                assert(io == nil, "io must be nil")
                assert(debug == nil, "debug must be nil")
                assert(collectgarbage == nil, "collectgarbage must be nil")
                assert(dofile == nil, "dofile must be nil")
                assert(loadfile == nil, "loadfile must be nil")
                assert(package == nil, "package must be nil")

                -- Blocked os.* must be nil, safe os.* must work
                assert(os.execute == nil, "os.execute must be nil")
                assert(os.getenv == nil, "os.getenv must be nil")
                assert(os.exit == nil, "os.exit must be nil")
                assert(os.remove == nil, "os.remove must be nil")
                assert(os.rename == nil, "os.rename must be nil")
                assert(os.tmpname == nil, "os.tmpname must be nil")
                assert(type(os.time()) == "number", "os.time should work")
                assert(type(os.clock()) == "number", "os.clock should work")
                assert(type(os.date("%Y")) == "string", "os.date should work")

                -- string.dump and string metatable tampering must be blocked
                assert(string.dump == nil, "string.dump must be nil")
                assert(("abc").dump == nil, "string method dump must be nil")
                assert(getmetatable("") == "protected", "string metatable must be protected")

                -- Bounded string.rep and string.format
                local rep_ok = pcall(string.rep, "a", 1000000)
                assert(not rep_ok, "giant string.rep must fail")
                local fmt_ok = pcall(string.format, "%999999s", "a")
                assert(not fmt_ok, "giant string.format must fail")

                -- Text-only load: valid text succeeds, binary chunk & binary modes fail
                local f_ok, f_err = load("return 20 + 22", "ok", "t")
                assert(f_ok and f_ok() == 42, "text load must work: " .. tostring(f_err))

                local b1, e1 = load("\x1bLua\x54\x00")
                assert(b1 == nil and type(e1) == "string", "binary chunk must be rejected")

                local b2, e2 = load("return 1", "x", "b")
                assert(b2 == nil and type(e2) == "string", "mode 'b' must be rejected")

                local b3, e3 = load("return 1", "x", "bt")
                assert(b3 == nil and type(e3) == "string", "mode 'bt' must be rejected")

                -- Canonicalized require: escaping paths and binary libs must fail
                local r1 = pcall(require, "../escape")
                assert(not r1, "require('../escape') must fail")
                local r2 = pcall(require, "..\\escape")
                assert(not r2, "require('..\\escape') must fail")
                local r3 = pcall(require, "/etc/passwd")
                assert(not r3, "absolute require must fail")
                local r4 = pcall(require, "evil_bin")
                assert(not r4, "binary module in lib/ must fail")
                local r5 = pcall(require, "helpers\0evil")
                assert(not r5, "null byte in require must fail")

                return { doubled = helpers.double(21) }
            end
        }
    "#;

    let report = sup
        .load_or_reload_script("sandbox_test", script)
        .await
        .expect("load sandbox test script");
    assert_eq!(report.generation, 1);
    assert_eq!(report.dependencies.len(), 1);

    let deps = sup
        .scripts_depending_on(&temp.path.join("lib").join("helpers.lua"))
        .await
        .expect("query dependents");
    assert_eq!(deps, vec!["sandbox_test".to_owned()]);

    let outcome = sup
        .invoke_widget_event(
            "sandbox_test",
            "audit",
            InteractionMeta::new("deck-1", "gaming-pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke audit");

    assert!(outcome.is_ok(), "unexpected error: {:?}", outcome.error);
    assert_eq!(outcome.value, Some(serde_json::json!({ "doubled": 42 })));

    let recorded_logs = logs.lock().expect("lock").clone();
    assert!(
        recorded_logs
            .iter()
            .any(|(sid, msg)| sid == "sandbox_test" && msg == "audit-log\t123"),
        "expected redirected print log, got: {recorded_logs:?}"
    );

    // Direct binary bytecode submission to `load_or_reload_script` must also fail.
    let bin_err = sup
        .load_or_reload_script("evil_chunk", "\x1bLua\x54\x00")
        .await
        .expect_err("binary script must fail");
    assert!(matches!(bin_err, LuaRuntimeError::CompileError { .. }));

    sup.shutdown().await;
}

// ============================================================================
// 2. Sticky Budget Enforcement Across Coroutines & Nested `pcall`/`xpcall`
// ============================================================================

#[tokio::test]
async fn sticky_budget_kills_pcall_and_coroutine_infinite_loops_without_blocking_other_scripts() {
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.max_sync_duration = Duration::from_millis(30);
    cfg.sandbox.max_sync_instructions = 200_000;
    cfg.sandbox.hook_instruction_interval = 10_000;

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, bridge).expect("spawn supervisor");

    let evil_script = r"
        return {
            pcall_spin = function(ctx)
                while true do
                    pcall(function()
                        while true do end
                    end)
                end
            end,
            xpcall_spin = function(ctx)
                while true do
                    xpcall(function()
                        while true do end
                    end, function(e)
                        return e
                    end)
                end
            end,
            coro_spin = function(ctx)
                while true do
                    local co = coroutine.create(function()
                        while true do end
                    end)
                    coroutine.resume(co)
                end
            end,
        }
    ";

    let good_script = r#"
        return {
            ping = function(ctx)
                return { status = "alive" }
            end
        }
    "#;

    sup.load_or_reload_script("evil", evil_script)
        .await
        .expect("load evil");
    sup.load_or_reload_script("good", good_script)
        .await
        .expect("load good");

    for handler in ["pcall_spin", "xpcall_spin", "coro_spin"] {
        let start = Instant::now();
        let outcome = sup
            .invoke_widget_event(
                "evil",
                handler,
                InteractionMeta::new("deck-1", "pc", 1),
                serde_json::Value::Null,
            )
            .await
            .expect("invoke evil handler");
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "handler `{handler}` took too long ({elapsed:?}) to terminate"
        );
        let err = outcome
            .error
            .expect("runaway handler must return BudgetExceeded error");
        assert_eq!(
            err.code,
            LuaErrorCode::BudgetExceeded,
            "handler `{handler}` returned wrong error: {err:?}"
        );
    }

    // Unrelated script remains immediately responsive after runaway script termination.
    let good_res = sup
        .invoke_widget_event(
            "good",
            "ping",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("good script must still work");
    assert_eq!(
        good_res.value,
        Some(serde_json::json!({ "status": "alive" }))
    );

    // Runaway top-level init is also aborted cleanly without poisoning the supervisor.
    let init_err = sup
        .load_or_reload_script(
            "good",
            "while true do pcall(function() while true do end end) end",
        )
        .await
        .expect_err("runaway init must fail");
    assert!(
        matches!(init_err, LuaRuntimeError::BudgetExceeded { .. }),
        "expected BudgetExceeded, got {init_err:?}"
    );
    // Previous working generation of `good` survived!
    assert_eq!(sup.script_generation("good").await.expect("gen"), Some(1));

    sup.shutdown().await;
}

#[tokio::test]
async fn memory_limit_stops_allocation_bomb_cleanly() {
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.max_memory_bytes = 512 * 1024; // 512 KiB strict cap for fast test
    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, bridge).expect("spawn supervisor");

    let script = r#"
        return {
            oom = function(ctx)
                local t = {}
                for i = 1, 1000000 do
                    t[i] = string.rep("x", 1024)
                end
                return #t
            end
        }
    "#;
    sup.load_or_reload_script("mem_bomb", script)
        .await
        .expect("load script");

    let outcome = sup
        .invoke_widget_event(
            "mem_bomb",
            "oom",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke oom");
    assert!(outcome.error.is_some(), "OOM script must error");
    assert_eq!(
        outcome.error.as_ref().expect("err").code,
        LuaErrorCode::BudgetExceeded
    );

    sup.shutdown().await;
}

// ============================================================================
// 3. Concurrent Async Execution Across Scripts (No Serialization Behind Slow RPC)
// ============================================================================

#[tokio::test]
async fn async_host_and_ui_calls_run_concurrently_across_scripts_without_serializing() {
    let mut cfg = LuaRuntimeConfig::default();
    // Sync slice budget is 30ms, while slow RPC takes 220ms — proves async wait is NOT
    // miscounted against sync CPU budget!
    cfg.sandbox.max_sync_duration = Duration::from_millis(30);

    let bridge = MockLuaHostBridge::new();
    bridge.set_target_delay("gaming-pc", Duration::from_millis(220));
    bridge.set_target_delay("work-mac", Duration::from_millis(15));
    bridge.set_target_result(
        "work-mac",
        Ok(serde_json::json!({ "cpu": 42, "host": "work-mac" })),
    );

    let sup = LuaSupervisor::spawn(cfg, Arc::clone(&bridge) as Arc<dyn LuaHostBridge>)
        .expect("spawn supervisor");

    let slow_script = r#"
        deck:on("press", function(ctx)
            local ok, err = ctx:host("gaming-pc"):hotkey("ctrl+shift+m")
            if err then return nil, err end
            local uok, uerr = ctx:ui():patch("btn_mute", { active = true, label = "Muted" })
            if uerr then return nil, uerr end
            return { done = "slow" }
        end)
    "#;

    let fast_script = r#"
        deck:on("press", function(ctx)
            local stats, err = ctx:host("work-mac"):stats()
            if err then return nil, err end
            local uok, uerr = ctx:ui():patch("cpu_gauge", { value = stats.cpu })
            if uerr then return nil, uerr end
            return { done = "fast", cpu = stats.cpu }
        end)
    "#;

    sup.load_or_reload_script("slow_s", slow_script)
        .await
        .expect("load slow");
    sup.load_or_reload_script("fast_s", fast_script)
        .await
        .expect("load fast");

    let meta_slow = InteractionMeta::new("deck-1", "gaming-pc", 5);
    let meta_fast = InteractionMeta::new("deck-1", "work-mac", 5);

    let start = Instant::now();
    let slow_fut = async {
        let res = sup
            .invoke_widget_event("slow_s", "press", meta_slow, serde_json::Value::Null)
            .await;
        (res, start.elapsed())
    };
    let fast_fut = async {
        // Start slightly after slow_fut so slow_fut definitely enters its RPC first.
        tokio::time::sleep(Duration::from_millis(15)).await;
        let res = sup
            .invoke_widget_event("fast_s", "press", meta_fast, serde_json::Value::Null)
            .await;
        (res, start.elapsed())
    };

    let ((slow_res, slow_done_at), (fast_res, fast_done_at)) = tokio::join!(slow_fut, fast_fut);

    let slow_outcome = slow_res.expect("slow invoke");
    let fast_outcome = fast_res.expect("fast invoke");

    assert!(slow_outcome.is_ok(), "slow err: {:?}", slow_outcome.error);
    assert!(fast_outcome.is_ok(), "fast err: {:?}", fast_outcome.error);
    assert_eq!(
        slow_outcome.value,
        Some(serde_json::json!({ "done": "slow" }))
    );
    assert_eq!(
        fast_outcome.value,
        Some(serde_json::json!({ "done": "fast", "cpu": 42 }))
    );

    // Fast script MUST finish well before the 220ms slow script completes!
    assert!(
        fast_done_at + Duration::from_millis(50) < slow_done_at,
        "fast script ({fast_done_at:?}) serialized behind slow script ({slow_done_at:?})!"
    );

    let calls = bridge.host_calls();
    assert!(calls.iter().any(|c| {
        c.target_id == "gaming-pc"
            && c.cmd
                == HostActionCmd::Hotkey {
                    key: "m".to_owned(),
                    mods: vec!["ctrl".to_owned(), "shift".to_owned()],
                }
    }));

    let patches = bridge.ui_patches();
    assert!(
        patches
            .iter()
            .any(|p| p.widget_id == "btn_mute" && p.patch["active"] == serde_json::json!(true))
    );
    assert!(
        patches
            .iter()
            .any(|p| p.widget_id == "cpu_gauge" && p.patch["value"] == serde_json::json!(42))
    );

    sup.shutdown().await;
}

// ============================================================================
// 4. Transactional Hot-Reload, Staging Guard, State Persistence & Stale Drop
// ============================================================================

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn transactional_hot_reload_preserves_state_and_cancels_obsolete_inflight_rpc() {
    let (bridge, rpc_started, rpc_release) = MockLuaHostBridge::with_gate();
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    // 1. Load Generation 1.
    let gen1 = r#"
        deck:on("seed", function(ctx)
            local ver, err = ctx:state():set("counter", 41)
            if err then return nil, err end
            return { version = ver }
        end)

        deck:on("slow_mutate", function(ctx)
            local res, err = ctx:host("gaming-pc"):stats()
            if err then return nil, err end
            -- Must NEVER execute after gen 2 supersedes gen 1!
            ctx:state():set("stale_write", "corrupted")
            ctx:ui():patch("stale_widget", { text = "bad" })
            return res
        end)
    "#;
    let r1 = sup
        .load_or_reload_script("counter_script", gen1)
        .await
        .expect("load gen 1");
    assert_eq!(r1.generation, 1);

    // Seed Rust-owned `deck.state` via gen 1.
    let seed_out = sup
        .invoke_widget_event(
            "counter_script",
            "seed",
            InteractionMeta::new("deck-1", "gaming-pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("seed");
    assert!(seed_out.is_ok());

    // 2. Broken syntax reload -> fails with structured line number, keeps gen 1 live!
    let syntax_err = sup
        .load_or_reload_script("counter_script", "local x = 1\nlocal y = (\n")
        .await
        .expect_err("syntax error must fail");
    match syntax_err {
        LuaRuntimeError::CompileError { line, .. } => {
            assert!(line.is_some(), "compile error should include line number");
        }
        other => panic!("expected CompileError, got {other:?}"),
    }
    assert_eq!(
        sup.script_generation("counter_script").await.expect("gen"),
        Some(1)
    );

    // 3. Staging side-effect reload (`ctx:host()` / `ctx:ui()` during top-level init) -> fails,
    //    emits zero side effects, keeps gen 1 live!
    let staging_host_err = sup
        .load_or_reload_script("counter_script", "ctx:host('gaming-pc'):stats()\nreturn {}")
        .await
        .expect_err("ctx:host during init must fail");
    assert!(matches!(
        staging_host_err,
        LuaRuntimeError::InitError { .. }
    ));

    let staging_ui_err = sup
        .load_or_reload_script(
            "counter_script",
            "ctx:ui():patch('w', { text = 'x' })\nreturn {}",
        )
        .await
        .expect_err("ctx:ui during init must fail");
    assert!(matches!(staging_ui_err, LuaRuntimeError::InitError { .. }));
    assert!(bridge.ui_patches().is_empty());

    // 4. Start an in-flight RPC on gen 1 and wait until the mock bridge receives it,
    //    then hot-reload gen 2 while gen 1's RPC is still in-flight!
    let gen2 = r#"
        deck:on("read_and_inc", function(ctx)
            local cur = deck.state:get("counter") or 0
            local next_val = cur + 1
            local ver, err = deck.state:set("counter", next_val)
            if err then return nil, err end
            return { counter = next_val, version = ver }
        end)
    "#;

    let (inflight_res, reload_res) = tokio::join!(
        sup.invoke_widget_event(
            "counter_script",
            "slow_mutate",
            InteractionMeta::new("deck-1", "gaming-pc", 1),
            serde_json::Value::Null,
        ),
        async {
            rpc_started.notified().await;
            let report = sup
                .load_or_reload_script("counter_script", gen2)
                .await
                .expect("hot reload gen 2");
            // Release the mock bridge RPC AFTER gen 2 has been published!
            rpc_release.notify_waiters();
            report
        }
    );

    assert!(reload_res.generation > 1);

    // Gen 1's in-flight invocation MUST have been cancelled cleanly.
    let inflight_outcome = inflight_res.expect("inflight returns outcome");
    assert_eq!(
        inflight_outcome.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::Cancelled)
    );

    // Give any stray work a brief moment to settle, then verify ZERO stale UI/state mutations!
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        bridge.ui_patches().is_empty(),
        "superseded generation must not emit UI patches!"
    );
    assert!(
        sup.state_store()
            .get("counter_script", "stale_write")
            .is_none(),
        "superseded generation must not mutate StateStore!"
    );

    // Gen 2 reads `counter == 41` preserved across VM reload and increments to `42`.
    let g2_out = sup
        .invoke_widget_event(
            "counter_script",
            "read_and_inc",
            InteractionMeta::new("deck-1", "gaming-pc", 2),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke gen 2");
    assert!(g2_out.is_ok(), "gen 2 error: {:?}", g2_out.error);
    assert_eq!(
        g2_out.value,
        Some(serde_json::json!({ "counter": 42, "version": 2 }))
    );

    sup.shutdown().await;
}

// ============================================================================
// 5. Concurrency Policies (`DropIfRunning`, `ReplacePending`, `QueueOne`, `Bounded`)
// ============================================================================

#[tokio::test]
async fn concurrency_policy_drop_if_running_prevents_event_and_timer_pileup() {
    let (bridge, rpc_started, rpc_release) = MockLuaHostBridge::with_gate();
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let script = r#"
        deck:on("slow_btn", { concurrency = "drop_if_running" }, function(ctx)
            local res, err = ctx:host("pc"):stats()
            if err then return nil, err end
            return { ok = true }
        end)
    "#;
    sup.load_or_reload_script("policy_test", script)
        .await
        .expect("load script");

    let meta1 = InteractionMeta::new("deck-1", "pc", 1);
    let meta2 = InteractionMeta::new("deck-1", "pc", 1);

    let (first_res, second_res) = tokio::join!(
        sup.invoke_widget_event("policy_test", "slow_btn", meta1, serde_json::Value::Null),
        async {
            rpc_started.notified().await;
            let dropped = sup
                .invoke_widget_event("policy_test", "slow_btn", meta2, serde_json::Value::Null)
                .await;
            rpc_release.notify_waiters();
            dropped
        }
    );

    assert!(first_res.expect("first invoke").is_ok());
    assert!(
        matches!(second_res, Err(LuaRuntimeError::DroppedByPolicy { .. })),
        "second concurrent call must be DroppedByPolicy, got: {second_res:?}"
    );
    assert_eq!(bridge.max_concurrent(), 1);

    // After first finishes, a third invocation succeeds cleanly.
    let bridge2 = MockLuaHostBridge::new();
    bridge2.set_target_delay("pc", Duration::from_millis(120));
    let cfg2 = LuaRuntimeConfig {
        min_timer_interval_ms: 20,
        ..LuaRuntimeConfig::default()
    };
    let sup2 = LuaSupervisor::spawn(cfg2, Arc::clone(&bridge2) as Arc<dyn LuaHostBridge>)
        .expect("spawn timer supervisor");

    // Periodic timer firing every 25ms whose handler takes 120ms: default `DropIfRunning`
    // must guarantee `max_concurrent() == 1` (zero timer pile-up!).
    let timer_script = r#"
        deck:every(25, { name = "poll_stats", concurrency = "drop_if_running" }, function(ctx)
            ctx:host("pc"):stats()
        end)
    "#;
    sup2.load_or_reload_script("timer_s", timer_script)
        .await
        .expect("load timer script");

    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(
        bridge2.max_concurrent(),
        1,
        "timer with DropIfRunning must never overlap!"
    );
    assert!(
        !bridge2.host_calls().is_empty(),
        "timer should have fired at least once"
    );

    sup.shutdown().await;
    sup2.shutdown().await;
}

#[tokio::test]
async fn concurrency_policy_replace_pending_and_queue_one_behave_deterministically() {
    let bridge = MockLuaHostBridge::new();
    bridge.set_target_delay("pc", Duration::from_millis(60));
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let script = r#"
        deck:on("replace_h", { concurrency = "replace_pending" }, function(ctx, args)
            ctx:host("pc"):stats()
            return { seq = args.seq }
        end)

        deck:on("queue_h", { concurrency = "queue_one" }, function(ctx, args)
            ctx:host("pc"):stats()
            return { seq = args.seq }
        end)
    "#;
    sup.load_or_reload_script("q_test", script)
        .await
        .expect("load script");

    // ReplacePending: 1 runs, 2 enters pending, 3 replaces 2 (so 2 is dropped, 1 and 3 succeed).
    let (r1, r2, r3) = tokio::join!(
        sup.invoke_widget_event(
            "q_test",
            "replace_h",
            InteractionMeta::new("d", "pc", 1),
            serde_json::json!({ "seq": 1 }),
        ),
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            sup.invoke_widget_event(
                "q_test",
                "replace_h",
                InteractionMeta::new("d", "pc", 1),
                serde_json::json!({ "seq": 2 }),
            )
            .await
        },
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            sup.invoke_widget_event(
                "q_test",
                "replace_h",
                InteractionMeta::new("d", "pc", 1),
                serde_json::json!({ "seq": 3 }),
            )
            .await
        }
    );
    assert_eq!(r1.expect("r1").value, Some(serde_json::json!({ "seq": 1 })));
    assert!(matches!(r2, Err(LuaRuntimeError::DroppedByPolicy { .. })));
    assert_eq!(r3.expect("r3").value, Some(serde_json::json!({ "seq": 3 })));

    // QueueOne: 1 runs, 2 queues, 3 is dropped.
    let (q1, q2, q3) = tokio::join!(
        sup.invoke_widget_event(
            "q_test",
            "queue_h",
            InteractionMeta::new("d", "pc", 1),
            serde_json::json!({ "seq": 1 }),
        ),
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            sup.invoke_widget_event(
                "q_test",
                "queue_h",
                InteractionMeta::new("d", "pc", 1),
                serde_json::json!({ "seq": 2 }),
            )
            .await
        },
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            sup.invoke_widget_event(
                "q_test",
                "queue_h",
                InteractionMeta::new("d", "pc", 1),
                serde_json::json!({ "seq": 3 }),
            )
            .await
        }
    );
    assert_eq!(q1.expect("q1").value, Some(serde_json::json!({ "seq": 1 })));
    assert_eq!(q2.expect("q2").value, Some(serde_json::json!({ "seq": 2 })));
    assert!(matches!(q3, Err(LuaRuntimeError::DroppedByPolicy { .. })));

    sup.shutdown().await;
}

// ============================================================================
// 6. Uniform `(nil, err)` Taxonomy, HTTP SSRF, Cyclic State, and Rate Limits
// ============================================================================

#[tokio::test]
async fn uniform_nil_err_taxonomy_for_host_offline_and_permission_denied() {
    let bridge = MockLuaHostBridge::new();
    bridge.set_target_result("offline-pc", Err(LuaHostErr::from(AgentError::HostOffline)));
    bridge.set_target_result(
        "locked-pc",
        Err(LuaHostErr::from(AgentError::PermissionDenied {
            capability: Capability::ArbitraryKeyboard,
            reason: "disabled by local policy".to_owned(),
        })),
    );

    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let script = r#"
        return {
            try_offline = function(ctx)
                local res, err = ctx:host("offline-pc"):stats()
                assert(res == nil, "result must be nil on error")
                assert(type(err) == "table" and err.code == "host_offline", "expected host_offline")
                return res, err
            end,
            try_denied = function(ctx)
                local res, err = ctx:host("locked-pc"):hotkey("ctrl+alt+del")
                assert(res == nil, "result must be nil on error")
                assert(type(err) == "table" and err.code == "permission_denied", "expected permission_denied")
                return res, err
            end,
        }
    "#;

    sup.load_or_reload_script("err_test", script)
        .await
        .expect("load script");

    let off = sup
        .invoke_widget_event(
            "err_test",
            "try_offline",
            InteractionMeta::new("deck-1", "offline-pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke offline");
    assert!(off.value.is_none());
    assert_eq!(
        off.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::HostOffline)
    );

    let denied = sup
        .invoke_widget_event(
            "err_test",
            "try_denied",
            InteractionMeta::new("deck-1", "locked-pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke denied");
    assert!(denied.value.is_none());
    assert_eq!(
        denied.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::PermissionDenied)
    );

    sup.shutdown().await;
}

#[tokio::test]
async fn http_ssrf_and_response_size_and_state_bounds_and_patch_rate_limit() {
    let cfg = LuaRuntimeConfig {
        http_policy: HttpPolicy {
            allow_private_networks: false,
            max_response_bytes: 32,
            ..HttpPolicy::default()
        },
        state_config: StateStoreConfig {
            max_entries_per_scope: 2,
            max_value_bytes: 64,
            ..StateStoreConfig::default()
        },
        max_ui_patches_per_sec: 3,
        ..LuaRuntimeConfig::default()
    };

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, Arc::clone(&bridge) as Arc<dyn LuaHostBridge>)
        .expect("spawn supervisor");

    let script = r#"
        return {
            test_security = function(ctx)
                -- SSRF targets must be rejected before reaching the bridge
                local r1, e1 = ctx:http():get("http://127.0.0.1:4170/api/v1/secrets")
                assert(r1 == nil and e1.code == "permission_denied", "loopback must be blocked")

                local r2, e2 = ctx:http():get("http://169.254.169.254/latest/meta-data/")
                assert(r2 == nil and e2.code == "permission_denied", "metadata IP must be blocked")

                local r3, e3 = ctx:http():get("http://[::ffff:127.0.0.1]/admin")
                assert(r3 == nil and e3.code == "permission_denied", "IPv4-mapped loopback must be blocked")

                local r4, e4 = ctx:http():get("file:///etc/passwd")
                assert(r4 == nil and e4.code == "permission_denied", "file:// scheme must be blocked")

                -- Public URL works when response fits limit
                local ok_resp, ok_err = ctx:http():get("https://api.example.com/status")
                assert(ok_resp and ok_resp.status == 200 and ok_err == nil, "public GET should work")

                -- Cyclic table rejected safely (no stack overflow)
                local cyc = {}
                cyc.self = cyc
                local _, cyc_err = ctx:state():set("bad", cyc)
                assert(cyc_err and cyc_err.code == "script_error", "cyclic table must fail cleanly")

                -- StateStore max_entries_per_scope = 2 and max_value_bytes = 64
                assert(ctx:state():set("k1", "v1"))
                assert(ctx:state():set("k2", "v2"))
                local _, cap_err = ctx:state():set("k3", "v3")
                assert(cap_err and cap_err.code == "budget_exceeded", "max entries must be enforced")

                local _, big_err = ctx:state():set("k1", string.rep("A", 128))
                assert(big_err and big_err.code == "budget_exceeded", "max value bytes must be enforced")

                -- UI patch rate limit (3/sec): 4th patch must return budget_exceeded
                assert(ctx:ui():patch("w1", { text = "1" }))
                assert(ctx:ui():patch("w1", { text = "2" }))
                assert(ctx:ui():patch("w1", { text = "3" }))
                local p4, p4_err = ctx:ui():patch("w1", { text = "4" })
                assert(p4 == nil and p4_err.code == "budget_exceeded", "UI patch rate limit must trigger")

                return { passed = true }
            end
        }
    "#;

    sup.load_or_reload_script("sec", script)
        .await
        .expect("load sec");

    let out = sup
        .invoke_widget_event(
            "sec",
            "test_security",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke sec");
    assert!(out.is_ok(), "security test failed: {:?}", out.error);
    assert_eq!(out.value, Some(serde_json::json!({ "passed": true })));
    // Only the 1 legitimate public HTTP request should have reached the bridge!
    assert_eq!(bridge.http_calls().len(), 1);

    // Oversized HTTP response body from bridge is rejected with `budget_exceeded`.
    bridge.set_http_response(Ok(HttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: "x".repeat(128),
    }));
    sup.load_or_reload_script(
        "big_http",
        r#"return { go = function(ctx) return ctx:http():get("https://api.example.com/big") end }"#,
    )
    .await
    .expect("load big_http");

    let big_out = sup
        .invoke_widget_event(
            "big_http",
            "go",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke big_http");
    assert_eq!(
        big_out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::BudgetExceeded)
    );

    sup.shutdown().await;
}

#[tokio::test]
async fn async_timeout_cancels_hung_handler() {
    let cfg = LuaRuntimeConfig {
        async_timeout: Duration::from_millis(80),
        ..LuaRuntimeConfig::default()
    };

    let bridge = MockLuaHostBridge::new();
    bridge.set_target_delay("slow-pc", Duration::from_secs(5));

    let sup = LuaSupervisor::spawn(cfg, Arc::clone(&bridge) as Arc<dyn LuaHostBridge>)
        .expect("spawn supervisor");

    sup.load_or_reload_script(
        "hang",
        r#"return { run = function(ctx) return ctx:host("slow-pc"):stats() end }"#,
    )
    .await
    .expect("load hang");

    let start = Instant::now();
    let out = sup
        .invoke_widget_event(
            "hang",
            "run",
            InteractionMeta::new("deck-1", "slow-pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke hang");
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(
        out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::Timeout)
    );

    sup.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn pcall_preserves_async_yieldability_and_full_ui_host_api_works() {
    let bridge = MockLuaHostBridge::new();
    bridge.set_target_delay("gaming-pc", Duration::from_millis(10));
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let script = r#"
        deck:on("full_api", { concurrency = { bounded = 2 } }, function(ctx, args)
            -- Verify pcall can yield across async host RPC!
            local pcall_ok, stats, err = pcall(function()
                return ctx:host("active"):stats()
            end)
            assert(pcall_ok, "pcall must yield cleanly across async host call")
            assert(err == nil and stats.target == "gaming-pc", "active target must resolve from ctx meta")

            assert(ctx:host("gaming-pc"):type("hello"))
            assert(ctx:host("gaming-pc"):launch("obs"))
            assert(ctx:host("gaming-pc"):media("play_pause"))
            assert(ctx:host("gaming-pc"):volume_set(0.75, "master"))
            assert(ctx:host("gaming-pc"):audio_outputs())

            local bad_vol, vol_err = ctx:host("gaming-pc"):volume_set(1.5)
            assert(bad_vol == nil and vol_err.code == "script_error")

            assert(ctx:ui():toast("Saved!", 1500))
            assert(ctx:ui():switch_tab("media"))
            assert(ctx:ui():push_layer({ id = "folder_1", title = "Audio" }))
            assert(ctx:ui():pop_layer("media"))
            assert(ctx:ui():push_overlay({ id = "modal_1", kind = "sheet" }))

            local meta = ctx:meta()
            assert(meta.deck_id == "deck-42" and meta.scene_revision == 9)
            return { arg = args.n, active = meta.active_target_id }
        end)
    "#;

    sup.load_or_reload_script("full", script)
        .await
        .expect("load full");

    let out = sup
        .invoke_widget_event(
            "full",
            "full_api",
            InteractionMeta::new("deck-42", "gaming-pc", 9),
            serde_json::json!({ "n": 7 }),
        )
        .await
        .expect("invoke full_api");
    assert!(out.is_ok(), "unexpected error: {:?}", out.error);
    assert_eq!(
        out.value,
        Some(serde_json::json!({ "arg": 7, "active": "gaming-pc" }))
    );

    // Bounded(2): 2 concurrent calls run while a 3rd is dropped.
    let (gate_bridge, started, release) = MockLuaHostBridge::with_gate();
    let sup2 = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&gate_bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn sup2");
    sup2.load_or_reload_script(
        "bounded",
        r#"
            deck:on("go", { concurrency = { bounded = 2 } }, function(ctx)
                ctx:host("pc"):stats()
                return true
            end)
        "#,
    )
    .await
    .expect("load bounded");

    let (b1, b2, b3) = tokio::join!(
        sup2.invoke_widget_event(
            "bounded",
            "go",
            InteractionMeta::new("d", "pc", 1),
            serde_json::Value::Null,
        ),
        sup2.invoke_widget_event(
            "bounded",
            "go",
            InteractionMeta::new("d", "pc", 1),
            serde_json::Value::Null,
        ),
        async {
            started.notified().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let third = sup2
                .invoke_widget_event(
                    "bounded",
                    "go",
                    InteractionMeta::new("d", "pc", 1),
                    serde_json::Value::Null,
                )
                .await;
            release.notify_waiters();
            third
        }
    );
    assert!(b1.expect("b1").is_ok());
    assert!(b2.expect("b2").is_ok());
    assert!(matches!(b3, Err(LuaRuntimeError::DroppedByPolicy { .. })));

    // Unload removes script and makes subsequent invokes fail with ScriptNotFound.
    assert!(sup2.unload_script("bounded").await.expect("unload"));
    assert!(!sup2.unload_script("bounded").await.expect("unload twice"));
    let missing = sup2
        .invoke_widget_event(
            "bounded",
            "go",
            InteractionMeta::new("d", "pc", 1),
            serde_json::Value::Null,
        )
        .await;
    assert!(matches!(
        missing,
        Err(LuaRuntimeError::ScriptNotFound { .. })
    ));

    sup.shutdown().await;
    sup2.shutdown().await;
}

#[test]
#[allow(clippy::too_many_lines)]
fn http_policy_ssrf_and_allowlist_edge_cases() {
    use std::net::IpAddr;

    let policy = HttpPolicy::default();

    let blocked_urls = [
        "http://localhost/api",
        "http://sub.localhost/api",
        "http://127.0.0.1/api",
        "http://127.1:4170/",
        "http://0177.0.0.1/",
        "http://0x7f.0.0.1/",
        "http://127.0.0.1\\foo",
        "http://10.0.0.1/api",
        "http://172.16.0.5/api",
        "http://192.168.1.1/api",
        "http://192.0.0.1/api",
        "http://198.18.0.1/api",
        "http://240.0.0.1/api",
        "http://100.64.0.1/api",
        "http://169.254.169.254/latest/meta-data",
        "http://[::1]/api",
        "http://[::1%25lo0]/",
        "http://[fe80::1]/api",
        "http://[fec0::1]/api",
        "http://[fc00::1]/api",
        "http://[::ffff:127.0.0.1]/api",
        "http://[::ffff:8.8.8.8]/api",
        "http://[64:ff9b::8.8.8.8]/api",
        "http://[2002:0808:0808::1]/api",
        "http://[2001:0000:4136:e378::1]/api",
        "http://[2001:db8::1]/api",
        "http://2130706433/api",
        "http://0x7f000001/api",
        "https://user:pass@example.com/api",
        "gopher://example.com/",
    ];
    for url in blocked_urls {
        let res = policy.validate_request(HttpRequestOpts {
            method: "GET".to_owned(),
            url: url.to_owned(),
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: None,
            max_response_bytes: None,
            follow_redirects: false,
        });
        assert!(
            res.is_err(),
            "URL `{url}` should have been blocked by SSRF policy"
        );
    }

    // Redirects are blocked by default.
    assert!(
        policy
            .validate_request(HttpRequestOpts {
                method: "GET".to_owned(),
                url: "https://api.example.com/status".to_owned(),
                headers: BTreeMap::new(),
                body: None,
                timeout_ms: None,
                max_response_bytes: None,
                follow_redirects: true,
            })
            .is_err()
    );

    // DNS-resolved IP validation (`validate_ip`) blocks NAT64, 6to4, Teredo, IPv4-compat/mapped, etc.
    let blocked_ips = [
        "127.0.0.1",
        "10.0.0.1",
        "192.0.0.1",
        "198.18.0.1",
        "240.0.0.1",
        "::1",
        "::127.0.0.1",
        "::8.8.8.8",
        "::ffff:8.8.8.8",
        "64:ff9b::8.8.8.8",
        "64:ff9b:1::1",
        "2002:0808:0808::1",
        "2001:0000:4136:e378::1",
        "2001:db8::1",
        "fec0::1",
        "fe80::1",
        "fc00::1",
    ];
    for ip_str in blocked_ips {
        let ip: IpAddr = ip_str.parse().expect("valid IP literal");
        assert!(
            policy.validate_ip(ip).is_err(),
            "IP `{ip_str}` must be blocked by validate_ip"
        );
    }

    // Real public IPs pass `validate_ip`.
    for ok_ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
        let ip: IpAddr = ok_ip.parse().expect("valid IP literal");
        assert!(
            policy.validate_ip(ip).is_ok(),
            "public IP `{ok_ip}` should be allowed"
        );
    }

    // Explicit host allowlist permits a specific local Home Assistant instance while blocking others.
    let ha_policy = HttpPolicy {
        allow_private_networks: false,
        allowed_hosts: vec!["192.168.1.50".to_owned()],
        ..HttpPolicy::default()
    };
    assert!(
        ha_policy
            .validate_request(HttpRequestOpts {
                method: "GET".to_owned(),
                url: "http://192.168.1.50:8123/api/states".to_owned(),
                headers: BTreeMap::new(),
                body: None,
                timeout_ms: None,
                max_response_bytes: None,
                follow_redirects: false,
            })
            .is_ok()
    );
    assert!(
        ha_policy
            .validate_request(HttpRequestOpts {
                method: "GET".to_owned(),
                url: "https://example.com/".to_owned(),
                headers: BTreeMap::new(),
                body: None,
                timeout_ms: None,
                max_response_bytes: None,
                follow_redirects: false,
            })
            .is_err()
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn adversarial_gc_metamethod_table_redos_dag_and_ui_bounds_regressions() {
    let logs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let logs_clone = Arc::clone(&logs);

    let mut cfg = LuaRuntimeConfig {
        max_ui_patches_per_sec: 4,
        ..LuaRuntimeConfig::default()
    };
    cfg.sandbox.max_sync_duration = Duration::from_millis(30);
    cfg.sandbox.max_sync_instructions = 200_000;
    cfg.sandbox.log_sink = Some(Arc::new(move |sid, msg| {
        logs_clone
            .lock()
            .expect("lock")
            .push((sid.to_owned(), msg.to_owned()));
    }));

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, bridge).expect("spawn supervisor");

    // 1. Returned handler spec with malicious `__index` must NOT execute `__index` (uses `raw_get`).
    let index_trap_init = r"
        local spec = setmetatable({}, {
            __index = function()
                while true do end
            end
        })
        return { evil = spec }
    ";
    let start = Instant::now();
    let init_err = sup
        .load_or_reload_script("index_trap", index_trap_init)
        .await
        .expect_err("missing raw handler key must fail immediately");
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "raw_get must not execute __index spin"
    );
    assert!(matches!(init_err, LuaRuntimeError::InitError { .. }));

    // 2. Excessively large `Bounded(1000)` concurrency is rejected cleanly during init.
    let bounded_err = sup
        .load_or_reload_script(
            "too_bounded",
            r#"deck:on("go", { concurrency = { bounded = 1000 } }, function() end)"#,
        )
        .await
        .expect_err("Bounded(1000) must exceed MAX_HANDLER_CONCURRENCY");
    assert!(matches!(bounded_err, LuaRuntimeError::InitError { .. }));

    // 3. Adversarial handler checks: __gc, table.move/insert/remove, ReDoS, string.pack, DAG, UI limits, print.
    let script = r#"
        return {
            gc_and_stdlib = function(ctx)
                -- [P0-1] __gc finalizers forbidden
                local gc_ok = pcall(setmetatable, {}, { __gc = function() while true do end end })
                assert(not gc_ok, "setmetatable with __gc must be rejected")

                -- [P0-2] table.move 10^12 span rejected immediately
                local move_ok = pcall(table.move, {}, 1, 1000000000000, 1)
                assert(not move_ok, "table.move with huge span must be rejected")

                -- [P0-2] table.insert / table.remove ignore custom __len = 10^12
                local fake_len = setmetatable({ "a", "b" }, { __len = function() return 1000000000000 end })
                table.insert(fake_len, "c")
                assert(rawlen(fake_len) == 3 and fake_len[3] == "c", "table.insert must use raw_len")
                local popped = table.remove(fake_len)
                assert(popped == "c" and rawlen(fake_len) == 2, "table.remove must use raw_len")

                -- [P0-2] table.concat huge span rejected
                local cat_ok = pcall(table.concat, {}, "", 1, 1000000000000)
                assert(not cat_ok, "table.concat huge span must be rejected")

                -- [P0-2] ReDoS patterns (>4 quantifiers, adjacent quantifiers, oversized subject) rejected
                local redos1 = pcall(string.find, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaab", "a*a*a*a*a*c")
                assert(not redos1, "ReDoS pattern with >4 quantifiers must be rejected")
                local redos2 = pcall(string.match, "aaaa", "a**b")
                assert(not redos2, "adjacent quantifiers must be rejected")
                local redos3 = pcall(string.find, string.rep("a", 9000), "a+b")
                assert(not redos3, "non-plain subject > 8192B must be rejected")
                -- Plain find still works on large subjects
                local ps = string.find(string.rep("a", 9000) .. "needle", "needle", 1, true)
                assert(ps == 9001, "plain string.find should succeed")

                -- [P0-2] string.pack huge specifier rejected
                local pack_ok = pcall(string.pack, "c99999999", "a")
                assert(not pack_ok, "giant string.pack must be rejected")

                -- [P1-7] UI limits across toast, switch_tab, push_layer
                local t_ok, t_err = ctx:ui():toast(string.rep("x", 200))
                assert(t_ok == nil and t_err.code == "script_error", "oversized toast must fail")
                local tab_ok, tab_err = ctx:ui():switch_tab(string.rep("t", 100))
                assert(tab_ok == nil and tab_err.code == "script_error", "oversized tab_id must fail")
                local lay_ok, lay_err = ctx:ui():push_layer({ big = string.rep("z", 20000) })
                assert(lay_ok == nil and lay_err.code == "budget_exceeded", "oversized layer must fail")

                -- [P1-8] Multibyte UTF-8 truncation respects byte cap (4096 bytes)
                print(string.rep("🚀", 2000))

                return { ok = true }
            end,

            -- [P0-1] Returned error table with __index spin must NOT execute __index
            evil_err_table = function(ctx)
                local e = setmetatable({}, {
                    __index = function()
                        while true do end
                    end
                })
                return nil, e
            end,

            -- [P0-3] 30-level shared DAG (2^30 leaves) must fail fast via JsonBudget
            dag_bomb = function(ctx)
                local t = { 1 }
                for _ = 1, 30 do
                    t = { t, t }
                end
                return t
            end,

            -- [P1-8] print() must propagate BudgetExceeded from __tostring instead of swallowing
            print_spin = function(ctx)
                local obj = setmetatable({}, {
                    __tostring = function()
                        while true do end
                    end
                })
                print(obj)
                return { unreachable = true }
            end,
        }
    "#;

    sup.load_or_reload_script("adv", script)
        .await
        .expect("load adv");

    let stdlib_out = sup
        .invoke_widget_event(
            "adv",
            "gc_and_stdlib",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke gc_and_stdlib");
    assert!(
        stdlib_out.is_ok(),
        "gc_and_stdlib failed: {:?}",
        stdlib_out.error
    );

    // Verify UTF-8 print truncation stayed within 4096 + 3 ("...") bytes!
    {
        let recorded = logs.lock().expect("lock");
        let emoji_log = recorded
            .iter()
            .find(|(sid, _)| sid == "adv")
            .expect("expected print log");
        assert!(
            emoji_log.1.len() <= 4096 + 3,
            "multibyte print log exceeded byte cap: {} bytes",
            emoji_log.1.len()
        );
    }

    // Evil error table with __index trap must return immediately without running __index.
    let err_start = Instant::now();
    let err_out = sup
        .invoke_widget_event(
            "adv",
            "evil_err_table",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke evil_err_table");
    assert!(err_start.elapsed() < Duration::from_millis(200));
    assert!(err_out.is_ok());
    assert!(err_out.value.is_none());

    // 30-level shared DAG must fail fast with ScriptError (JsonBudget exceeded), no OOM!
    let dag_start = Instant::now();
    let dag_out = sup
        .invoke_widget_event(
            "adv",
            "dag_bomb",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke dag_bomb");
    assert!(dag_start.elapsed() < Duration::from_millis(200));
    assert_eq!(
        dag_out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::ScriptError)
    );

    // print() with spinning __tostring must propagate BudgetExceeded (not swallow into "<unprintable>").
    let print_out = sup
        .invoke_widget_event(
            "adv",
            "print_spin",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke print_spin");
    assert_eq!(
        print_out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::BudgetExceeded)
    );

    sup.shutdown().await;
}

#[tokio::test]
async fn memory_error_inside_coroutine_resume_never_disarms_parent_hook() {
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.max_memory_bytes = 512 * 1024;
    cfg.sandbox.max_sync_duration = Duration::from_millis(30);
    cfg.sandbox.max_sync_instructions = 200_000;

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, bridge).expect("spawn supervisor");

    let script = r#"
        return {
            disarm_attempt = function(ctx)
                -- Trigger MemoryError inside a child coroutine, catch it via pcall,
                -- then attempt an infinite loop in the parent coroutine!
                pcall(function()
                    local co = coroutine.create(function()
                        local t = {}
                        for i = 1, 100000 do
                            t[i] = string.rep("x", 1024)
                        end
                    end)
                    coroutine.resume(co)
                end)
                -- Parent hook MUST still be armed via `<close>` guard!
                while true do end
            end
        }
    "#;
    sup.load_or_reload_script("rearm", script)
        .await
        .expect("load rearm");

    let start = Instant::now();
    let out = sup
        .invoke_widget_event(
            "rearm",
            "disarm_attempt",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke disarm_attempt");
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "parent hook was disarmed after MemoryError in child coroutine!"
    );
    assert_eq!(
        out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::BudgetExceeded)
    );

    sup.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn adversarial_empty_rep_backtracking_hook_reset_and_table_oom_regressions() {
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.max_sync_duration = Duration::from_millis(30);
    cfg.sandbox.max_sync_instructions = 500_000;
    cfg.sandbox.hook_instruction_interval = 10_000;

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(cfg, Arc::clone(&bridge) as Arc<dyn LuaHostBridge>)
        .expect("spawn supervisor");

    let script = r#"
        return {
            checks = function(ctx)
                -- [P0-1] string.rep("", 10^15) must reject immediately without C loop hang
                local rep_empty_ok = pcall(string.rep, "", 1000000000000000)
                assert(not rep_empty_ok, "string.rep('', 10^15) must be rejected")
                local rep_neg_ok = pcall(string.rep, "a", -1)
                assert(not rep_neg_ok, "string.rep('a', -1) must be rejected")
                assert(string.rep("x", 0) == "", "string.rep('x', 0) should return empty string")

                -- [P0-2] Tight pattern backtracking limits: max 1 unbounded (*,+,-), max 2 ?, max 1024B subject
                local p1 = pcall(function() return ("a"):rep(100):find("a*a*a*a*b") end)
                assert(not p1, "a*a*a*a*b must be rejected")
                local p2 = pcall(function() return ("a"):rep(100):find(".-.-.-.-x") end)
                assert(not p2, ".-.-.-.-x must be rejected")
                local p3 = pcall(function() return ("ab"):find("a+b+") end)
                assert(not p3, "two unbounded quantifiers must be rejected")
                local p4 = pcall(function() return ("abc"):find("a?b?c?") end)
                assert(not p4, "three optional quantifiers must be rejected")
                local p5 = pcall(function() return ("a"):rep(1500):find("a+b") end)
                assert(not p5, "non-plain subject > 1024B must be rejected")
                -- Valid pattern with 1 unbounded + 2 optional on <= 1024B subject succeeds
                local ok_s, ok_e = ("hello123"):find("^h?e?%a+%d")
                assert(ok_s == 1 and ok_e == 6, "valid bounded pattern should succeed")

                -- [P0-4] Oversized repeated-reference HTTP header table rejected BEFORE Rust OOM
                local big = string.rep("v", 3000)
                local big_headers = {}
                for i = 1, 200 do
                    big_headers["X-Hdr-" .. i] = big
                end
                local hr, herr = ctx:http():get("https://api.example.com/test", { headers = big_headers })
                assert(hr == nil and herr.code == "budget_exceeded", "oversized HTTP headers must be rejected")

                -- [P0-4] Oversized hotkey modifier table rejected BEFORE Rust allocation
                local big_mods = {}
                for i = 1, 50 do
                    big_mods[i] = "ctrl"
                end
                local hk1, hk1_err = ctx:host("pc"):hotkey("m", big_mods)
                assert(hk1 == nil and hk1_err.code == "budget_exceeded", "oversized hotkey mods arg must fail")

                local big_mod_str = string.rep("m", 300)
                local hk2, hk2_err = ctx:host("pc"):hotkey({ key = "m", mods = { big_mod_str } })
                assert(hk2 == nil and hk2_err.code == "budget_exceeded", "oversized hotkey total bytes must fail")

                return { passed = true }
            end,

            -- [P0-3] Repeated short pcall must NOT reset hook countdown to bypass 30ms budget
            short_pcall_loop = function(ctx)
                while true do
                    pcall(function() end)
                end
            end,

            -- [P0-3] Same for repeated short xpcall
            short_xpcall_loop = function(ctx)
                while true do
                    xpcall(function() end, function() end)
                end
            end,
        }
    "#;

    sup.load_or_reload_script("p0_reg", script)
        .await
        .expect("load p0_reg");

    let start = Instant::now();
    let checks_out = sup
        .invoke_widget_event(
            "p0_reg",
            "checks",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke checks");
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "checks took too long: {:?}",
        start.elapsed()
    );
    assert!(checks_out.is_ok(), "checks failed: {:?}", checks_out.error);
    assert!(
        bridge.http_calls().is_empty(),
        "oversized HTTP header request must never reach bridge"
    );

    for handler in ["short_pcall_loop", "short_xpcall_loop"] {
        let loop_start = Instant::now();
        let out = sup
            .invoke_widget_event(
                "p0_reg",
                handler,
                InteractionMeta::new("deck-1", "pc", 1),
                serde_json::Value::Null,
            )
            .await
            .expect("invoke loop handler");
        let elapsed = loop_start.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "`{handler}` bypassed budget via hook reset (took {elapsed:?})!"
        );
        assert_eq!(
            out.error.as_ref().map(|e| e.code),
            Some(LuaErrorCode::BudgetExceeded),
            "`{handler}` returned unexpected outcome: {out:?}"
        );
    }

    sup.shutdown().await;
}

#[tokio::test]
async fn define_widget_ui_builders_produce_valid_flat_preorder_templates() {
    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let script = r#"
        deck:define_widget("custom_mixer", {
            name = "Custom Mixer",
            description = "Compact 2-channel strip",
            col_span = 2,
            row_span = 1,
            bg_rgb = 0x0F172A,
            fg_rgb = 0xF8FAFC,
        }, function(props)
            return ui.col({ gap_px = 6, pad_px = 8 }, {
                ui.row({ gap_px = 4 }, {
                    ui.label({ id = "mix_lbl", text = "MIX", font_size = 14, fg_rgb = 0x94A3B8, grow = 1 }),
                    ui.bar({ id = "mix_bar", value = 500, min_value = 0, max_value = 1000, w_px = 80, h_px = 10 }),
                }),
                ui.row({ gap_px = 6 }, {
                    ui.button({ id = "mix_btn", text = "Reset", grow = 1, bg_rgb = 0x2563EB }),
                    ui.slider({ id = "mix_slider", vertical = false, value = 500, min_value = 0, max_value = 1000, grow = 2 }),
                    ui.image({ id = "mix_icon", w_px = 32, h_px = 32, img_hash16 = "0123456789abcdef0123456789abcdef" }),
                    ui.spacer({ grow = 1 }),
                }),
            })
        end)

        -- Also verify 2-arg shorthand without meta_opts
        deck:define_widget("tiny_badge", function()
            return ui.label({ id = "badge_txt", text = "OK", font_size = 20 })
        end)
    "#;

    let report = sup
        .load_or_reload_script("mixer_test", script)
        .await
        .expect("load valid widget templates");

    assert_eq!(report.widget_templates.len(), 2);

    let mixer = &report.widget_templates[0];
    assert_eq!(mixer.id, "custom_mixer");
    assert_eq!(mixer.name, "Custom Mixer");
    assert_eq!(mixer.description, "Compact 2-channel strip");
    assert_eq!(mixer.col_span, 2);
    assert_eq!(mixer.row_span, 1);
    assert_eq!(mixer.bg_rgb, Some(0x000F_172A));
    assert_eq!(mixer.fg_rgb, Some(0x00F8_FAFC));
    // Multi-template scripts leave `lua_code = None` so Hub generates crisp per-template code.
    assert_eq!(mixer.lua_code, None);
    assert_eq!(mixer.nodes.len(), 9);
    assert_eq!(mixer.nodes[0].kind, openplaten_lua::LuaNodeKind::Col);
    assert_eq!(mixer.nodes[0].parent_idx, None);
    assert_eq!(mixer.nodes[1].kind, openplaten_lua::LuaNodeKind::Row);
    assert_eq!(mixer.nodes[1].parent_idx, Some(0));
    assert_eq!(mixer.nodes[2].id.as_deref(), Some("mix_lbl"));
    assert_eq!(mixer.nodes[2].parent_idx, Some(1));
    assert_eq!(mixer.nodes[3].id.as_deref(), Some("mix_bar"));
    assert_eq!(mixer.nodes[3].parent_idx, Some(1));
    assert_eq!(mixer.nodes[4].kind, openplaten_lua::LuaNodeKind::Row);
    assert_eq!(mixer.nodes[4].parent_idx, Some(0));
    assert_eq!(mixer.nodes[5].id.as_deref(), Some("mix_btn"));
    assert_eq!(mixer.nodes[5].parent_idx, Some(4));
    assert_eq!(mixer.nodes[6].id.as_deref(), Some("mix_slider"));
    assert_eq!(mixer.nodes[6].vertical, Some(false));
    assert_eq!(mixer.nodes[7].id.as_deref(), Some("mix_icon"));
    assert_eq!(
        mixer.nodes[7].img_hash16.as_deref(),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(mixer.nodes[8].kind, openplaten_lua::LuaNodeKind::Spacer);

    let badge = &report.widget_templates[1];
    assert_eq!(badge.id, "tiny_badge");
    assert_eq!(badge.name, "tiny_badge");
    assert_eq!(badge.col_span, 1);
    assert_eq!(badge.row_span, 1);
    assert_eq!(badge.nodes.len(), 1);
    assert_eq!(badge.nodes[0].id.as_deref(), Some("badge_txt"));
    assert_eq!(badge.lua_code, None);

    // Single-template script <= 16 KiB retains its exact Lua source in `lua_code`.
    let single_script = r#"
        deck:define_widget("solo_badge", function()
            return ui.label({ id = "solo_txt", text = "SOLO" })
        end)
    "#;
    let solo_report = sup
        .load_or_reload_script("solo_test", single_script)
        .await
        .expect("load solo widget");
    assert_eq!(solo_report.widget_templates.len(), 1);
    assert_eq!(
        solo_report.widget_templates[0].lua_code.as_deref(),
        Some(single_script)
    );

    sup.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn define_widget_ui_sandbox_rejects_excess_nodes_depth_dag_metatables_and_infinite_loops() {
    let bridge = MockLuaHostBridge::new();
    let cfg = LuaRuntimeConfig {
        sandbox: openplaten_lua::SandboxConfig {
            max_sync_duration: Duration::from_millis(40),
            max_sync_instructions: 100_000,
            max_total_instructions: 200_000,
            ..openplaten_lua::SandboxConfig::default()
        },
        ..LuaRuntimeConfig::default()
    };
    let sup = LuaSupervisor::spawn(cfg, Arc::clone(&bridge) as Arc<dyn LuaHostBridge>)
        .expect("spawn supervisor");

    // 1. > 24 nodes rejected
    let too_many_nodes = r#"
        deck:define_widget("too_many", function()
            local kids = {}
            for i = 1, 24 do
                kids[i] = ui.label({ text = tostring(i) })
            end
            return ui.col({}, kids)
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_nodes", too_many_nodes).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 2. Depth == 6 accepted, Depth > 6 rejected (root=0 -> 1 -> 2 -> 3 -> 4 -> 5 -> 6 -> 7)
    let depth_6_ok = r#"
        deck:define_widget("depth_six", function()
            return ui.col({}, {
                ui.row({}, {
                    ui.col({}, {
                        ui.row({}, {
                            ui.col({}, {
                                ui.row({}, {
                                    ui.label({ text = "depth6" })
                                })
                            })
                        })
                    })
                })
            })
        end)
    "#;
    assert!(
        sup.load_or_reload_script("s_depth6_ok", depth_6_ok)
            .await
            .is_ok()
    );

    let too_deep = r#"
        deck:define_widget("too_deep", function()
            return ui.col({}, {
                ui.row({}, {
                    ui.col({}, {
                        ui.row({}, {
                            ui.col({}, {
                                ui.row({}, {
                                    ui.col({}, {
                                        ui.label({ text = "depth7" })
                                    })
                                })
                            })
                        })
                    })
                })
            })
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_depth", too_deep).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 3. Exponential DAG blowup via node reuse rejected eagerly at <= 24 nodes
    let dag_bomb = r#"
        deck:define_widget("dag", function()
            local n = ui.label({ text = "x" })
            n = ui.row({}, { n, n, n })       -- 4 nodes
            n = ui.col({}, { n, n, n })       -- 13 nodes
            n = ui.row({}, { n, n })          -- 27 nodes > 24!
            return n
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_dag", dag_bomb).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 4. Hostile metatable on opts rejected
    let bad_mt = r#"
        deck:define_widget("mt", function()
            local opts = setmetatable({}, { __index = function() return "evil" end })
            return ui.label(opts)
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_mt", bad_mt).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 5. Read-only `ui` global cannot be mutated
    let mutate_ui = "ui.row = function() return nil end";
    assert!(matches!(
        sup.load_or_reload_script("s_ro", mutate_ui).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 6. Duplicate sub-node IDs within template rejected
    let dup_ids = r#"
        deck:define_widget("dup", function()
            return ui.row({}, {
                ui.button({ id = "same_id", text = "A" }),
                ui.button({ id = "same_id", text = "B" }),
            })
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_dup", dup_ids).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 7. Invalid font_size rejected
    let bad_font = r#"
        deck:define_widget("bad_font", function()
            return ui.label({ text = "hi", font_size = 18 })
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_font", bad_font).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 8. Infinite loop inside builder_fn terminated cleanly by sticky budget
    let start = Instant::now();
    let inf_loop = r#"
        deck:define_widget("loop", function()
            while true do end
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_loop", inf_loop).await,
        Err(LuaRuntimeError::BudgetExceeded { .. })
    ));
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "infinite loop in define_widget builder took too long"
    );

    // 9. Calling deck:define_widget OR ui.* at runtime (outside init) fails cleanly
    let runtime_define = r#"
        deck:on("btn_define", function(ctx)
            deck:define_widget("late", function()
                return ui.label({ text = "nope" })
            end)
        end)
        deck:on("btn_ui", function(ctx)
            return ui.label({ text = "nope" })
        end)
    "#;
    sup.load_or_reload_script("s_late", runtime_define)
        .await
        .expect("load s_late");
    for handler in ["btn_define", "btn_ui"] {
        let out = sup
            .invoke_widget_event(
                "s_late",
                handler,
                InteractionMeta::new("deck-1", "pc", 1),
                serde_json::Value::Null,
            )
            .await
            .expect("invoke late");
        assert_eq!(
            out.error.as_ref().map(|e| e.code),
            Some(LuaErrorCode::ScriptError),
            "`{handler}` must fail outside staging"
        );
    }

    // 10. Exceeding MAX_UI_NODES_CONSTRUCTED_PER_INIT (1024) during init is rejected cleanly
    let spam_nodes = r#"
        local keep = {}
        for i = 1, 1025 do
            keep[i] = ui.label({ text = "x" })
        end
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_spam", spam_nodes).await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    // 11. Control characters (e.g. newline/CR) in define_widget `name` rejected at load time
    let bad_name_ctrl = r#"
        deck:define_widget("ctrl_name", { name = "Line1\nLine2" }, function()
            return ui.label({ text = "ok" })
        end)
    "#;
    assert!(matches!(
        sup.load_or_reload_script("s_ctrl_name", bad_name_ctrl)
            .await,
        Err(LuaRuntimeError::InitError { .. })
    ));

    sup.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn ui_builder_and_patch_accept_lucide_icon_specs_and_reject_invalid_names() {
    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    // 1. Valid define_widget with string shorthand, lucide: prefix, Lua-friendly table keys, canonical keys,
    //    and declarative active-state fields (`active_icon`, `active_label`, `active_bg`, `active_fg`)
    let script = r#"
        deck:define_widget("icon_demo", { name = "Icon Demo", col_span = 2, row_span = 1 }, function()
            return ui.row({ gap_px = 6 }, {
                ui.button({
                    id = "b1",
                    icon = "play",
                    active_icon = "pause",
                    active_label = "Pause",
                    active_bg = 0x2563EB,
                    active_fg = 0xF8FAFC,
                }),
                ui.button({
                    id = "b2",
                    icon = "lucide:pause",
                    active_icon = { name = "lucide:play", color = 0x22C55E, size = 26, stroke_width = 2.2 },
                    active_bg_rgb = 0x991B1B,
                    active_fg_rgb = 0xFFFFFF,
                }),
                ui.button({
                    id = "b3",
                    icon = { name = "lucide:volume-2", color = 0x38BDF8, size = 28, stroke_width = 1.8 }
                }),
                ui.image({
                    id = "img1",
                    icon = { name = "cpu", color_rgb = 0xA855F7, size_px = 20, stroke_width_x10 = 25 }
                }),
            })
        end)

        deck:on("swap_icon", function(ctx)
            local ok1, err1 = ctx:ui():patch("b1", { icon = "lucide:pause" })
            assert(ok1 and not err1)
            local ok2, err2 = ctx:ui():patch("b3", {
                icon = { name = "volume-x", color = 0xEF4444, size = 22, stroke_width = 2.0 }
            })
            assert(ok2 and not err2)
            local ok3, err3 = ctx:ui():patch("b1", { icon = "INVALID_NAME!" })
            assert(not ok3 and err3 and err3.code == "script_error")
            return true
        end)
    "#;

    let report = sup
        .load_or_reload_script("icon_script", script)
        .await
        .expect("load icon_script");
    assert_eq!(report.widget_templates.len(), 1);
    let nodes = &report.widget_templates[0].nodes;
    assert_eq!(nodes.len(), 5);
    assert_eq!(nodes[1].icon, Some(openplaten_lua::IconSpec::new("play")));
    assert_eq!(
        nodes[1].active_icon,
        Some(openplaten_lua::IconSpec::new("pause"))
    );
    assert_eq!(nodes[1].active_label.as_deref(), Some("Pause"));
    assert_eq!(nodes[1].active_bg_rgb, Some(0x0025_63EB));
    assert_eq!(nodes[1].active_fg_rgb, Some(0x00F8_FAFC));
    assert_eq!(nodes[2].icon, Some(openplaten_lua::IconSpec::new("pause")));
    assert_eq!(
        nodes[2].active_icon,
        Some(openplaten_lua::IconSpec {
            name: "play".to_owned(),
            color_rgb: Some(0x0022_C55E),
            size_px: Some(26),
            stroke_width_x10: Some(22),
        })
    );
    assert_eq!(nodes[2].active_bg_rgb, Some(0x0099_1B1B));
    assert_eq!(nodes[2].active_fg_rgb, Some(0x00FF_FFFF));
    assert_eq!(
        nodes[3].icon,
        Some(openplaten_lua::IconSpec {
            name: "volume-2".to_owned(),
            color_rgb: Some(0x0038_BDF8),
            size_px: Some(28),
            stroke_width_x10: Some(18),
        })
    );
    assert_eq!(
        nodes[4].icon,
        Some(openplaten_lua::IconSpec {
            name: "cpu".to_owned(),
            color_rgb: Some(0x00A8_55F7),
            size_px: Some(20),
            stroke_width_x10: Some(25),
        })
    );

    // 2. Runtime ctx:ui():patch with string & table icons canonicalizes into IconSpec JSON
    let out = sup
        .invoke_widget_event(
            "icon_script",
            "swap_icon",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke swap_icon");
    assert!(out.is_ok(), "swap_icon failed: {:?}", out.error);

    let patches = bridge.ui_patches();
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0].widget_id, "b1");
    assert_eq!(patches[0].patch["icon"]["name"], "pause");
    assert_eq!(patches[1].widget_id, "b3");
    assert_eq!(patches[1].patch["icon"]["name"], "volume-x");
    assert_eq!(patches[1].patch["icon"]["color_rgb"], 0x00EF_4444);
    assert_eq!(patches[1].patch["icon"]["size_px"], 22);
    assert_eq!(patches[1].patch["icon"]["stroke_width_x10"], 20);

    // 3. Invalid icon names/options rejected during define_widget
    let bad_scripts = [
        r#"deck:define_widget("x", function() return ui.button({ icon = "" }) end)"#,
        r#"deck:define_widget("x", function() return ui.button({ icon = "Bad_Case" }) end)"#,
        r#"deck:define_widget("x", function() return ui.button({ icon = { name = "play", size = 200 } }) end)"#,
        r#"deck:define_widget("x", function() return ui.button({ icon = { name = "play", stroke_width = 5.0 } }) end)"#,
        r#"deck:define_widget("x", function() return ui.button({ icon = { name = "play", color = 0x01000000 } }) end)"#,
        r#"deck:define_widget("x", function() local t = setmetatable({ name = "play" }, {}); return ui.button({ icon = t }) end)"#,
    ];
    for (idx, bad) in bad_scripts.iter().enumerate() {
        assert!(
            matches!(
                sup.load_or_reload_script(&format!("bad_icon_{idx}"), *bad)
                    .await,
                Err(LuaRuntimeError::InitError { .. })
            ),
            "expected bad icon script #{idx} to fail"
        );
    }

    sup.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn define_widget_supports_layout_style_bind_and_default_actions() {
    use openplaten_lua::{
        DataBinding, FlexAlignCross, FlexAlignMain, IconPos, ImageFit, TextAlign,
    };

    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let src = r#"
        deck:define_widget("styled_player", {
            name = "Styled Player",
            col_span = 4,
            row_span = 5,
            default_actions = {
                btn_play = { action = "agent", type = "media", data = "play_pause" },
            },
        }, function()
            return ui.col({
                align_main = "space_between",
                align_cross = "stretch",
                pad_x_px = 12,
                pad_y_px = 10,
                radius_px = 16,
                border_px = 2,
                border_rgb = 0x334155,
            }, {
                ui.image({
                    id = "art",
                    image_fit = "cover",
                    square = true,
                    radius_px = 12,
                    bind = "media.art",
                }),
                ui.label({
                    id = "title",
                    text = "Track",
                    text_align = "center",
                    scroll_text = true,
                    max_lines = 2,
                    bind = "media.title",
                }),
                ui.label({
                    id = "pomo_lbl",
                    text = "25:00",
                    bind = "lua:pomo.time",
                }),
                ui.button({
                    id = "btn_play",
                    text = "Play",
                    icon = "play",
                    icon_pos = "top",
                    bind = "media.is_playing",
                }),
                ui.button({
                    id = "btn_next",
                    text = "Next",
                    action = { action = "agent", type = "media", data = "next" },
                }),
            })
        end)

        deck:on("btn_pomo", function(ctx)
            local ok, err = ctx:ui():patch("lua:pomo.time", { label = "24:59" })
            assert(ok == true and err == nil)
            local ok_nul_id, err_nul_id = ctx:ui():patch("bad\0id", { label = "x" })
            assert(ok_nul_id == nil and err_nul_id ~= nil and err_nul_id.code == "script_error")
            local ok_nul_lbl, err_nul_lbl = ctx:ui():patch("lua:pomo.time", { label = "bad\0lbl" })
            assert(ok_nul_lbl == nil and err_nul_lbl ~= nil and err_nul_lbl.code == "script_error")
            local ok_nul_sub, err_nul_sub = ctx:ui():patch("lua:pomo.time", { sublabel = "bad\0sub" })
            assert(ok_nul_sub == nil and err_nul_sub ~= nil and err_nul_sub.code == "script_error")
        end)
    "#;

    let report = sup
        .load_or_reload_script("styled_script", src.to_owned())
        .await
        .expect("styled template must load");
    assert_eq!(report.widget_templates.len(), 1);
    let tpl = &report.widget_templates[0];
    assert_eq!(tpl.nodes[0].align_main, Some(FlexAlignMain::SpaceBetween));
    assert_eq!(tpl.nodes[0].align_cross, Some(FlexAlignCross::Stretch));
    assert_eq!(tpl.nodes[0].pad_x_px, Some(12));
    assert_eq!(tpl.nodes[0].pad_y_px, Some(10));
    assert_eq!(tpl.nodes[0].radius_px, Some(16));
    assert_eq!(tpl.nodes[0].border_px, Some(2));
    assert_eq!(tpl.nodes[0].border_rgb, Some(0x0033_4155));
    assert_eq!(tpl.nodes[1].image_fit, Some(ImageFit::Cover));
    assert_eq!(tpl.nodes[1].square, Some(true));
    assert_eq!(tpl.nodes[1].bind, Some(DataBinding::MediaArt));
    assert_eq!(tpl.nodes[2].text_align, Some(TextAlign::Center));
    assert_eq!(tpl.nodes[2].scroll_text, Some(true));
    assert_eq!(tpl.nodes[2].max_lines, Some(2));
    assert_eq!(tpl.nodes[2].bind, Some(DataBinding::MediaTitle));
    assert_eq!(
        tpl.nodes[3].bind,
        Some(DataBinding::LuaState("pomo.time".to_owned()))
    );
    assert_eq!(tpl.nodes[4].icon_pos, Some(IconPos::Top));
    assert_eq!(tpl.default_actions.len(), 2);
    assert_eq!(tpl.default_actions["btn_play"]["data"], "play_pause");
    assert_eq!(tpl.default_actions["btn_next"]["data"], "next");

    // Verify `ctx:ui():patch("lua:pomo.time", ...)` reaches bridge cleanly
    let outcome = sup
        .invoke_widget_event(
            "styled_script",
            "btn_pomo",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::json!({}),
        )
        .await
        .expect("invoke");
    assert!(outcome.is_ok(), "btn_pomo failed: {:?}", outcome.error);
    let patches = bridge.ui_patches();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].widget_id, "lua:pomo.time");
    assert_eq!(patches[0].patch["label"], "24:59");

    // Reject invalid values (radius > 64, border > 8, max_lines 0/4, bad bind, action on label)
    let invalid_cases = [
        r#"deck:define_widget("x", function() return ui.label({ radius_px = 65 }) end)"#,
        r#"deck:define_widget("x", function() return ui.label({ border_px = 9 }) end)"#,
        r#"deck:define_widget("x", function() return ui.label({ max_lines = 0 }) end)"#,
        r#"deck:define_widget("x", function() return ui.label({ max_lines = 4 }) end)"#,
        r#"deck:define_widget("x", function() return ui.label({ bind = "bad.binding" }) end)"#,
        r#"deck:define_widget("x", function() return ui.label({ bind = "lua:BAD_UPPER" }) end)"#,
        r#"deck:define_widget("x", function() return ui.label({ id = "l", action = { action = "cycle_target" } }) end)"#,
        r#"deck:define_widget("x", function() return ui.button({ action = { action = "cycle_target" } }) end)"#,
    ];
    for (idx, bad) in invalid_cases.iter().enumerate() {
        assert!(
            matches!(
                sup.load_or_reload_script(&format!("bad_style_{idx}"), (*bad).to_owned())
                    .await,
                Err(LuaRuntimeError::InitError { .. })
            ),
            "expected bad style script #{idx} to fail"
        );
    }

    sup.shutdown().await;
}

#[test]
fn eval_meta_widget_lua_valid_roundtrip_and_phase2_fields() {
    use openplaten_lua::{
        DataBinding, FlexAlignCross, FlexAlignMain, IconPos, ImageFit, TextAlign,
    };

    let src = r#"
-- Studio live widget
deck:define_widget("studio_card", {
  name = "Studio Card",
  description = "Live evaluated composite widget",
  col_span = 2,
  row_span = 2,
  bg_rgb = 0x0F172A,
  fg_rgb = 0xF8FAFC,
  default_actions = {
    btn_next = { action = "agent", type = "media", data = "next" },
  },
}, function(props)
  return ui.col({
    gap_px = 8,
    pad_x_px = 12,
    pad_y_px = 10,
    align_main = "space_between",
    align_cross = "stretch",
    radius_px = 14,
    border_px = 2,
    border_rgb = 0x334155,
  }, {
    ui.image({
      id = "art",
      w_px = 96,
      h_px = 96,
      image_fit = "cover",
      square = true,
      icon = { name = "eighth-notes", color_rgb = 0x64748B, size_px = 36 },
      bind = "media.art",
    }),
    ui.label({
      id = "title",
      text = "Nothing Playing",
      font_size = 20,
      text_align = "center",
      scroll_text = true,
      max_lines = 2,
      bind = "media.title",
    }),
    ui.row({ gap_px = 6, h_px = 44 }, {
      ui.button({
        id = "btn_play",
        text = "Play",
        grow = 2,
        icon = "play",
        active_icon = "pause",
        active_label = "Pause",
        active_bg_rgb = 0x1D4ED8,
        active_fg_rgb = 0xFFFFFF,
        icon_pos = "left",
        bind = "media.is_playing",
        action = { action = "agent", type = "media", data = "play_pause" },
      }),
      ui.button({
        id = "btn_next",
        text = "Next",
        grow = 1,
        icon = "skip-forward",
      }),
    }),
  })
end)
"#;

    let def = openplaten_lua::eval_meta_widget_lua(src).expect("valid studio lua must evaluate");
    assert_eq!(def.id, "studio_card");
    assert_eq!(def.name, "Studio Card");
    assert_eq!(def.description, "Live evaluated composite widget");
    assert_eq!(def.col_span, 2);
    assert_eq!(def.row_span, 2);
    assert_eq!(def.bg_rgb, Some(0x000F_172A));
    assert_eq!(def.fg_rgb, Some(0x00F8_FAFC));
    assert_eq!(def.lua_code.as_deref(), Some(src));
    assert_eq!(def.nodes.len(), 6);
    assert_eq!(def.nodes[0].align_main, Some(FlexAlignMain::SpaceBetween));
    assert_eq!(def.nodes[0].align_cross, Some(FlexAlignCross::Stretch));
    assert_eq!(def.nodes[0].pad_x_px, Some(12));
    assert_eq!(def.nodes[0].pad_y_px, Some(10));
    assert_eq!(def.nodes[0].radius_px, Some(14));
    assert_eq!(def.nodes[0].border_px, Some(2));
    assert_eq!(def.nodes[0].border_rgb, Some(0x0033_4155));
    assert_eq!(def.nodes[1].image_fit, Some(ImageFit::Cover));
    assert_eq!(def.nodes[1].square, Some(true));
    assert_eq!(def.nodes[1].bind, Some(DataBinding::MediaArt));
    assert_eq!(def.nodes[2].text_align, Some(TextAlign::Center));
    assert_eq!(def.nodes[2].scroll_text, Some(true));
    assert_eq!(def.nodes[2].max_lines, Some(2));
    assert_eq!(def.nodes[4].icon_pos, Some(IconPos::Left));
    assert_eq!(def.nodes[4].active_label.as_deref(), Some("Pause"));
    assert_eq!(def.nodes[4].active_bg_rgb, Some(0x001D_4ED8));
    assert_eq!(def.default_actions.len(), 2);
    assert_eq!(def.default_actions["btn_play"]["data"], "play_pause");
    assert_eq!(def.default_actions["btn_next"]["data"], "next");
}

#[test]
fn eval_meta_widget_lua_syntax_error_preserves_clean_line_number() {
    let bad_src = "local a = 1\nlocal b = 2\ndeck:define_widget(\"x\", function(\n  return ui.col({})\nend)\n";
    let err = openplaten_lua::eval_meta_widget_lua(bad_src).expect_err("syntax error must fail");
    assert!(
        err.contains("line 3:") || err.contains("line 4:"),
        "expected cleaned `line N:` prefix, got: {err}"
    );
    assert!(
        !err.contains("[string \"studio\"]"),
        "raw Lua chunk prefix should be cleaned: {err}"
    );
}

#[test]
fn eval_meta_widget_lua_infinite_loop_terminates_instantly() {
    let start = Instant::now();
    let err = openplaten_lua::eval_meta_widget_lua("while true do end")
        .expect_err("infinite loop must be terminated by instruction hook");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "infinite loop took too long: {:?}",
        start.elapsed()
    );
    assert!(
        err.to_lowercase().contains("budget") || err.to_lowercase().contains("instruction"),
        "unexpected infinite loop error: {err}"
    );

    // Even wrapped in pcall loop, sticky budget terminates cleanly!
    let pcall_start = Instant::now();
    let pcall_err = openplaten_lua::eval_meta_widget_lua(
        "while true do pcall(function() while true do end end) end",
    )
    .expect_err("pcall infinite loop must be terminated");
    assert!(pcall_start.elapsed() < Duration::from_secs(1));
    assert!(
        pcall_err.to_lowercase().contains("budget")
            || pcall_err.to_lowercase().contains("instruction"),
        "unexpected pcall loop error: {pcall_err}"
    );
}

#[test]
fn eval_meta_widget_lua_rejects_malformed_inputs_bytecode_and_sandbox_escapes() {
    // Empty / whitespace
    assert!(openplaten_lua::eval_meta_widget_lua("").is_err());
    assert!(openplaten_lua::eval_meta_widget_lua("   \n\t  ").is_err());

    // > 16 KiB
    let huge = " ".repeat(openplaten_lua::MAX_META_WIDGET_EVAL_BYTES + 1);
    assert!(openplaten_lua::eval_meta_widget_lua(&huge).is_err());

    // Embedded NUL
    assert!(
        openplaten_lua::eval_meta_widget_lua(
            "deck:define_widget(\"a\0b\", function() return ui.col({}) end)"
        )
        .is_err()
    );

    // Binary bytecode prefix 0x1B
    let bytecode_err = openplaten_lua::eval_meta_widget_lua("\x1bLua\x54\x00")
        .expect_err("binary bytecode must be rejected");
    assert!(
        bytecode_err.to_lowercase().contains("bytecode"),
        "unexpected bytecode error: {bytecode_err}"
    );

    // Sandbox escapes: os, io, package, debug, dofile, loadfile, load, require
    let sandbox_probes = [
        r#"os.execute("calc")"#,
        r#"io.open("/etc/passwd", "r")"#,
        "debug.sethook()",
        r#"package.loadlib("x", "y")"#,
        r#"dofile("foo.lua")"#,
        r#"loadfile("foo.lua")"#,
        r#"load("return 1")()"#,
        r#"require("math")"#,
    ];
    for probe in sandbox_probes {
        let err = openplaten_lua::eval_meta_widget_lua(probe)
            .expect_err(&format!("sandbox probe `{probe}` must fail"));
        assert!(
            err.contains("line 1:"),
            "expected line 1 diagnostic for `{probe}`, got: {err}"
        );
    }

    // 0 templates defined
    let zero_err = openplaten_lua::eval_meta_widget_lua("local x = 1 + 2")
        .expect_err("0 templates must return error");
    assert!(zero_err.contains("deck:define_widget"), "{zero_err}");

    // > 1 templates defined
    let multi_src = r#"
        deck:define_widget("a", function() return ui.col({}) end)
        deck:define_widget("b", function() return ui.col({}) end)
    "#;
    let multi_err = openplaten_lua::eval_meta_widget_lua(multi_src)
        .expect_err(">1 templates must return error");
    assert!(multi_err.contains("expected exactly 1"), "{multi_err}");

    // Memory limit (2 MiB) enforcement
    let oom_src = r#"
        local t = {}
        for i = 1, 10000 do
            t[i] = string.rep("x", 1024)
        end
    "#;
    let oom_err = openplaten_lua::eval_meta_widget_lua(oom_src).expect_err("OOM script must fail");
    assert!(
        oom_err.to_lowercase().contains("memory")
            || oom_err.to_lowercase().contains("budget")
            || oom_err.to_lowercase().contains("limit"),
        "unexpected OOM error: {oom_err}"
    );
}

#[test]
fn eval_meta_widget_lua_supports_userspace_lua_bindings() {
    use openplaten_lua::DataBinding;

    let src = r#"
deck:define_widget("custom_plugin", {
  name = "Userspace Plugin",
  col_span = 2,
  row_span = 1,
}, function()
  return ui.col({ gap_px = 4, pad_px = 8 }, {
    ui.label({ id = "cnt", text = "0", bind = "lua:plugin.count" }),
    ui.label({ id = "lbl", text = "All clear", bind = "lua:plugin.label" }),
    ui.button({
      id = "btn_focus",
      text = "Focus",
      bind = "lua:plugin.active",
    }),
  })
end)
"#;

    let def =
        openplaten_lua::eval_meta_widget_lua(src).expect("userspace lua widget must evaluate");
    assert_eq!(
        def.nodes[1].bind,
        Some(DataBinding::LuaState("plugin.count".to_owned()))
    );
    assert_eq!(
        def.nodes[2].bind,
        Some(DataBinding::LuaState("plugin.label".to_owned()))
    );
    assert_eq!(
        def.nodes[3].bind,
        Some(DataBinding::LuaState("plugin.active".to_owned()))
    );
    // Built-in DataBinding no longer hardcodes app-specific integrations like rex.*
    assert!(DataBinding::parse_str("rex.waiting_label").is_err());
}

#[tokio::test]
async fn json_helpers_and_exec_bridge_work_and_default_deny() {
    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(LuaRuntimeConfig::default(), bridge.clone())
        .expect("spawn supervisor");

    let script = r#"
deck:on("btn_json_exec", function(ctx)
  local parsed, dec_err = json.decode('{"sessions":[{"id":"s1","n":3}]}')
  assert(dec_err == nil, "decode failed")
  local encoded, enc_err = json.encode({ ok = true, id = parsed.sessions[1].id, n = parsed.sessions[1].n })
  assert(enc_err == nil, "encode failed")
  local bad, bad_err = json.decode("{not-json")
  assert(bad == nil and type(bad_err) == "string", "invalid json must return nil, err")
  local exec_res, exec_err = ctx:exec("rex", { "ls", "--json" })
  assert(exec_res == nil and exec_err ~= nil and exec_err.code == "permission_denied", "default exec must deny")
  return { encoded = encoded, denied = exec_err.code }
end)
"#;
    sup.load_or_reload_script("json_exec_test", script)
        .await
        .expect("load script");

    let outcome = sup
        .invoke_widget_event(
            "json_exec_test",
            "btn_json_exec",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::json!({}),
        )
        .await
        .expect("dispatch ok");
    assert!(outcome.is_ok(), "unexpected error: {:?}", outcome.error);
    let val = outcome.value.expect("return value");
    assert_eq!(val["denied"], "permission_denied");
    let roundtrip: serde_json::Value =
        serde_json::from_str(val["encoded"].as_str().expect("encoded string")).expect("valid json");
    assert_eq!(roundtrip["id"], "s1");
    assert_eq!(roundtrip["n"], 3);
    sup.shutdown().await;
}

#[tokio::test]
async fn table_sort_rejects_hostile_metatable_and_non_lua_comparator_instantly() {
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.max_sync_duration = Duration::from_millis(50);
    cfg.sandbox.max_sync_instructions = 200_000;

    let sup = LuaSupervisor::spawn(cfg, MockLuaHostBridge::new()).expect("spawn supervisor");

    let script = r#"
        return {
            test_sort = function()
                -- 1. Hostile __len + C comparator `rawequal` must fail immediately (no C hang!).
                local hostile = setmetatable({}, {
                    __len = function() return 1000000000000 end,
                })
                local ok_hostile = pcall(table.sort, hostile, rawequal)
                assert(not ok_hostile, "table.sort on metatable table must be rejected")

                -- 2. Non-Lua C comparator on plain table must be rejected.
                local ok_c_cmp = pcall(table.sort, { 3, 1, 2 }, rawequal)
                assert(not ok_c_cmp, "table.sort with C comparator must be rejected")

                -- 3. Safe plain-table default sort and Lua comparator still work cleanly.
                local a = { 3, 1, 2 }
                table.sort(a)
                assert(a[1] == 1 and a[2] == 2 and a[3] == 3)

                local b = { 1, 3, 2 }
                table.sort(b, function(x, y) return x > y end)
                assert(b[1] == 3 and b[2] == 2 and b[3] == 1)

                return { ok = true }
            end,
        }
    "#;
    sup.load_or_reload_script("sort_guard", script)
        .await
        .expect("load sort_guard");

    let start = Instant::now();
    let out = sup
        .invoke_widget_event(
            "sort_guard",
            "test_sort",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke test_sort");
    assert!(
        start.elapsed() < Duration::from_millis(250),
        "table.sort test took too long: {:?}",
        start.elapsed()
    );
    assert!(out.is_ok(), "test_sort failed: {:?}", out.error);

    // In ephemeral Studio evaluator, `table.sort` is completely stripped.
    let eval_err = openplaten_lua::eval_meta_widget_lua(
        r#"
        local t = { 3, 1, 2 }
        table.sort(t)
        deck:define_widget("x", function() return ui.col({}) end)
        "#,
    )
    .expect_err("table.sort must be nil in eval_meta_widget_lua");
    assert!(
        eval_err.contains("line 3:") && eval_err.contains("nil"),
        "expected nil call error on table.sort, got: {eval_err}"
    );

    sup.shutdown().await;
}

#[tokio::test]
async fn coroutine_close_enforces_sticky_budget_on_close_finalizer() {
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.max_sync_duration = Duration::from_millis(50);
    cfg.sandbox.max_sync_instructions = 100_000;
    cfg.sandbox.max_total_instructions = 200_000;

    let sup = LuaSupervisor::spawn(cfg, MockLuaHostBridge::new()).expect("spawn supervisor");

    let script = r"
        return {
            close_spin = function()
                local co = coroutine.create(function()
                    local guard <close> = setmetatable({}, {
                        __close = function()
                            while true do end
                        end,
                    })
                    coroutine.yield(guard)
                end)
                local ok = coroutine.resume(co)
                assert(ok)
                -- Closing the suspended coroutine executes `__close`, which MUST run under the
                -- armed sticky instruction hook and terminate cleanly!
                coroutine.close(co)
                return { unreachable = true }
            end,
        }
    ";
    sup.load_or_reload_script("close_guard", script)
        .await
        .expect("load close_guard");

    let start = Instant::now();
    let out = sup
        .invoke_widget_event(
            "close_guard",
            "close_spin",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke close_spin");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "coroutine.close infinite loop took too long: {:?}",
        start.elapsed()
    );
    assert_eq!(
        out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::BudgetExceeded),
        "expected BudgetExceeded on coroutine.close __close spin, got: {out:?}"
    );

    // In ephemeral Studio evaluator, `coroutine` global is completely stripped.
    let eval_err = openplaten_lua::eval_meta_widget_lua(
        r#"
        local co = coroutine.create(function() end)
        deck:define_widget("x", function() return ui.col({}) end)
        "#,
    )
    .expect_err("coroutine must be nil in eval_meta_widget_lua");
    assert!(
        eval_err.contains("line 2:") && eval_err.contains("nil"),
        "expected nil index error on coroutine, got: {eval_err}"
    );

    sup.shutdown().await;
}

#[test]
fn ui_builder_enforces_cumulative_rust_heap_budget() {
    // Construct many `ui.button` nodes with ~1 KiB `action` payloads to exceed 64 KiB Rust heap
    // budget well before hitting the 1024-node count limit.
    let heap_bomb = r#"
deck:define_widget("heap_bomb", { name = "Bomb" }, function()
  local payload = string.rep("x", 100)
  for i = 1, 300 do
    ui.button({
      id = "b_" .. tostring(i),
      text = payload,
      active_label = payload,
      action = {
        action = "agent",
        type = "type_text",
        data = { text = payload },
      },
    })
  end
  return ui.col({})
end)
"#;
    let err = openplaten_lua::eval_meta_widget_lua(heap_bomb)
        .expect_err("cumulative Rust-heap > 64 KiB must be rejected");
    assert!(
        err.to_lowercase().contains("heap") || err.to_lowercase().contains("budget"),
        "expected Rust heap budget error, got: {err}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn modular_require_components_lib_path_escape_and_handler_attribution() {
    let temp = TempDirGuard::new("modular_require");
    std::fs::create_dir_all(temp.path.join("components")).expect("mkdir components");
    std::fs::create_dir_all(temp.path.join("lib")).expect("mkdir lib");

    // Shared helper library under `<scripts_dir>/lib/math_util.lua`.
    std::fs::write(
        temp.path.join("lib").join("math_util.lua"),
        "return { triple = function(x) return x * 3 end }",
    )
    .expect("write lib/math_util.lua");

    // Component module under `<scripts_dir>/components/alpha.lua` using `require("lib.math_util")`.
    std::fs::write(
        temp.path.join("components").join("alpha.lua"),
        r#"
            local mu = require("lib.math_util")
            deck:on("btn_alpha", function(ctx)
                return { tripled = mu.triple(7) }
            end)
            deck:every(1000, { name = "alpha_tick" }, function(ctx) end)
        "#,
    )
    .expect("write components/alpha.lua");

    // Second component using backwards-compatible bare `require("math_util")`.
    std::fs::write(
        temp.path.join("components").join("beta.lua"),
        r#"
            local mu = require("math_util")
            deck:on("btn_beta", function(ctx)
                return { tripled = mu.triple(10) }
            end)
        "#,
    )
    .expect("write components/beta.lua");

    // Binary bytecode file inside `components/` must be rejected.
    std::fs::write(
        temp.path.join("components").join("evil_bin.lua"),
        b"\x1bLua\x54\x00\x19\x93\r\n\x1a\n",
    )
    .expect("write binary component");

    // Secret file at scripts root and outside scripts_dir must never be loadable via require().
    std::fs::write(temp.path.join("secret.lua"), "return 'top-secret'").expect("write secret");

    // Direct resolver checks: valid modular paths resolve; escapes/traversals are rejected.
    let resolved_alpha =
        openplaten_lua::resolve_sandboxed_module_path(&temp.path, "components.alpha")
            .expect("components.alpha should resolve");
    assert!(resolved_alpha.ends_with(std::path::Path::new("components").join("alpha.lua")));

    let resolved_lib_prefixed =
        openplaten_lua::resolve_sandboxed_module_path(&temp.path, "lib.math_util")
            .expect("lib.math_util should resolve");
    let resolved_lib_bare = openplaten_lua::resolve_sandboxed_module_path(&temp.path, "math_util")
        .expect("bare math_util should resolve");
    assert_eq!(resolved_lib_prefixed, resolved_lib_bare);

    for bad in [
        "../secret",
        "components/../secret",
        "components/../../etc/passwd",
        "components..alpha",
        "components",
        "secret",
        "/etc/passwd",
        "components.alpha\0evil",
        "C:components.alpha",
    ] {
        assert!(
            openplaten_lua::resolve_sandboxed_module_path(&temp.path, bad).is_err(),
            "expected path-escape/invalid module `{bad}` to be rejected"
        );
    }

    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(temp.path.clone());
    let sup = LuaSupervisor::spawn(cfg, MockLuaHostBridge::new()).expect("spawn supervisor");

    let init_src = r#"
        require("components.alpha")
        require("components.beta")

        deck:on("btn_entry", function(ctx)
            local ok_escape = pcall(require, "components/../secret")
            local ok_bin = pcall(require, "components.evil_bin")
            assert(not ok_escape, "path escape require must fail")
            assert(not ok_bin, "binary component require must fail")
            return { ok = true }
        end)
    "#;

    let report = sup
        .load_or_reload_script("init", init_src)
        .await
        .expect("load modular init.lua");

    assert_eq!(report.script_id, "init");
    assert_eq!(report.timer_count, 1);
    assert_eq!(
        report.handler_sources.get("btn_alpha").map(String::as_str),
        Some("components/alpha.lua")
    );
    assert_eq!(
        report.handler_sources.get("btn_beta").map(String::as_str),
        Some("components/beta.lua")
    );
    assert_eq!(
        report.handler_sources.get("btn_entry").map(String::as_str),
        Some("init.lua")
    );
    assert_eq!(
        report.timer_sources.get("components/alpha.lua").copied(),
        Some(1)
    );
    assert_eq!(report.dependencies.len(), 3);

    // Dependency tracking covers components AND lib modules for hot-reload cascades!
    let alpha_deps = sup
        .scripts_depending_on(&temp.path.join("components").join("alpha.lua"))
        .await
        .expect("dependents of components/alpha.lua");
    assert_eq!(alpha_deps, vec!["init".to_owned()]);

    let lib_deps = sup
        .scripts_depending_on(&temp.path.join("lib").join("math_util.lua"))
        .await
        .expect("dependents of lib/math_util.lua");
    assert_eq!(lib_deps, vec!["init".to_owned()]);

    // Invoke handlers across components and entry script.
    let a_out = sup
        .invoke_widget_event(
            "init",
            "btn_alpha",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_alpha");
    assert_eq!(a_out.value, Some(serde_json::json!({ "tripled": 21 })));

    let b_out = sup
        .invoke_widget_event(
            "init",
            "btn_beta",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_beta");
    assert_eq!(b_out.value, Some(serde_json::json!({ "tripled": 30 })));

    let e_out = sup
        .invoke_widget_event(
            "init",
            "btn_entry",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_entry");
    assert!(e_out.is_ok(), "unexpected error: {:?}", e_out.error);
    assert_eq!(e_out.value, Some(serde_json::json!({ "ok": true })));

    sup.shutdown().await;
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn ui_modal_dismiss_and_on_modal_dispatch_work_and_validate_bounds() {
    let bridge = MockLuaHostBridge::new();
    let cfg = LuaRuntimeConfig {
        max_handlers_per_script: 3,
        ..LuaRuntimeConfig::default()
    };
    let sup = LuaSupervisor::spawn(cfg, bridge.clone()).expect("spawn supervisor");

    let script = r#"
        deck:on("btn_open", { events = { "short_click", "long_press" } }, function(ctx, event)
            local meta = ctx:meta()
            local ok1, err1 = ctx:ui():modal({
                id = "picker_a",
                title = "Pick Agent",
                subtitle = "2 waiting",
                timeout_ms = 15000,
                items = {
                    { id = "block:1", label = "codex (main)", sublabel = "Needs approval", badge = "WAIT", accent = 0xF59E0B, disabled = false },
                    { id = "block:2", label = "agy (lab)", badge = "NEW", accent_rgb = 0x10B981 },
                }
            })
            if not ok1 then return nil, err1 end
            local ok_b, err_b = ctx:ui():modal({
                id = "picker_b",
                title = "Broadcast",
                broadcast = true,
                items = { { id = "block:9", label = "all" } }
            })
            if not ok_b then return nil, err_b end
            local ok2, err2 = ctx:ui():dismiss_modal("picker_a")
            if not ok2 then return nil, err2 end
            local ok3, err3 = ctx:ui():dismiss_modal(nil, { broadcast = true })
            if not ok3 then return nil, err3 end
            return { event_kind = meta.event_kind, arg_kind = event and event.kind or nil }
        end)

        deck:on("btn_default", function(ctx, ev)
            return { fired = true, kind = ev and ev.kind or ctx:meta().event_kind or "press" }
        end)

        deck:on("btn_bad", function(ctx)
            local ui = ctx:ui()
            local cases = {}
            local function check(name, opts)
                local ok, err = ui:modal(opts)
                cases[name] = (ok == nil and err ~= nil and err.code == "script_error")
            end
            check("empty_items", { id = "x", title = "T", items = {} })
            local thirteen = {}
            for i = 1, 13 do
                thirteen[i] = { id = "i" .. i, label = "L" .. i }
            end
            check("too_many_items", { id = "x", title = "T", items = thirteen })
            check("bad_id_len", { id = string.rep("a", 65), title = "T", items = { { id = "a", label = "L" } } })
            check("bad_id_ctrl", { id = "bad\nid", title = "T", items = { { id = "a", label = "L" } } })
            check("bad_title_len", { id = "x", title = string.rep("t", 65), items = { { id = "a", label = "L" } } })
            check("bad_sub_len", { id = "x", title = "T", subtitle = string.rep("s", 97), items = { { id = "a", label = "L" } } })
            check("bad_badge_len", { id = "x", title = "T", items = { { id = "a", label = "L", badge = string.rep("b", 17) } } })
            check("bad_accent", { id = "x", title = "T", items = { { id = "a", label = "L", accent = 0x1000000 } } })
            check("bad_timeout_hi", { id = "x", title = "T", timeout_ms = 60001, items = { { id = "a", label = "L" } } })
            check("bad_timeout_neg", { id = "x", title = "T", timeout_ms = -1, items = { { id = "a", label = "L" } } })
            check("empty_label", { id = "x", title = "T", items = { { id = "a", label = "   " } } })
            local d_ok, d_err = ui:dismiss_modal("")
            cases["bad_dismiss_empty"] = (d_ok == nil and d_err ~= nil and d_err.code == "script_error")
            return cases
        end)

        deck:on_modal("picker_a", { concurrency = "drop_if_running" }, function(ctx, sel)
            return {
                handler = 1,
                overlay_id = sel.overlay_id,
                id = sel.id,
                item_id = sel.item_id,
                index = sel.index,
                zero_index = sel.zero_index,
                deck = ctx:meta().deck_id,
            }
        end)

        deck:on_modal("picker_a", function(ctx, sel)
            return { handler = 2, id = sel.id, index = sel.index }
        end)
    "#;

    let report = sup
        .load_or_reload_script("modal_test", script)
        .await
        .expect("load modal_test");
    assert_eq!(report.modal_handlers, vec!["picker_a".to_owned()]);

    // Enforces max_handlers cap on modal handlers
    let too_many_modal = r#"
        deck:on_modal("m1", function() end)
        deck:on_modal("m2", function() end)
        deck:on_modal("m3", function() end)
        deck:on_modal("m4", function() end)
    "#;
    assert!(
        sup.load_or_reload_script("modal_cap", too_many_modal)
            .await
            .is_err()
    );

    // H1/H3: `btn_open` opts into short_click/long_press -> ignores `press`
    let ignored_press = sup
        .invoke_widget_event(
            "modal_test",
            "btn_open",
            InteractionMeta::new("deck-9", "local", 7),
            serde_json::json!({ "kind": "press" }),
        )
        .await
        .expect("invoke btn_open press");
    assert_eq!(ignored_press.value, None);
    assert_eq!(bridge.inner.lock().expect("lock").modal_shows.len(), 0);

    // Default `deck:on` fires on press + slider, ignores short_click and long_press
    let def_ignored_lp = sup
        .invoke_widget_event(
            "modal_test",
            "btn_default",
            InteractionMeta::new("deck-9", "local", 7),
            serde_json::json!({ "kind": "long_press" }),
        )
        .await
        .expect("invoke btn_default long_press");
    assert_eq!(def_ignored_lp.value, None);
    let def_ignored_sc = sup
        .invoke_widget_event(
            "modal_test",
            "btn_default",
            InteractionMeta::new("deck-9", "local", 7),
            serde_json::json!({ "kind": "short_click" }),
        )
        .await
        .expect("invoke btn_default short_click");
    assert_eq!(def_ignored_sc.value, None);
    let def_press = sup
        .invoke_widget_event(
            "modal_test",
            "btn_default",
            InteractionMeta::new("deck-9", "local", 7),
            serde_json::json!({ "kind": "press" }),
        )
        .await
        .expect("invoke btn_default press");
    assert_eq!(
        def_press.value,
        Some(serde_json::json!({ "fired": true, "kind": "press" }))
    );

    // Invoke btn_open with event_kind = "long_press"
    let mut meta = InteractionMeta::new("deck-9", "local", 7);
    meta.event_kind = Some("long_press".to_owned());
    let open_out = sup
        .invoke_widget_event(
            "modal_test",
            "btn_open",
            meta,
            serde_json::json!({ "kind": "long_press" }),
        )
        .await
        .expect("invoke btn_open");
    assert!(open_out.is_ok(), "unexpected error: {:?}", open_out.error);
    assert_eq!(
        open_out.value,
        Some(serde_json::json!({ "event_kind": "long_press", "arg_kind": "long_press" }))
    );

    {
        let st = bridge.inner.lock().expect("lock");
        assert_eq!(st.modal_shows.len(), 2);
        let (did, bcast, ov) = &st.modal_shows[0];
        assert_eq!(did.as_deref(), Some("deck-9"));
        assert!(!*bcast);
        assert_eq!(ov.overlay_id, "picker_a");
        assert_eq!(ov.title, "Pick Agent");
        assert_eq!(ov.subtitle.as_deref(), Some("2 waiting"));
        assert_eq!(ov.timeout_ms, Some(15_000));
        assert_eq!(ov.items.len(), 2);
        assert_eq!(ov.items[0].id, "block:1");
        assert_eq!(ov.items[0].accent_rgb, Some(0xF5_9E0B));
        assert_eq!(ov.items[0].disabled, Some(false));
        assert_eq!(ov.items[1].accent_rgb, Some(0x10_B981));
        assert!(st.modal_shows[1].1);
        assert_eq!(
            st.modal_dismisses,
            vec![
                (
                    Some("deck-9".to_owned()),
                    false,
                    Some("picker_a".to_owned())
                ),
                (Some("deck-9".to_owned()), true, None),
            ]
        );
    }

    // Bridge error propagates as (nil, err)
    bridge.inner.lock().expect("lock").modal_show_err =
        Some(LuaHostErr::host_offline("no capable decks"));
    let mut err_meta = InteractionMeta::new("deck-9", "local", 7);
    err_meta.event_kind = Some("short_click".to_owned());
    let err_out = sup
        .invoke_widget_event(
            "modal_test",
            "btn_open",
            err_meta,
            serde_json::json!({ "kind": "short_click" }),
        )
        .await
        .expect("invoke btn_open err");
    assert_eq!(
        err_out.error.as_ref().map(|e| e.code),
        Some(LuaErrorCode::HostOffline)
    );
    bridge.inner.lock().expect("lock").modal_show_err = None;

    // Bounds validation
    let bad_out = sup
        .invoke_widget_event(
            "modal_test",
            "btn_bad",
            InteractionMeta::new("deck-9", "local", 7),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_bad");
    assert!(bad_out.is_ok(), "unexpected error: {:?}", bad_out.error);
    let obj = bad_out
        .value
        .expect("cases table")
        .as_object()
        .cloned()
        .expect("object");
    for (name, passed) in obj {
        assert_eq!(passed, serde_json::Value::Bool(true), "case {name} failed");
    }

    // Dispatch selection -> both modal handlers fire with 1-based `index` and 0-based `zero_index`
    let sel_outcomes = sup
        .dispatch_overlay_select("deck-9", "picker_a", "block:2", 1)
        .await
        .expect("dispatch_overlay_select");
    assert_eq!(sel_outcomes.len(), 2);
    assert_eq!(
        sel_outcomes[0].value,
        Some(serde_json::json!({
            "handler": 1,
            "overlay_id": "picker_a",
            "id": "block:2",
            "item_id": "block:2",
            "index": 2,
            "zero_index": 1,
            "deck": "deck-9"
        }))
    );
    assert_eq!(
        sel_outcomes[1].value,
        Some(serde_json::json!({ "handler": 2, "id": "block:2", "index": 2 }))
    );

    // Staging-only check: calling deck:on_modal inside handler fails cleanly
    let runtime_reg_script = r#"
        deck:on("btn_late", function()
            deck:on_modal("late", function() end)
        end)
    "#;
    sup.load_or_reload_script("late_modal", runtime_reg_script)
        .await
        .expect("load late_modal");
    let late_out = sup
        .invoke_widget_event(
            "late_modal",
            "btn_late",
            InteractionMeta::new("deck-9", "local", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke btn_late");
    assert!(!late_out.is_ok());

    sup.shutdown().await;
}

#[test]
fn bundled_scripts_pass_lua_syntax_check() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let scripts_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("scripts");
    for rel in [
        "init.lua",
        "components/pomodoro.lua",
        "components/quick_mixer.lua",
        "components/rex_agents.lua",
    ] {
        let path = scripts_root.join(rel);
        let src = std::fs::read_to_string(&path).expect("read script");
        openplaten_lua::check_lua_syntax(rel, &src)
            .unwrap_or_else(|(line, msg)| panic!("syntax error in {rel} (line {line:?}): {msg}"));
    }
}

#[derive(Default)]
struct RexMockState {
    rex_online: bool,
    sessions_json: String,
    window_json: String,
    status_by_block: HashMap<String, String>,
    exec_calls: Vec<Vec<String>>,
    modal_shows: Vec<(Option<String>, bool, OverlayShow)>,
    modal_show_err: Option<LuaHostErr>,
    toasts: Vec<String>,
    ui_patches: Vec<(String, serde_json::Value)>,
}

struct RexMockBridge {
    inner: Mutex<RexMockState>,
    pause_status_once: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl RexMockBridge {
    fn new(sessions_json: &str, window_json: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RexMockState {
                rex_online: true,
                sessions_json: sessions_json.to_owned(),
                window_json: window_json.to_owned(),
                ..RexMockState::default()
            }),
            pause_status_once: Mutex::new(None),
        })
    }
}

impl LuaHostBridge for RexMockBridge {
    fn host_action<'a>(
        &'a self,
        _ctx_meta: &'a InteractionMeta,
        _target_id: &'a str,
        _cmd: HostActionCmd,
    ) -> BoxFuture<'a, Result<serde_json::Value, LuaHostErr>> {
        Box::pin(async { Ok(serde_json::Value::Null) })
    }

    fn ui_patch<'a>(
        &'a self,
        widget_id: &'a str,
        patch_json: serde_json::Value,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner
                .lock()
                .expect("lock")
                .ui_patches
                .push((widget_id.to_owned(), patch_json));
            Ok(())
        })
    }

    fn ui_toast<'a>(
        &'a self,
        message: &'a str,
        _duration_ms: u32,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            self.inner
                .lock()
                .expect("lock")
                .toasts
                .push(message.to_owned());
            Ok(())
        })
    }

    fn ui_switch_tab<'a>(&'a self, _tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async { Ok(()) })
    }

    fn ui_push_layer(
        &self,
        _layer_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>> {
        Box::pin(async { Ok(()) })
    }

    fn ui_pop_layer<'a>(&'a self, _tab_id: &'a str) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async { Ok(()) })
    }

    fn ui_push_overlay(
        &self,
        _overlay_json: serde_json::Value,
    ) -> BoxFuture<'_, Result<(), LuaHostErr>> {
        Box::pin(async { Ok(()) })
    }

    fn show_overlay<'a>(
        &'a self,
        deck_id: Option<&'a str>,
        broadcast: bool,
        overlay: OverlayShow,
    ) -> BoxFuture<'a, Result<(), LuaHostErr>> {
        Box::pin(async move {
            let mut g = self.inner.lock().expect("lock");
            if let Some(err) = g.modal_show_err.clone() {
                return Err(err);
            }
            g.modal_shows
                .push((deck_id.map(str::to_owned), broadcast, overlay));
            Ok(())
        })
    }

    fn http_request(
        &self,
        _opts: HttpRequestOpts,
    ) -> BoxFuture<'_, Result<HttpResponse, LuaHostErr>> {
        Box::pin(async { Err(LuaHostErr::unsupported("no http")) })
    }

    fn exec_process(&self, req: ExecRequest) -> BoxFuture<'_, Result<ExecResponse, LuaHostErr>> {
        Box::pin(async move {
            let pause_pair = if req.args.iter().any(|a| a == "program_status") {
                self.pause_status_once.lock().expect("lock").take()
            } else {
                None
            };
            let (online, stdout) = {
                let mut g = self.inner.lock().expect("lock");
                g.exec_calls.push(req.args.clone());
                let out = if req.args.iter().any(|a| a == "ls")
                    && req.args.iter().any(|a| a == "window")
                {
                    g.window_json.clone()
                } else if req.args.iter().any(|a| a == "client") {
                    r#"{"clients":[{"client_id":"client:win1","info":{"kind":"app","name":"rex-win32","platform":"windows"}}]}"#.to_owned()
                } else if req.args.iter().any(|a| a == "ls") {
                    g.sessions_json.clone()
                } else if req.args.iter().any(|a| a == "program_status") {
                    let bid = req
                        .args
                        .iter()
                        .position(|a| a == "-b")
                        .and_then(|i| req.args.get(i + 1))
                        .cloned()
                        .unwrap_or_default();
                    g.status_by_block
                        .get(&bid)
                        .cloned()
                        .unwrap_or_else(|| r#"{"records":[]}"#.to_owned())
                } else {
                    "{}".to_owned()
                };
                (g.rex_online, out)
            };
            if let Some((hit, resume)) = pause_pair {
                hit.notify_one();
                resume.notified().await;
            }
            if !online {
                return Ok(ExecResponse {
                    ok: false,
                    exit_code: Some(1),
                    stdout: String::new(),
                    stderr: "rex offline".to_owned(),
                });
            }
            Ok(ExecResponse {
                ok: true,
                exit_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        })
    }
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn rex_agents_picker_behavioral_suite() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script_path = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("scripts/components/rex_agents.lua");
    let raw_src = std::fs::read_to_string(&script_path).expect("read rex_agents.lua");
    let fast_src = raw_src.replace("POLL_INTERVAL_MS = 3000", "POLL_INTERVAL_MS = 60");

    let sessions_json = r#"{"sessions":[{"session_id":"session:s1","label":"silent-river"}]}"#;
    let window_json = r#"{
        "active_window_id":"window:w1",
        "windows":[{
            "window_id":"window:w1",
            "focused_block_id":"block:b1",
            "layers":[{"blocks":[
                {"creator_name":"com.superlogical.terminal","block_id":"block:b1"},
                {"creator_name":"com.superlogical.terminal","block_id":"block:b2"}
            ]}]
        }]
    }"#;
    let bridge = RexMockBridge::new(sessions_json, window_json);
    let sup = LuaSupervisor::spawn(LuaRuntimeConfig::default(), bridge.clone()).expect("spawn");
    sup.load_or_reload_script("rex_agents", fast_src)
        .await
        .expect("load rex_agents");

    // 1. Wait for initial poll (seeds baseline_ready = true)
    for _ in 0..40 {
        if sup
            .state_store()
            .get("rex_agents", "baseline_ready")
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 2. L2 + H1: 1 unique block (block:b1) with 2 attention records jumps straight on short_click; press ignored!
    bridge.inner.lock().expect("lock").status_by_block.insert(
        "block:b1".to_owned(),
        r#"{"records":[
            {"id":"r1","state":"blocked","app":"codex","msg":"Approve tool","updated_at":"2026-12-27T06:00:00Z"},
            {"id":"r2","state":"error","app":"codex","msg":"Stderr warn","updated_at":"2026-12-27T06:00:01Z"}
        ]}"#
        .to_owned(),
    );
    tokio::time::sleep(Duration::from_millis(120)).await;

    let press_ignored = sup
        .invoke_widget_event(
            "rex_agents",
            "btn_rex_focus",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::json!({ "kind": "press" }),
        )
        .await
        .expect("press ignored");
    assert_eq!(press_ignored.value, None);

    let sc_res = sup
        .invoke_widget_event(
            "rex_agents",
            "btn_rex_focus",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::json!({ "kind": "short_click" }),
        )
        .await
        .expect("short_click single unique block");
    assert_eq!(
        sc_res.value.as_ref().and_then(|v| v.get("focused")),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(bridge.inner.lock().expect("lock").modal_shows.len(), 0);

    // 3. Long press opens modal prioritized (WAIT -> ERR -> NEW -> RUN)
    bridge.inner.lock().expect("lock").status_by_block.insert(
        "block:b2".to_owned(),
        r#"{"records":[
            {"id":"r9","state":"done","app":"agy","title":"Build passed","updated_at":"2026-12-27T06:05:00Z"}
        ]}"#
        .to_owned(),
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    let lp_res = sup
        .invoke_widget_event(
            "rex_agents",
            "btn_rex_focus",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::json!({ "kind": "long_press" }),
        )
        .await
        .expect("long_press opens modal");
    assert_eq!(
        lp_res.value.as_ref().and_then(|v| v.get("modal_opened")),
        Some(&serde_json::Value::Bool(true))
    );
    {
        let st = bridge.inner.lock().expect("lock");
        let (did, bcast, ov) = st.modal_shows.last().expect("modal shown");
        assert_eq!(did.as_deref(), Some("deck-1"));
        assert!(!*bcast);
        assert_eq!(ov.items.len(), 2);
        assert_eq!(ov.items[0].id, "block:b1");
        assert_eq!(ov.items[0].badge.as_deref(), Some("WAIT"));
        assert_eq!(ov.items[1].id, "block:b2");
        assert_eq!(ov.items[1].badge.as_deref(), Some("NEW"));
    }

    // 4. M1: Interleaved poll + focus_pane (`read_acks`) must NOT resurrect block:b2 to done_unread
    let hit = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    *bridge.pause_status_once.lock().expect("lock") = Some((Arc::clone(&hit), Arc::clone(&resume)));
    hit.notified().await; // poll is now suspended inside program_status exec
    let pick_res = sup
        .dispatch_overlay_select("deck-1", "rex_agents_picker", "block:b2", 1)
        .await
        .expect("select block:b2 while poll suspended");
    assert_eq!(
        pick_res[0].value.as_ref().and_then(|v| v.get("focused")),
        Some(&serde_json::Value::Bool(true))
    );
    resume.notify_one();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let unread_after = sup
        .state_store()
        .get("rex_agents", "unread_done_panes")
        .map(|(_, v)| v)
        .unwrap_or(serde_json::json!([]));
    let unread_len = unread_after
        .as_array()
        .map(Vec::len)
        .or_else(|| unread_after.as_object().map(serde_json::Map::len));
    assert_eq!(
        unread_len,
        Some(0),
        "read_acks must prevent in-flight poll from resurrecting block:b2 (got {unread_after})"
    );

    // 5. M2: on_modal prefers live polled list over stale picker_panes snapshot
    let _ = sup.state_store().set(
        "rex_agents",
        "picker_panes",
        serde_json::json!([{
            "session_id": "session:s1",
            "window_id": "window:stale",
            "block_id": "block:b1",
            "state": "blocked",
            "app": "codex"
        }]),
    );
    bridge.inner.lock().expect("lock").exec_calls.clear();
    let live_pick = sup
        .dispatch_overlay_select("deck-1", "rex_agents_picker", "block:b1", 0)
        .await
        .expect("select live block:b1");
    assert_eq!(
        live_pick[0].value.as_ref().and_then(|v| v.get("window_id")),
        Some(&serde_json::json!("window:w1"))
    );

    // 6. M3/M4: Fallback cycles candidates when ui:modal returns unsupported (older firmware)
    bridge.inner.lock().expect("lock").modal_show_err =
        Some(LuaHostErr::unsupported("no CAP_OVERLAY_MODAL"));
    let fb_res = sup
        .invoke_widget_event(
            "rex_agents",
            "btn_rex_focus",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::json!({ "kind": "long_press" }),
        )
        .await
        .expect("fallback on modal error");
    assert_eq!(
        fb_res.value.as_ref().and_then(|v| v.get("modal_fallback")),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        fb_res.value.as_ref().and_then(|v| v.get("focused")),
        Some(&serde_json::Value::Bool(true))
    );
    bridge.inner.lock().expect("lock").modal_show_err = None;

    // 7. M7: When rex goes offline, handle_focus_tap toasts "Rex offline" instead of stale panes
    bridge.inner.lock().expect("lock").rex_online = false;
    bridge.inner.lock().expect("lock").toasts.clear();
    tokio::time::sleep(Duration::from_millis(140)).await;
    let off_res = sup
        .invoke_widget_event(
            "rex_agents",
            "btn_rex_focus",
            InteractionMeta::new("deck-1", "local", 1),
            serde_json::json!({ "kind": "short_click" }),
        )
        .await
        .expect("offline tap");
    assert_eq!(
        off_res.value.as_ref().and_then(|v| v.get("offline")),
        Some(&serde_json::Value::Bool(true))
    );
    assert!(
        bridge
            .inner
            .lock()
            .expect("lock")
            .toasts
            .iter()
            .any(|t| t == "Rex offline")
    );

    sup.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn upload_image_ssrf_bytes_and_get_media() {
    let bridge = MockLuaHostBridge::new();
    let sup = LuaSupervisor::spawn(
        LuaRuntimeConfig::default(),
        Arc::clone(&bridge) as Arc<dyn LuaHostBridge>,
    )
    .expect("spawn supervisor");

    let script = r#"
        return {
            run = function(ctx)
                -- SSRF URLs must be rejected before calling bridge.upload_image
                local u1, e1 = ctx:ui():upload_image({ url = "http://127.0.0.1:4170/art.png" })
                assert(u1 == nil and e1.code == "permission_denied", "loopback URL must be blocked")

                local u2, e2 = ctx:ui():upload_image({ url = "http://169.254.169.254/meta.png" })
                assert(u2 == nil and e2.code == "permission_denied", "metadata URL must be blocked")

                local u3, e3 = ctx:ui():upload_image({ url = "file:///etc/passwd" })
                assert(u3 == nil and e3.code == "permission_denied", "file:// URL must be blocked")

                -- Mutually exclusive / missing source validation
                local u4, e4 = ctx:ui():upload_image({})
                assert(u4 == nil and e4.code == "script_error", "empty opts must fail")

                local u5, e5 = ctx:ui():upload_image({ url = "https://example.com/a.jpg", bytes = "abc" })
                assert(u5 == nil and e5.code == "script_error", "both url and bytes must fail")

                -- Invalid fit / format validation
                local u6, e6 = ctx:ui():upload_image({ bytes = "<svg/>", fit = "tile" })
                assert(u6 == nil and e6.code == "script_error", "bad fit must fail")

                local u7, e7 = ctx:ui():upload_image({ bytes = "<svg/>", format = "rgba8888" })
                assert(u7 == nil and e7.code == "script_error", "bad format must fail")

                -- Valid URL clamps dimensions into 1..=600
                local ok_url, err_url = ctx:ui():upload_image({
                    url = "https://example.com/cover.jpg",
                    width = 999,
                    height = 0,
                    fit = "cover",
                    format = "rgb565",
                    timeout_ms = 5000,
                })
                assert(err_url == nil and ok_url.hash16 == "0123456789abcdef0123456789abcdef")
                assert(ok_url.width == 600 and ok_url.height == 1)

                -- Raw non-UTF-8 binary bytes work without UTF-8 validation errors
                local raw_bin = "\x89PNG\r\n\x1a\n\x00\xff\xfe"
                local ok_bytes, err_bytes = ctx:ui():upload_image({
                    bytes = raw_bin,
                    width = 120,
                    height = 120,
                    format = "rgb565a8",
                })
                assert(err_bytes == nil and ok_bytes.width == 120 and ok_bytes.height == 120)

                -- Idle media returns nil
                local idle, idle_err = ctx:get_media()
                assert(idle == nil and idle_err == nil)

                return { passed = true }
            end,
            check_media = function(ctx)
                local m, err = ctx:get_media()
                assert(err == nil and type(m) == "table")
                assert(m.title == "Track One" and m.artist == "Artist A" and m.album == "Album Z")
                assert(m.is_playing == true and m.source_app == "TIDAL.exe")
                assert(m.art_src_w == 80 and m.art_src_h == 80 and m.art_target_dim == 384)
                return m
            end,
        }
    "#;

    sup.load_or_reload_script("upload_and_media", script)
        .await
        .expect("load script");

    let out = sup
        .invoke_widget_event(
            "upload_and_media",
            "run",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke run");
    assert!(out.is_ok(), "run failed: {:?}", out.error);

    let uploads = bridge.inner.lock().expect("lock").upload_calls.clone();
    assert_eq!(uploads.len(), 2);
    assert_eq!(
        uploads[0].url.as_deref(),
        Some("https://example.com/cover.jpg")
    );
    assert_eq!(uploads[0].width, Some(600));
    assert_eq!(uploads[0].height, Some(1));
    assert_eq!(uploads[0].fit.as_deref(), Some("cover"));
    assert_eq!(uploads[0].format.as_deref(), Some("rgb565"));
    assert_eq!(uploads[0].timeout_ms, Some(5000));
    assert_eq!(
        uploads[1].bytes.as_deref(),
        Some(b"\x89PNG\r\n\x1a\n\x00\xff\xfe".as_slice())
    );
    assert_eq!(uploads[1].format.as_deref(), Some("rgb565a8"));

    bridge.inner.lock().expect("lock").media_snapshot = Some(LuaMediaSnapshot {
        title: "Track One".to_owned(),
        artist: "Artist A".to_owned(),
        album: "Album Z".to_owned(),
        is_playing: true,
        source_id: Some("TIDAL.exe#1".to_owned()),
        source_app: Some("TIDAL.exe".to_owned()),
        source_label: "TIDAL".to_owned(),
        art_hash16: Some("abcdef0123456789abcdef0123456789".to_owned()),
        art_src_w: Some(80),
        art_src_h: Some(80),
        art_target_dim: 384,
    });
    let media_out = sup
        .invoke_widget_event(
            "upload_and_media",
            "check_media",
            InteractionMeta::new("deck-1", "pc", 1),
            serde_json::Value::Null,
        )
        .await
        .expect("invoke check_media");
    assert!(
        media_out.is_ok(),
        "check_media failed: {:?}",
        media_out.error
    );

    sup.shutdown().await;
}
