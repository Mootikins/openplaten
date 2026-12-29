//! Unit and integration tests for `openplaten-agent`:
//! - Default local `CapabilityPolicy` security enforcement & allowlists
//! - `ActiveKeyLeaseManager` & `AgentExecutor` stuck-key safety (zero stuck keys)
//! - Cross-platform `Modifier::Mod` resolution and Windows PC AT Set 1 scancode mapping
//! - Concurrency safety and error taxonomy checks
//! - Safe read-only Windows native backend smoke test (`sysinfo`, `GetLastInputInfo`, `GetForegroundWindow`)

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use openplaten_agent::backend::stub::StubBackend;
use openplaten_agent::{
    ActionContext, ActiveKeyLeaseManager, AgentCommand, AgentError, AgentExecutor, AgentResponse,
    ApprovedApp, Capability, CapabilityPolicy, CapabilityState, ForegroundAppInfo, HostStats,
    HotkeyMode, HotkeySpec, KeyCode, LogicalKey, MAX_KEYS_PER_LEASE, MediaCmd, MockEvent,
    MockOsBackend, Modifier, NamedLogicalKey, OsBackend, PhysicalKey, ResolvedModifier, TargetOs,
    VolumeState, VolumeTarget, WindowsScancode,
};
use openplaten_protocol::ProtoErrorCode;
use uuid::Uuid;

fn test_ctx(session: u64) -> ActionContext {
    ActionContext {
        deck_id: "deck-01".to_owned(),
        interaction_id: Uuid::new_v4(),
        scene_revision: 7,
        target_id: "pc-main".to_owned(),
        target_session: session,
        deadline: None,
    }
}

#[tokio::test]
async fn default_policy_allows_only_health_telemetry_and_denies_privileged_actions() {
    let backend = MockOsBackend::new(TargetOs::Windows);
    let executor = AgentExecutor::new(backend, CapabilityPolicy::default());
    let ctx = test_ctx(1);

    // HealthTelemetry is allowed post-pairing by default.
    let stats = executor
        .execute(&ctx, AgentCommand::GetStats)
        .await
        .expect("GetStats should be allowed by default");
    assert!(matches!(stats, AgentResponse::Stats(_)));

    let idle = executor
        .execute(&ctx, AgentCommand::GetIdleMs)
        .await
        .expect("GetIdleMs should be allowed by default");
    assert_eq!(idle, AgentResponse::IdleMs(1_250));

    // All privileged & opt-in capabilities must be denied by default.
    let denied_cases: Vec<(AgentCommand, Capability)> = vec![
        (
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Physical(PhysicalKey::KeyC),
                mods: vec![Modifier::Mod],
                press_or_tap: HotkeyMode::Tap,
            },
            Capability::ArbitraryKeyboard,
        ),
        (
            AgentCommand::KeyHold {
                lease_id: Uuid::new_v4(),
                keys: vec![KeyCode::Physical(PhysicalKey::Space)],
                mods: vec![Modifier::Shift],
                ttl_ms: Some(1_000),
            },
            Capability::ArbitraryKeyboard,
        ),
        (
            AgentCommand::TypeText {
                text: "hello".to_owned(),
            },
            Capability::ArbitraryText,
        ),
        (
            AgentCommand::RunShell {
                command: "whoami".to_owned(),
            },
            Capability::ShellExecution,
        ),
        (
            AgentCommand::RunProcess {
                executable: "notepad.exe".to_owned(),
                args: vec![],
            },
            Capability::ArbitraryProcess,
        ),
        (
            AgentCommand::NamedHotkey {
                id: "mute_discord".to_owned(),
                press_or_tap: HotkeyMode::Tap,
            },
            Capability::NamedHotkeys,
        ),
        (
            AgentCommand::LaunchApp {
                id_or_name: "obs".to_owned(),
            },
            Capability::ApprovedAppLaunch,
        ),
        (
            AgentCommand::Media(MediaCmd::PlayPause),
            Capability::MediaControl,
        ),
        (
            AgentCommand::VolumeSet {
                target: VolumeTarget::Master,
                level_0_to_1000: 500,
            },
            Capability::VolumeControl,
        ),
        (
            AgentCommand::VolumeStep {
                target: VolumeTarget::Master,
                delta: 50,
            },
            Capability::VolumeControl,
        ),
        (AgentCommand::GetForegroundApp, Capability::WindowMetadata),
    ];

    for (cmd, expected_cap) in denied_cases {
        let err = executor
            .execute(&ctx, cmd)
            .await
            .expect_err("command must be denied by default policy");
        match err {
            AgentError::PermissionDenied { capability, .. } => {
                assert_eq!(capability, expected_cap);
            }
            other => panic!("expected PermissionDenied({expected_cap}), got {other:?}"),
        }
    }

    // Crucially, zero OS side effects were ever dispatched to the backend.
    assert_eq!(executor.backend().events(), Vec::<MockEvent>::new());
}

#[tokio::test]
async fn local_allowlists_enforced_for_named_hotkeys_and_approved_apps() {
    let mut policy = CapabilityPolicy::default();
    policy.allow_named_hotkey(
        "mute_discord",
        HotkeySpec::physical(PhysicalKey::KeyM, [Modifier::Ctrl, Modifier::Shift]),
    );
    policy.allow_app(ApprovedApp {
        id: "obs".to_owned(),
        name: "OBS Studio".to_owned(),
        executable: PathBuf::from("C:\\Program Files\\obs-studio\\bin\\64bit\\obs64.exe"),
        args: vec!["--minimize-to-tray".to_owned()],
        working_dir: None,
    });

    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(10);

    // Allowlisted named hotkey succeeds even while ArbitraryKeyboard remains disabled.
    assert!(!executor.policy().arbitrary_keyboard);
    executor
        .execute(
            &ctx,
            AgentCommand::NamedHotkey {
                id: "mute_discord".to_owned(),
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect("allowlisted named hotkey should succeed");

    // Non-allowlisted named hotkey is denied.
    let err = executor
        .execute(
            &ctx,
            AgentCommand::NamedHotkey {
                id: "format_disk".to_owned(),
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect_err("unlisted named hotkey must be denied");
    assert!(matches!(
        err,
        AgentError::PermissionDenied {
            capability: Capability::NamedHotkeys,
            ..
        }
    ));

    // Allowlisted app succeeds by id and by case-insensitive display name.
    executor
        .execute(
            &ctx,
            AgentCommand::LaunchApp {
                id_or_name: "obs".to_owned(),
            },
        )
        .await
        .expect("allowlisted app by id should succeed");
    executor
        .execute(
            &ctx,
            AgentCommand::LaunchApp {
                id_or_name: "obs studio".to_owned(),
            },
        )
        .await
        .expect("allowlisted app by name should succeed");

    // Non-allowlisted app is denied.
    let err = executor
        .execute(
            &ctx,
            AgentCommand::LaunchApp {
                id_or_name: "powershell".to_owned(),
            },
        )
        .await
        .expect_err("unlisted app must be denied");
    assert!(matches!(
        err,
        AgentError::PermissionDenied {
            capability: Capability::ApprovedAppLaunch,
            ..
        }
    ));

    // Revoking capability flag disables launch without deleting allowlist entries.
    executor.modify_policy(|p| p.revoke(Capability::ApprovedAppLaunch));
    let err = executor
        .execute(
            &ctx,
            AgentCommand::LaunchApp {
                id_or_name: "obs".to_owned(),
            },
        )
        .await
        .expect_err("revoked capability must block even allowlisted app");
    assert!(matches!(
        err,
        AgentError::PermissionDenied {
            capability: Capability::ApprovedAppLaunch,
            ..
        }
    ));
}

#[tokio::test]
async fn policy_bounds_and_json_defaults_are_enforced() {
    // Omitted fields in JSON must deserialize to safe restrictive defaults.
    let parsed = CapabilityPolicy::from_json_str("{}").expect("empty JSON should parse cleanly");
    assert_eq!(parsed, CapabilityPolicy::default());
    assert!(parsed.health_telemetry);
    assert!(!parsed.arbitrary_keyboard);
    assert!(!parsed.arbitrary_text);
    assert!(!parsed.arbitrary_process);
    assert!(!parsed.shell_execution);
    assert!(parsed.block_input_when_locked);

    let json = parsed.to_json_pretty().expect("serialize policy");
    let roundtrip = CapabilityPolicy::from_json_str(&json).expect("deserialize roundtrip");
    assert_eq!(parsed, roundtrip);

    // Text length cap & volume bounds check.
    let mut policy = CapabilityPolicy {
        max_text_len: 8,
        ..CapabilityPolicy::default()
    };
    policy.grant(Capability::ArbitraryText);
    policy.grant(Capability::VolumeControl);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(1);

    let err = executor
        .execute(
            &ctx,
            AgentCommand::TypeText {
                text: "123456789".to_owned(),
            },
        )
        .await
        .expect_err("overlong text must be denied");
    assert_eq!(err.error_code(), "permission_denied");
    assert_eq!(err.to_proto_error_code(), ProtoErrorCode::Unauth);

    let err = executor
        .execute(
            &ctx,
            AgentCommand::VolumeSet {
                target: VolumeTarget::Master,
                level_0_to_1000: 1001,
            },
        )
        .await
        .expect_err("volume > 1000 must fail validation");
    assert_eq!(err.error_code(), "stale_context");
}

#[test]
fn lease_manager_refcounts_shared_modifiers_ttl_expiry_and_session_isolation() {
    let mut mgr = ActiveKeyLeaseManager::with_config(Duration::from_secs(10), 4);
    let t0 = Instant::now();

    let lease_a = Uuid::new_v4();
    let lease_b = Uuid::new_v4();
    let lease_c = Uuid::new_v4();

    let ctrl = KeyCode::Physical(PhysicalKey::LeftControl);
    let shift = KeyCode::Physical(PhysicalKey::LeftShift);
    let key_c = KeyCode::Physical(PhysicalKey::KeyC);
    let key_v = KeyCode::Physical(PhysicalKey::KeyV);

    // Lease A (session 1): [KeyC, Ctrl, Ctrl] -> deduplicated & ordered [Ctrl, KeyC], TTL clamped to 10s.
    let res_a = mgr
        .acquire_lease_at(
            1,
            lease_a,
            vec![key_c, ctrl, ctrl],
            Some(Duration::from_secs(999)),
            t0,
        )
        .expect("acquire lease A");
    assert_eq!(res_a.effective_ttl, Duration::from_secs(10));
    assert_eq!(res_a.keys_to_press, vec![ctrl, key_c]);
    assert_eq!(res_a.keys_to_release, Vec::<KeyCode>::new());

    // Lease B (session 1): [Ctrl, KeyV] with 2s TTL -> Ctrl already held, only KeyV pressed!
    let res_b = mgr
        .acquire_lease_at(
            1,
            lease_b,
            vec![ctrl, key_v],
            Some(Duration::from_secs(2)),
            t0,
        )
        .expect("acquire lease B");
    assert_eq!(res_b.keys_to_press, vec![key_v]);
    assert_eq!(mgr.active_lease_count(), 2);
    assert_eq!(mgr.held_key_count(), 3);

    // Lease C (session 2): [Shift, Ctrl] with 5s TTL -> only Shift newly pressed.
    let res_c = mgr
        .acquire_lease_at(
            2,
            lease_c,
            vec![shift, ctrl],
            Some(Duration::from_secs(5)),
            t0,
        )
        .expect("acquire lease C");
    assert_eq!(res_c.keys_to_press, vec![shift]);

    // At t0 + 2s, Lease B expires -> only KeyV releases (Ctrl still held by A & C).
    let expired = mgr.reap_expired_at(t0 + Duration::from_secs(2));
    assert_eq!(expired, vec![key_v]);
    assert!(mgr.is_key_held(&ctrl));
    assert!(!mgr.is_key_held(&key_v));

    // Dropping session 1 releases Lease A -> KeyC releases, Ctrl still held by session 2 (Lease C).
    let s1_released = mgr.release_session(1);
    assert_eq!(s1_released, vec![key_c]);
    assert!(mgr.is_key_held(&ctrl));
    assert!(mgr.is_key_held(&shift));

    // Dropping session 2 releases Lease C -> both Ctrl and Shift release; zero held keys!
    let s2_released = mgr.release_session(2);
    assert_eq!(s2_released.len(), 2);
    assert!(s2_released.contains(&ctrl));
    assert!(s2_released.contains(&shift));
    assert_eq!(mgr.active_lease_count(), 0);
    assert_eq!(mgr.held_key_count(), 0);
}

#[test]
fn lease_manager_replace_and_capacity_bounds() {
    let mut mgr = ActiveKeyLeaseManager::with_config(Duration::from_secs(5), 2);
    let t0 = Instant::now();
    let l1 = Uuid::new_v4();
    let l2 = Uuid::new_v4();
    let l3 = Uuid::new_v4();

    let ctrl = KeyCode::Physical(PhysicalKey::LeftControl);
    let key_a = KeyCode::Physical(PhysicalKey::KeyA);
    let key_b = KeyCode::Physical(PhysicalKey::KeyB);

    let _ = mgr
        .acquire_lease_at(1, l1, vec![ctrl, key_a], None, t0)
        .expect("l1");
    // Replacing l1 with [ctrl, key_b] must press only key_b and release only key_a (no ctrl bounce).
    let diff = mgr
        .acquire_lease_at(1, l1, vec![ctrl, key_b], None, t0)
        .expect("replace l1");
    assert_eq!(diff.keys_to_press, vec![key_b]);
    assert_eq!(diff.keys_to_release, vec![key_a]);

    let _ = mgr
        .acquire_lease_at(1, l2, vec![key_a], None, t0)
        .expect("l2");
    // 3rd distinct lease hits capacity limit (max 2).
    let err = mgr
        .acquire_lease_at(1, l3, vec![key_b], None, t0)
        .expect_err("capacity limit must reject 3rd lease");
    assert_eq!(err.error_code(), "stale_context");

    // Emergency release_all clears everything, regular keys before modifiers.
    let all = mgr.release_all();
    assert_eq!(all.len(), 3);
    assert_eq!(*all.last().expect("modifier last"), ctrl);
    assert_eq!(mgr.active_lease_count(), 0);
    assert_eq!(mgr.held_key_count(), 0);
}

#[tokio::test]
async fn executor_releases_all_keys_on_session_drop_and_desktop_lock() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::with_lease_config(
        MockOsBackend::new(TargetOs::Windows),
        policy,
        Duration::from_millis(200),
        16,
    );

    // 1. Session drop releases all keys for that session.
    let ctx_s1 = test_ctx(101);
    let lease1 = Uuid::new_v4();
    let resp = executor
        .execute(
            &ctx_s1,
            AgentCommand::KeyHold {
                lease_id: lease1,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyW)],
                mods: vec![Modifier::Shift],
                ttl_ms: Some(150),
            },
        )
        .await
        .expect("hold W+Shift");
    assert_eq!(
        resp,
        AgentResponse::KeyLeaseGranted {
            lease_id: lease1,
            expires_in_ms: 150,
        }
    );
    assert_eq!(executor.held_key_count(), 2);
    assert_eq!(executor.backend().currently_pressed_keys().len(), 2);

    let released = executor
        .release_session(101)
        .await
        .expect("release session");
    assert_eq!(released, 2);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());

    // 2. Desktop lock immediately releases held keys and blocks new input injection.
    let lease2 = Uuid::new_v4();
    executor
        .execute(
            &ctx_s1,
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Physical(PhysicalKey::KeyR),
                mods: vec![Modifier::Ctrl],
                press_or_tap: HotkeyMode::Press {
                    lease_id: lease2,
                    ttl_ms: Some(200),
                },
            },
        )
        .await
        .expect("hold Ctrl+R");
    assert_eq!(executor.backend().currently_pressed_keys().len(), 2);

    executor.backend().set_desktop_locked(true);
    let err = executor
        .execute(
            &ctx_s1,
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Physical(PhysicalKey::KeyA),
                mods: vec![],
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect_err("input must be blocked when desktop is locked");
    assert!(matches!(
        err,
        AgentError::PermissionDenied {
            capability: Capability::ArbitraryKeyboard,
            ..
        }
    ));
    // All previously held keys were released on lock!
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn executor_releases_keys_on_ttl_expiry_and_always_permits_release_all() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::with_lease_config(
        MockOsBackend::new(TargetOs::Windows),
        policy,
        Duration::from_millis(200),
        16,
    );
    let ctx_s1 = test_ctx(101);

    // 1. TTL expiration releases held keys automatically.
    let lease3 = Uuid::new_v4();
    executor
        .execute(
            &ctx_s1,
            AgentCommand::KeyHold {
                lease_id: lease3,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyD)],
                mods: vec![Modifier::Alt],
                ttl_ms: Some(50),
            },
        )
        .await
        .expect("hold Alt+D");
    assert_eq!(executor.backend().currently_pressed_keys().len(), 2);

    let reaped = executor
        .reap_expired_leases_at(Instant::now() + Duration::from_secs(1))
        .await
        .expect("reap expired");
    assert_eq!(reaped, 2);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());

    // 2. ReleaseAll STILL succeeds even after full revocation + desktop lock + expired deadline!
    let lease4 = Uuid::new_v4();
    executor
        .execute(
            &ctx_s1,
            AgentCommand::KeyHold {
                lease_id: lease4,
                keys: vec![KeyCode::Physical(PhysicalKey::Space)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(200),
            },
        )
        .await
        .expect("hold Ctrl+Space");
    executor.modify_policy(CapabilityPolicy::revoke_all_input);
    executor.backend().set_desktop_locked(true);

    let mut expired_ctx = test_ctx(101);
    expired_ctx.deadline = Some(SystemTime::UNIX_EPOCH);
    let released_resp = executor
        .execute(&expired_ctx, AgentCommand::ReleaseAll)
        .await
        .expect("ReleaseAll must never be blocked by policy, lock, or deadline");
    assert_eq!(released_resp, AgentResponse::KeysReleased { count: 2 });
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn executor_rolls_back_partial_key_down_failure_and_preserves_concurrent_modifier() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(7);

    // Inject failure on KeyC: Ctrl goes down, KeyC fails -> Ctrl must be rolled back (KeyUp)!
    executor
        .backend()
        .set_fail_key_down_on(Some(KeyCode::Physical(PhysicalKey::KeyC)));

    let lease_fail = Uuid::new_v4();
    let err = executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: lease_fail,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyC)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect_err("injected backend failure should propagate");
    assert!(matches!(err, AgentError::Platform(_)));
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());

    // Clear failure and verify Tap(Ctrl+C) does NOT release a concurrently held Ctrl.
    executor.backend().set_fail_key_down_on(None);
    executor.backend().clear_events();

    let hold_ctrl = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: hold_ctrl,
                keys: vec![KeyCode::Physical(PhysicalKey::LeftControl)],
                mods: vec![],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("hold Ctrl");

    executor
        .execute(
            &ctx,
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Physical(PhysicalKey::KeyC),
                mods: vec![Modifier::Ctrl],
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect("tap Ctrl+C while Ctrl is already held");

    // Ctrl must still be held down; KeyC was tapped and released.
    let pressed = executor.backend().currently_pressed_keys();
    assert_eq!(pressed.len(), 1);
    assert!(pressed.contains(&KeyCode::Physical(PhysicalKey::LeftControl)));

    // Releasing hold_ctrl finally brings pressed keys to 0.
    executor
        .execute(
            &ctx,
            AgentCommand::KeyRelease {
                lease_id: hold_ctrl,
            },
        )
        .await
        .expect("release hold_ctrl");
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn executor_concurrent_holds_and_release_all_are_race_safe() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);

    let keys = [
        PhysicalKey::KeyA,
        PhysicalKey::KeyS,
        PhysicalKey::KeyD,
        PhysicalKey::KeyF,
    ];

    let mut handles = Vec::new();
    for i in 0..16u64 {
        let exec = executor.clone();
        let key = keys[(i as usize) % keys.len()];
        handles.push(tokio::spawn(async move {
            let ctx = test_ctx(i % 4);
            let lease_id = Uuid::new_v4();
            let _ = exec
                .execute(
                    &ctx,
                    AgentCommand::KeyHold {
                        lease_id,
                        keys: vec![KeyCode::Physical(key)],
                        mods: vec![Modifier::Mod],
                        ttl_ms: Some(5_000),
                    },
                )
                .await;
            if i % 2 == 0 {
                let _ = exec
                    .execute(&ctx, AgentCommand::KeyRelease { lease_id })
                    .await;
            }
        }));
    }

    for handle in handles {
        handle.await.expect("task join");
    }

    let _ = executor.release_all().await.expect("final release_all");
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn expired_action_deadline_returns_timeout() {
    let executor = AgentExecutor::new(
        MockOsBackend::new(TargetOs::Windows),
        CapabilityPolicy::default(),
    );
    let mut ctx = test_ctx(1);
    ctx.deadline = Some(SystemTime::now() - Duration::from_secs(1));

    let err = executor
        .execute(&ctx, AgentCommand::GetStats)
        .await
        .expect_err("expired deadline must fail with Timeout");
    assert_eq!(err.error_code(), "timeout");
}

#[tokio::test]
async fn hotkey_mod_resolves_per_target_os() {
    // Pure unit checks for Modifier::Mod resolution.
    assert_eq!(
        Modifier::Mod.resolve(TargetOs::Windows),
        ResolvedModifier::Ctrl
    );
    assert_eq!(
        Modifier::Mod.resolve(TargetOs::Linux),
        ResolvedModifier::Ctrl
    );
    assert_eq!(
        Modifier::Mod.resolve(TargetOs::MacOs),
        ResolvedModifier::Meta
    );

    // Deduplication when Mod + Ctrl are both specified on Windows.
    let spec = HotkeySpec::physical(PhysicalKey::KeyC, [Modifier::Mod, Modifier::Ctrl]);
    assert_eq!(
        spec.resolve_modifiers(TargetOs::Windows),
        vec![PhysicalKey::LeftControl]
    );
    assert_eq!(
        spec.resolve_modifiers(TargetOs::MacOs),
        vec![PhysicalKey::LeftMeta, PhysicalKey::LeftControl]
    );

    // Verify executor emits LeftMeta on macOS and LeftControl on Windows.
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);

    let mac_exec = AgentExecutor::new(MockOsBackend::new(TargetOs::MacOs), policy.clone());
    mac_exec
        .execute(
            &test_ctx(1),
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Logical(LogicalKey::Char('s')),
                mods: vec![Modifier::Mod],
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect("macOS Mod+S tap");
    assert_eq!(
        mac_exec.backend().events(),
        vec![
            MockEvent::KeyDown(KeyCode::Physical(PhysicalKey::LeftMeta)),
            MockEvent::KeyDown(KeyCode::Logical(LogicalKey::Char('s'))),
            MockEvent::KeyUp(KeyCode::Logical(LogicalKey::Char('s'))),
            MockEvent::KeyUp(KeyCode::Physical(PhysicalKey::LeftMeta)),
        ]
    );

    let win_exec = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    win_exec
        .execute(
            &test_ctx(1),
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Logical(LogicalKey::Named(NamedLogicalKey::Enter)),
                mods: vec![Modifier::Mod],
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect("Windows Mod+Enter tap");
    assert_eq!(
        win_exec.backend().events(),
        vec![
            MockEvent::KeyDown(KeyCode::Physical(PhysicalKey::LeftControl)),
            MockEvent::KeyDown(KeyCode::Physical(PhysicalKey::Enter)),
            MockEvent::KeyUp(KeyCode::Physical(PhysicalKey::Enter)),
            MockEvent::KeyUp(KeyCode::Physical(PhysicalKey::LeftControl)),
        ]
    );
}

#[test]
fn windows_scancode_and_media_vk_mapping_match_pc_at_set_1() {
    // PC AT Set 1 hardware scancode spot-checks (standard vs extended 0xE0 vs VK_MEDIA).
    assert_eq!(
        PhysicalKey::Escape.to_windows_scancode(),
        Some(WindowsScancode::standard(0x01))
    );
    assert_eq!(
        PhysicalKey::KeyA.to_windows_scancode(),
        Some(WindowsScancode::standard(0x1E))
    );
    assert_eq!(
        PhysicalKey::Enter.to_windows_scancode(),
        Some(WindowsScancode::standard(0x1C))
    );
    assert_eq!(
        PhysicalKey::LeftControl.to_windows_scancode(),
        Some(WindowsScancode::standard(0x1D))
    );
    assert_eq!(
        PhysicalKey::RightControl.to_windows_scancode(),
        Some(WindowsScancode::extended(0x1D))
    );
    assert_eq!(
        PhysicalKey::LeftMeta.to_windows_scancode(),
        Some(WindowsScancode::extended(0x5B))
    );
    assert_eq!(
        PhysicalKey::ArrowUp.to_windows_scancode(),
        Some(WindowsScancode::extended(0x48))
    );
    assert_eq!(
        PhysicalKey::Delete.to_windows_scancode(),
        Some(WindowsScancode::extended(0x53))
    );
    assert_eq!(
        PhysicalKey::NumpadEnter.to_windows_scancode(),
        Some(WindowsScancode::extended(0x1C))
    );
    assert_eq!(
        PhysicalKey::F24.to_windows_scancode(),
        Some(WindowsScancode::standard(0x76))
    );
    assert_eq!(
        PhysicalKey::RawScancode {
            code: 0x65,
            extended: true
        }
        .to_windows_scancode(),
        Some(WindowsScancode::extended(0x65))
    );

    // Media/volume keys map to VK_MEDIA_* / VK_VOLUME_* rather than raw Set 1 scancodes.
    assert_eq!(PhysicalKey::MediaPlayPause.to_windows_scancode(), None);
    assert_eq!(
        PhysicalKey::MediaPlayPause.to_windows_media_vk(),
        Some(0xB3)
    );
    assert_eq!(
        PhysicalKey::MediaNextTrack.to_windows_media_vk(),
        Some(0xB0)
    );
    assert_eq!(
        PhysicalKey::AudioVolumeMute.to_windows_media_vk(),
        Some(0xAD)
    );
    assert_eq!(PhysicalKey::AudioVolumeUp.to_windows_media_vk(), Some(0xAF));
    assert_eq!(
        PhysicalKey::AudioVolumeDown.to_windows_media_vk(),
        Some(0xAE)
    );
}

#[tokio::test]
async fn capability_map_reflects_policy_desktop_lock_and_stub_backend() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    policy.allow_named_hotkey(
        "copy",
        HotkeySpec::physical(PhysicalKey::KeyC, [Modifier::Mod]),
    );

    let mock = MockOsBackend::new(TargetOs::Windows);
    mock.set_capability_state(
        Capability::WindowMetadata,
        CapabilityState::PermissionRequired,
    );
    let exec = AgentExecutor::new(mock, policy);

    let caps_unlocked = exec.capabilities().await;
    assert_eq!(
        caps_unlocked.get(&Capability::HealthTelemetry),
        Some(&CapabilityState::Available)
    );
    assert_eq!(
        caps_unlocked.get(&Capability::MediaControl),
        Some(&CapabilityState::Available)
    );
    assert_eq!(
        caps_unlocked.get(&Capability::NamedHotkeys),
        Some(&CapabilityState::Available)
    );
    assert_eq!(
        caps_unlocked.get(&Capability::ArbitraryKeyboard),
        Some(&CapabilityState::PermissionDenied)
    );

    // Locking the desktop marks interactive input capabilities TemporarilyUnavailable.
    exec.backend().set_desktop_locked(true);
    let caps_locked = exec.capabilities().await;
    assert_eq!(
        caps_locked.get(&Capability::HealthTelemetry),
        Some(&CapabilityState::Available)
    );
    assert_eq!(
        caps_locked.get(&Capability::MediaControl),
        Some(&CapabilityState::TemporarilyUnavailable)
    );
    assert_eq!(
        caps_locked.get(&Capability::NamedHotkeys),
        Some(&CapabilityState::TemporarilyUnavailable)
    );

    // StubBackend reports Unsupported across all capabilities cleanly.
    let stub = StubBackend::for_os(TargetOs::Linux);
    for cap in Capability::ALL {
        assert_eq!(
            stub.capabilities().get(&cap),
            Some(&CapabilityState::Unsupported)
        );
    }
    let err = stub
        .media_command(MediaCmd::PlayPause)
        .expect_err("stub must return Unsupported");
    assert_eq!(err.error_code(), "unsupported");
    assert_eq!(err.to_proto_error_code(), ProtoErrorCode::Unsupported);
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn windows_native_read_only_smoke_test_no_keystroke_injection() {
    use openplaten_agent::backend::windows::WindowsBackend;

    // Only enable read-only telemetry + window metadata (and check unsupported variants safely);
    // NEVER inject real keystrokes or modify host audio volume in automated tests.
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::WindowMetadata);
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);

    let executor = AgentExecutor::new(WindowsBackend::new(), policy);
    let ctx = test_ctx(42);

    // 1. sysinfo CPU/RAM/uptime telemetry (runs on spawn_blocking).
    let stats_resp = executor
        .execute(&ctx, AgentCommand::GetStats)
        .await
        .expect("Windows GetStats should succeed");
    match stats_resp {
        AgentResponse::Stats(stats) => {
            assert!(
                (0.0..=100.0).contains(&stats.cpu_usage_percent),
                "unexpected CPU usage: {}",
                stats.cpu_usage_percent
            );
            assert!(stats.memory_total_bytes > 0, "total RAM should be > 0");
            assert!(stats.memory_used_bytes <= stats.memory_total_bytes);
            assert!(stats.uptime_secs > 0, "system uptime should be > 0");
        }
        other => panic!("expected Stats, got {other:?}"),
    }

    // 2. Win32 GetLastInputInfo idle time.
    let idle_resp = executor
        .execute(&ctx, AgentCommand::GetIdleMs)
        .await
        .expect("Windows GetIdleMs should succeed");
    match idle_resp {
        AgentResponse::IdleMs(ms) => {
            assert!(u32::try_from(ms).is_ok());
        }
        other => panic!("expected IdleMs, got {other:?}"),
    }

    // 3. Win32 GetForegroundWindow + process name query.
    let fg_resp = executor
        .execute(&ctx, AgentCommand::GetForegroundApp)
        .await
        .expect("Windows GetForegroundApp should succeed");
    match fg_resp {
        AgentResponse::ForegroundApp(Some(info)) => {
            assert!(info.pid > 0);
            assert_ne!(info.process_name, "");
        }
        AgentResponse::ForegroundApp(None) => {
            // Acceptable in headless/CI sessions with no focused foreground window.
        }
        other => panic!("expected ForegroundApp, got {other:?}"),
    }

    // 4. Effective capability map reports high-privilege actions denied by default.
    let caps = executor.capabilities().await;
    assert_eq!(
        caps.get(&Capability::HealthTelemetry),
        Some(&CapabilityState::Available)
    );
    assert_eq!(
        caps.get(&Capability::ArbitraryKeyboard),
        Some(&CapabilityState::PermissionDenied)
    );
    assert_eq!(
        caps.get(&Capability::ShellExecution),
        Some(&CapabilityState::PermissionDenied)
    );

    // 5. Honest Unsupported reporting for non-toggle Play, and real WASAPI per-app lookup
    // (using a sentinel nonexistent app name so the read-only smoke test never alters live audio).
    let err_play = executor
        .execute(&ctx, AgentCommand::Media(MediaCmd::Play))
        .await
        .expect_err("non-toggle Play without SMTC must return Unsupported");
    assert!(matches!(
        err_play,
        AgentError::Unsupported {
            capability: Capability::MediaControl,
            ..
        }
    ));

    let err_app_vol = executor
        .execute(
            &ctx,
            AgentCommand::VolumeSet {
                target: VolumeTarget::App("__openplaten_nonexistent_audio_app__.exe".to_owned()),
                level_0_to_1000: 500,
            },
        )
        .await
        .expect_err("missing per-app WASAPI session must return an error, never fake success");
    assert!(matches!(err_app_vol, AgentError::Platform(_)));
}

#[tokio::test]
async fn p0_1_concurrent_hold_and_release_all_are_strictly_serialized() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    executor
        .backend()
        .set_key_down_delay(Some(Duration::from_millis(15)));

    for round in 0..6u64 {
        let exec_hold = executor.clone();
        let exec_rel = executor.clone();
        let lease_id = Uuid::new_v4();

        let hold_task = tokio::spawn(async move {
            exec_hold
                .execute(
                    &test_ctx(round),
                    AgentCommand::KeyHold {
                        lease_id,
                        keys: vec![KeyCode::Physical(PhysicalKey::KeyK)],
                        mods: vec![Modifier::Ctrl],
                        ttl_ms: Some(5_000),
                    },
                )
                .await
        });

        // Give `hold_task` a brief head start so it enters `key_down` before `release_all` fires.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let rel_task = tokio::spawn(async move { exec_rel.release_all().await });

        let _ = hold_task.await.expect("hold task join");
        let _ = rel_task.await.expect("release task join");

        // Invariant: physical pressed keys MUST ALWAYS equal tracked `held_key_count()`.
        // `release_all`'s `key_up` can never overtake `execute_hold`'s `key_down` to leave an
        // untracked stuck key!
        assert_eq!(
            executor.backend().currently_pressed_keys().len(),
            executor.held_key_count(),
            "round {round}: pressed keys drifted from tracked lease state"
        );
        let _ = executor.release_all().await.expect("cleanup release_all");
        assert!(executor.backend().currently_pressed_keys().is_empty());
        assert_eq!(executor.held_key_count(), 0);
    }
}

#[tokio::test]
async fn p0_2_partial_key_down_rollback_releases_carried_over_keys_and_tap_failure() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(55);

    // 1. Lease replacement rollback: [Ctrl, A] -> [Ctrl, B] where KeyB fails.
    //    KeyA was dropped, KeyB failed, and carried-over Ctrl MUST be released!
    let lease_id = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyA)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("initial hold [Ctrl, A]");
    assert_eq!(executor.backend().currently_pressed_keys().len(), 2);

    executor.backend().clear_events();
    executor
        .backend()
        .set_fail_key_down_on(Some(KeyCode::Physical(PhysicalKey::KeyB)));

    let err = executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyB)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect_err("replacement hold should fail on KeyB");
    assert!(matches!(err, AgentError::Platform(_)));
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());
    // KeyA and carried-over LeftControl both got KeyUp; unpressed KeyB did NOT.
    let events = executor.backend().events();
    assert!(events.contains(&MockEvent::KeyUp(KeyCode::Physical(PhysicalKey::KeyA))));
    assert!(events.contains(&MockEvent::KeyUp(KeyCode::Physical(
        PhysicalKey::LeftControl
    ))));
    assert!(!events.contains(&MockEvent::KeyUp(KeyCode::Physical(PhysicalKey::KeyB))));

    // 2. Tap failure when another lease concurrently holds Ctrl: Ctrl stays held, failed KeyB does not get KeyUp.
    let hold_ctrl = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: hold_ctrl,
                keys: vec![KeyCode::Physical(PhysicalKey::LeftControl)],
                mods: vec![],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("hold Ctrl");

    let err = executor
        .execute(
            &ctx,
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Physical(PhysicalKey::KeyB),
                mods: vec![Modifier::Ctrl],
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect_err("tap Ctrl+B should fail on KeyB");
    assert!(matches!(err, AgentError::Platform(_)));
    assert_eq!(executor.held_key_count(), 1);
    assert!(
        executor
            .backend()
            .currently_pressed_keys()
            .contains(&KeyCode::Physical(PhysicalKey::LeftControl))
    );

    let _ = executor.release_all().await.expect("cleanup");
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn p1_1_locked_desktop_key_up_failure_still_returns_permission_denied_and_clears_leases() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(88);

    // Hold [Ctrl, KeyA] while unlocked.
    let lease_id = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyA)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("hold Ctrl+A");

    // Lock desktop AND simulate Windows Winlogon returning SendInput=0 on key_up.
    executor.backend().set_fail_key_up_when_locked(true);
    executor.backend().set_desktop_locked(true);

    // Interactive command MUST return PermissionDenied (never masked by Platform error)
    // and clear all active leases!
    let err = executor
        .execute(
            &ctx,
            AgentCommand::Hotkey {
                physical_or_logical: KeyCode::Physical(PhysicalKey::KeyC),
                mods: vec![],
                press_or_tap: HotkeyMode::Tap,
            },
        )
        .await
        .expect_err("locked desktop must return PermissionDenied");
    assert!(matches!(
        err,
        AgentError::PermissionDenied {
            capability: Capability::ArbitraryKeyboard,
            ..
        }
    ));
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);

    // Unlock, hold again, lock with failing key_up, and verify ReleaseAll & handle_desktop_lock_check succeed cleanly.
    executor.backend().set_desktop_locked(false);
    let lease2 = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: lease2,
                keys: vec![KeyCode::Physical(PhysicalKey::Space)],
                mods: vec![Modifier::Shift],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("hold Shift+Space");
    executor.backend().set_desktop_locked(true);

    let resp = executor
        .execute(&ctx, AgentCommand::ReleaseAll)
        .await
        .expect("ReleaseAll must succeed cleanly even if Winlogon blocks key_up");
    assert_eq!(resp, AgentResponse::KeysReleased { count: 0 });
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);

    let lock_count = executor
        .handle_desktop_lock_check()
        .await
        .expect("handle_desktop_lock_check must succeed cleanly");
    assert_eq!(lock_count, 0);
}

#[tokio::test]
async fn p1_2_timed_out_key_hold_rolls_back_and_leaves_zero_stuck_keys() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    // 35ms per key_down across 3 keys = ~105ms total, while deadline is only 25ms.
    executor
        .backend()
        .set_key_down_delay(Some(Duration::from_millis(35)));

    let mut ctx = test_ctx(99);
    ctx.deadline = Some(SystemTime::now() + Duration::from_millis(25));

    let err = executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: Uuid::new_v4(),
                keys: vec![KeyCode::Physical(PhysicalKey::KeyA)],
                mods: vec![Modifier::Ctrl, Modifier::Shift],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect_err("slow KeyHold must time out");
    assert_eq!(err.error_code(), "timeout");

    // Wait for the in-flight blocking task to observe cancellation and roll back.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn p1_3_background_lease_reaper_expires_held_keys_without_further_commands() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::with_lease_config(
        MockOsBackend::new(TargetOs::Windows),
        policy,
        Duration::from_millis(500),
        16,
    );

    let reaper = executor.spawn_lease_reaper(Duration::from_millis(15));
    let ctx = test_ctx(123);
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: Uuid::new_v4(),
                keys: vec![KeyCode::Physical(PhysicalKey::KeyZ)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(45),
            },
        )
        .await
        .expect("hold Ctrl+Z");
    assert!(executor.next_lease_expiry().is_some());
    assert_eq!(executor.held_key_count(), 2);

    // Do NOT send any further commands; wait for the background reaper to expire the lease.
    tokio::time::sleep(Duration::from_millis(140)).await;
    reaper.abort();

    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert!(executor.next_lease_expiry().is_none());
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn p1_4_and_p2_bounds_cross_session_lease_and_named_key_canonicalization() {
    // 1. MAX_KEYS_PER_LEASE cap enforced in both ActiveKeyLeaseManager and AgentExecutor.
    let mut mgr = ActiveKeyLeaseManager::new();
    let too_many_keys = vec![KeyCode::Physical(PhysicalKey::KeyA); MAX_KEYS_PER_LEASE + 1];
    let err = mgr
        .acquire_lease(1, Uuid::new_v4(), too_many_keys.clone(), None)
        .expect_err("lease exceeding MAX_KEYS_PER_LEASE must be rejected");
    assert_eq!(err.error_code(), "stale_context");

    // 2. Cross-session lease_id overwrite must be rejected, preserving original session's lease.
    let shared_lease = Uuid::new_v4();
    let _ = mgr
        .acquire_lease(
            1,
            shared_lease,
            vec![KeyCode::Physical(PhysicalKey::KeyA)],
            None,
        )
        .expect("session 1 acquires lease");
    let err = mgr
        .acquire_lease(
            2,
            shared_lease,
            vec![KeyCode::Physical(PhysicalKey::KeyB)],
            None,
        )
        .expect_err("session 2 must not overwrite session 1's lease");
    assert_eq!(err.error_code(), "stale_context");
    assert!(mgr.is_key_held(&KeyCode::Physical(PhysicalKey::KeyA)));
    assert!(!mgr.is_key_held(&KeyCode::Physical(PhysicalKey::KeyB)));

    // 3. Logical(Named(Enter)) canonicalizes to Physical(Enter) and shares refcounts cleanly.
    let enter_lease_1 = Uuid::new_v4();
    let enter_lease_2 = Uuid::new_v4();
    let r1 = mgr
        .acquire_lease(
            1,
            enter_lease_1,
            vec![KeyCode::Logical(LogicalKey::Named(NamedLogicalKey::Enter))],
            None,
        )
        .expect("logical Enter");
    assert_eq!(
        r1.keys_to_press,
        vec![KeyCode::Physical(PhysicalKey::Enter)]
    );
    let r2 = mgr
        .acquire_lease(
            1,
            enter_lease_2,
            vec![KeyCode::Physical(PhysicalKey::Enter)],
            None,
        )
        .expect("physical Enter");
    assert_eq!(r2.keys_to_press, Vec::<KeyCode>::new());
    assert!(mgr.is_key_held(&KeyCode::Logical(LogicalKey::Named(NamedLogicalKey::Enter))));
    assert_eq!(mgr.release_lease(enter_lease_1), Vec::<KeyCode>::new());
    assert_eq!(
        mgr.release_lease(enter_lease_2),
        vec![KeyCode::Physical(PhysicalKey::Enter)]
    );

    // 4. Executor rejects oversized KeyHold and out-of-range VolumeStep deltas.
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    policy.grant(Capability::VolumeControl);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(1);

    let err = executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: Uuid::new_v4(),
                keys: too_many_keys,
                mods: vec![],
                ttl_ms: Some(1_000),
            },
        )
        .await
        .expect_err("oversized KeyHold must fail");
    assert_eq!(err.error_code(), "stale_context");

    for bad_delta in [1001i16, -1001i16, i16::MIN] {
        let err = executor
            .execute(
                &ctx,
                AgentCommand::VolumeStep {
                    target: VolumeTarget::Master,
                    delta: bad_delta,
                },
            )
            .await
            .expect_err("out-of-range VolumeStep delta must fail");
        assert_eq!(err.error_code(), "stale_context");
    }
}

#[tokio::test]
async fn pending_physical_releases_retry_automatically_after_desktop_unlock() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(201);

    let lease_id = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id,
                keys: vec![KeyCode::Physical(PhysicalKey::KeyA)],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("hold Ctrl+A");
    assert_eq!(executor.backend().currently_pressed_keys().len(), 2);

    // Lock desktop with Winlogon rejecting SendInput key_up -> leases clear, keys queued for retry.
    executor.backend().set_fail_key_up_when_locked(true);
    executor.backend().set_desktop_locked(true);

    let resp = executor
        .execute(&ctx, AgentCommand::ReleaseAll)
        .await
        .expect("ReleaseAll should succeed cleanly while locked");
    assert_eq!(resp, AgentResponse::KeysReleased { count: 0 });
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert_eq!(executor.pending_physical_release_count(), 2);
    // Keys are still physically down because Winlogon blocked SendInput.
    assert_eq!(executor.backend().currently_pressed_keys().len(), 2);

    // Flushing while still locked keeps keys queued without dropping them.
    let flushed_locked = executor
        .flush_pending_physical_releases()
        .await
        .expect("flush while locked");
    assert_eq!(flushed_locked, 0);
    assert_eq!(executor.pending_physical_release_count(), 2);

    // Unlock desktop: the next command (even read-only GetStats) automatically flushes pending key_ups!
    executor.backend().set_desktop_locked(false);
    let _ = executor
        .execute(&ctx, AgentCommand::GetStats)
        .await
        .expect("GetStats after unlock");
    assert_eq!(executor.pending_physical_release_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn post_start_timeout_on_side_effect_returns_outcome_unknown() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::ArbitraryText);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    executor
        .backend()
        .set_side_effect_delay(Some(Duration::from_millis(200)));

    let mut ctx = test_ctx(202);
    ctx.deadline = Some(SystemTime::now() + Duration::from_millis(60));

    let err = executor
        .execute(&ctx, AgentCommand::Media(MediaCmd::PlayPause))
        .await
        .expect_err("slow Media command should time out after starting");
    assert_eq!(err.error_code(), "outcome_unknown");
    assert!(matches!(err, AgentError::OutcomeUnknown { .. }));

    let mut ctx2 = test_ctx(202);
    ctx2.deadline = Some(SystemTime::now() + Duration::from_millis(60));
    let err2 = executor
        .execute(
            &ctx2,
            AgentCommand::TypeText {
                text: "hi".to_owned(),
            },
        )
        .await
        .expect_err("slow TypeText should return OutcomeUnknown after starting");
    assert_eq!(err2.error_code(), "outcome_unknown");
}

#[tokio::test]
async fn desktop_lock_monitor_releases_on_lock_and_flushes_pending_on_unlock() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(203);

    let monitor = executor.spawn_desktop_lock_monitor(Duration::from_millis(20));

    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id: Uuid::new_v4(),
                keys: vec![KeyCode::Physical(PhysicalKey::KeyW)],
                mods: vec![Modifier::Shift],
                ttl_ms: Some(10_000),
            },
        )
        .await
        .expect("hold Shift+W");
    assert_eq!(executor.held_key_count(), 2);

    // Lock desktop with key_up failing -> monitor clears lease & queues pending physical releases.
    executor.backend().set_fail_key_up_when_locked(true);
    executor.backend().set_desktop_locked(true);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(executor.active_lease_count(), 0);
    assert_eq!(executor.held_key_count(), 0);
    assert_eq!(executor.pending_physical_release_count(), 2);

    // Unlock desktop -> monitor automatically flushes queued releases!
    executor.backend().set_desktop_locked(false);
    tokio::time::sleep(Duration::from_millis(80)).await;
    monitor.abort();

    assert_eq!(executor.pending_physical_release_count(), 0);
    assert!(executor.backend().currently_pressed_keys().is_empty());
}

#[tokio::test]
async fn resolve_key_for_hold_pins_scancode_across_layout_switch_mid_hold() {
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::ArbitraryKeyboard);
    let executor = AgentExecutor::new(MockOsBackend::new(TargetOs::Windows), policy);
    let ctx = test_ctx(204);

    // Initial foreground layout: US QWERTY maps 'z' -> scancode 0x2C.
    let us_layout_z = WindowsScancode::standard(0x2C);
    let german_layout_z = WindowsScancode::standard(0x15);
    executor
        .backend()
        .set_char_hold_scancode('z', Some(us_layout_z));

    let lease_id = Uuid::new_v4();
    executor
        .execute(
            &ctx,
            AgentCommand::KeyHold {
                lease_id,
                keys: vec![KeyCode::Logical(LogicalKey::Char('z'))],
                mods: vec![Modifier::Ctrl],
                ttl_ms: Some(5_000),
            },
        )
        .await
        .expect("hold Ctrl+'z' under QWERTY");

    let expected_pinned = KeyCode::Physical(PhysicalKey::RawScancode {
        code: us_layout_z.scan,
        extended: us_layout_z.extended,
    });
    assert!(
        executor
            .backend()
            .currently_pressed_keys()
            .contains(&expected_pinned)
    );

    // User switches keyboard layout mid-hold to German QWERTZ ('z' -> 0x15)!
    executor
        .backend()
        .set_char_hold_scancode('z', Some(german_layout_z));

    // Releasing the lease MUST emit KeyUp for the original pinned 0x2C scancode (NOT 0x15)!
    executor
        .execute(&ctx, AgentCommand::KeyRelease { lease_id })
        .await
        .expect("release lease after layout switch");

    assert!(executor.backend().currently_pressed_keys().is_empty());
    assert_eq!(
        executor.backend().events(),
        vec![
            MockEvent::KeyDown(KeyCode::Physical(PhysicalKey::LeftControl)),
            MockEvent::KeyDown(expected_pinned),
            MockEvent::KeyUp(expected_pinned),
            MockEvent::KeyUp(KeyCode::Physical(PhysicalKey::LeftControl)),
        ]
    );
}

#[test]
fn serde_json_roundtrip_all_agent_commands() {
    let commands = vec![
        AgentCommand::Hotkey {
            physical_or_logical: KeyCode::Physical(PhysicalKey::KeyC),
            mods: vec![Modifier::Mod, Modifier::Shift],
            press_or_tap: HotkeyMode::Tap,
        },
        AgentCommand::Hotkey {
            physical_or_logical: KeyCode::Logical(LogicalKey::Char('z')),
            mods: vec![Modifier::Ctrl],
            press_or_tap: HotkeyMode::Press {
                lease_id: Uuid::new_v4(),
                ttl_ms: Some(2_500),
            },
        },
        AgentCommand::NamedHotkey {
            id: "mute_discord".to_owned(),
            press_or_tap: HotkeyMode::Tap,
        },
        AgentCommand::KeyHold {
            lease_id: Uuid::new_v4(),
            keys: vec![
                KeyCode::Physical(PhysicalKey::RawScancode {
                    code: 0x2C,
                    extended: false,
                }),
                KeyCode::Logical(LogicalKey::Named(NamedLogicalKey::Enter)),
            ],
            mods: vec![Modifier::Alt],
            ttl_ms: None,
        },
        AgentCommand::KeyRelease {
            lease_id: Uuid::new_v4(),
        },
        AgentCommand::ReleaseAll,
        AgentCommand::TypeText {
            text: "hello 🌍".to_owned(),
        },
        AgentCommand::LaunchApp {
            id_or_name: "obs".to_owned(),
        },
        AgentCommand::RunProcess {
            executable: "notepad.exe".to_owned(),
            args: vec!["notes.txt".to_owned()],
        },
        AgentCommand::RunShell {
            command: "echo ok".to_owned(),
        },
        AgentCommand::Media(MediaCmd::PlayPause),
        AgentCommand::Media(MediaCmd::MuteToggle),
        AgentCommand::VolumeSet {
            target: VolumeTarget::Master,
            level_0_to_1000: 650,
        },
        AgentCommand::VolumeStep {
            target: VolumeTarget::App("Spotify.exe".to_owned()),
            delta: -50,
        },
        AgentCommand::GetStats,
        AgentCommand::GetIdleMs,
        AgentCommand::GetForegroundApp,
    ];

    for cmd in commands {
        let json = serde_json::to_string(&cmd)
            .unwrap_or_else(|err| panic!("failed to serialize AgentCommand `{cmd:?}`: {err}"));
        let decoded: AgentCommand = serde_json::from_str(&json)
            .unwrap_or_else(|err| panic!("failed to deserialize AgentCommand `{json}`: {err}"));
        assert_eq!(decoded, cmd);
    }
}

#[test]
fn serde_json_roundtrip_all_agent_responses_and_errors() {
    let responses = vec![
        AgentResponse::Ack,
        AgentResponse::KeyLeaseGranted {
            lease_id: Uuid::new_v4(),
            expires_in_ms: 5_000,
        },
        AgentResponse::KeysReleased { count: 3 },
        AgentResponse::Volume(VolumeState {
            level_0_to_1000: Some(750),
            muted: Some(false),
        }),
        AgentResponse::Stats(HostStats {
            cpu_usage_percent: 23.5,
            memory_used_bytes: 4_096,
            memory_total_bytes: 16_384,
            uptime_secs: 1_234,
            hostname: Some("desk-pc".to_owned()),
            os_name: Some("Windows 11".to_owned()),
            desktop_locked: false,
            mic_muted: Some(true),
            foreground_app: Some("Code".to_owned()),
            foreground_title: Some("OpenPlaten".to_owned()),
        }),
        AgentResponse::IdleMs(42_000),
        AgentResponse::ForegroundApp(Some(ForegroundAppInfo {
            process_name: "Code.exe".to_owned(),
            executable_path: Some("C:\\Code.exe".to_owned()),
            window_title: Some("OpenPlaten".to_owned()),
            pid: 9001,
        })),
        AgentResponse::ForegroundApp(None),
    ];

    for resp in responses {
        let json = serde_json::to_string(&resp)
            .unwrap_or_else(|err| panic!("failed to serialize AgentResponse `{resp:?}`: {err}"));
        let decoded: AgentResponse = serde_json::from_str(&json)
            .unwrap_or_else(|err| panic!("failed to deserialize AgentResponse `{json}`: {err}"));
        assert_eq!(decoded, resp);
    }

    let errors = vec![
        AgentError::HostOffline,
        AgentError::PermissionDenied {
            capability: Capability::ArbitraryKeyboard,
            reason: "disabled by policy".to_owned(),
        },
        AgentError::Unsupported {
            capability: Capability::MediaControl,
            reason: "requires SMTC".to_owned(),
        },
        AgentError::Timeout {
            operation: "action_deadline".to_owned(),
        },
        AgentError::OutcomeUnknown {
            reason: "timed out after start".to_owned(),
        },
        AgentError::Cancelled {
            reason: "dropped".to_owned(),
        },
        AgentError::StaleContext {
            reason: "session superseded".to_owned(),
        },
        AgentError::Platform("SendInput returned 0".to_owned()),
    ];

    for err in errors {
        let json = serde_json::to_string(&err)
            .unwrap_or_else(|e| panic!("failed to serialize AgentError `{err:?}`: {e}"));
        let decoded: AgentError = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("failed to deserialize AgentError `{json}`: {e}"));
        assert_eq!(decoded, err);
    }
}

#[tokio::test]
async fn get_master_volume_reports_scalar_mute_and_is_stubbed_on_non_windows() {
    let backend = MockOsBackend::new(TargetOs::Windows);
    backend.set_master_volume(735, true);

    let (scalar, muted) = backend.get_master_volume().expect("mock get_master_volume");
    assert!((scalar - 0.735).abs() < 0.001);
    assert!(muted);

    // Read-only GetMasterVolume is permitted under default HealthTelemetry policy.
    let executor = AgentExecutor::new(backend, CapabilityPolicy::default());
    let ctx = test_ctx(55);
    let resp = executor
        .execute(&ctx, AgentCommand::GetMasterVolume)
        .await
        .expect("GetMasterVolume should succeed");
    assert_eq!(
        resp,
        AgentResponse::Volume(VolumeState {
            level_0_to_1000: Some(735),
            muted: Some(true),
        })
    );

    // Serde roundtrip for GetMasterVolume.
    let json = serde_json::to_string(&AgentCommand::GetMasterVolume).expect("serialize");
    let decoded: AgentCommand = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, AgentCommand::GetMasterVolume);

    // StubBackend returns Unsupported cleanly under HealthTelemetry (matching GetMasterVolume).
    let stub = StubBackend::for_os(TargetOs::Linux);
    assert!(matches!(
        stub.get_master_volume(),
        Err(AgentError::Unsupported {
            capability: Capability::HealthTelemetry,
            ..
        })
    ));
}

#[tokio::test]
async fn get_now_playing_respects_policy_caps_thumbnail_and_is_stubbed_on_non_windows() {
    let backend = MockOsBackend::new(TargetOs::Windows);
    let sample = openplaten_agent::NowPlayingInfo {
        title: "Midnight City".to_owned(),
        artist: "M83".to_owned(),
        album: "Hurry Up, We're Dreaming".to_owned(),
        is_playing: true,
        thumbnail_bytes: Some(vec![0x89, b'P', b'N', b'G']),
        position_ms: Some(42_500),
        duration_ms: Some(243_000),
        source_id: None,
        source_app: None,
        sessions: Vec::new(),
        selected_source_id: None,
    };
    backend.set_now_playing(Some(sample.clone()));

    // 1. Default policy (HealthTelemetry only) MUST deny GetNowPlaying for privacy.
    let executor = AgentExecutor::new(backend, CapabilityPolicy::default());
    let ctx = test_ctx(56);
    let denied_default = executor.execute(&ctx, AgentCommand::GetNowPlaying).await;
    assert!(matches!(
        denied_default,
        Err(AgentError::PermissionDenied {
            capability: Capability::MediaControl,
            ..
        })
    ));

    // 2. Granting MediaControl permits GetNowPlaying when desktop is unlocked.
    executor.modify_policy(|p| p.grant(Capability::MediaControl));
    let resp = executor
        .execute(&ctx, AgentCommand::GetNowPlaying)
        .await
        .expect("GetNowPlaying allowed under MediaControl");
    assert_eq!(resp, AgentResponse::NowPlaying(Some(sample.clone())));

    // 3. Revoking MediaControl while granting WindowMetadata also permits GetNowPlaying.
    executor.modify_policy(|p| {
        p.revoke(Capability::MediaControl);
        p.grant(Capability::WindowMetadata);
    });
    let resp2 = executor
        .execute(&ctx, AgentCommand::GetNowPlaying)
        .await
        .expect("GetNowPlaying allowed under WindowMetadata");
    assert_eq!(resp2, AgentResponse::NowPlaying(Some(sample.clone())));

    // 4. Locking the desktop blocks GetNowPlaying so active media titles/art never leak while locked.
    executor.backend().set_desktop_locked(true);
    let denied_locked = executor.execute(&ctx, AgentCommand::GetNowPlaying).await;
    assert!(matches!(
        denied_locked,
        Err(AgentError::PermissionDenied {
            capability: Capability::MediaControl,
            ..
        })
    ));
    executor.backend().set_desktop_locked(false);

    // 5. Oversized thumbnails (> 512 KiB) are stripped safely by AgentExecutor.
    executor
        .backend()
        .set_now_playing(Some(openplaten_agent::NowPlayingInfo {
            title: "Huge Art".to_owned(),
            artist: "Tester".to_owned(),
            album: String::new(),
            is_playing: false,
            thumbnail_bytes: Some(vec![
                0xAA;
                openplaten_agent::MAX_NOW_PLAYING_THUMBNAIL_BYTES + 1
            ]),
            position_ms: None,
            duration_ms: None,
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        }));
    let resp_capped = executor
        .execute(&ctx, AgentCommand::GetNowPlaying)
        .await
        .expect("GetNowPlaying with oversized art still returns metadata");
    match resp_capped {
        AgentResponse::NowPlaying(Some(np)) => {
            assert_eq!(np.title, "Huge Art");
            assert!(np.thumbnail_bytes.is_none());
        }
        other => panic!("expected NowPlaying(Some), got {other:?}"),
    }

    // 6. StubBackend returns Unsupported cleanly.
    let stub = StubBackend::for_os(TargetOs::Linux);
    assert!(matches!(
        stub.get_now_playing(),
        Err(AgentError::Unsupported {
            capability: Capability::MediaControl,
            ..
        })
    ));

    // 7. Native Windows SMTC read-only smoke test (never panics or hangs).
    #[cfg(target_os = "windows")]
    {
        let win = openplaten_agent::NativeBackend::new();
        let res = tokio::task::spawn_blocking(move || win.get_now_playing())
            .await
            .expect("join win smtc");
        assert!(res.is_ok(), "Windows SMTC smoke test failed: {res:?}");
    }
}

#[test]
fn now_playing_base64_serde_roundtrips_and_rejects_malformed_input() {
    let sample = openplaten_agent::NowPlayingInfo {
        title: "Midnight City".to_owned(),
        artist: "M83".to_owned(),
        album: "Hurry Up, We're Dreaming".to_owned(),
        is_playing: true,
        thumbnail_bytes: Some(vec![0x89, b'P', b'N', b'G']),
        position_ms: Some(12_345),
        duration_ms: Some(243_000),
        source_id: None,
        source_app: None,
        sessions: Vec::new(),
        selected_source_id: None,
    };

    let cmd_json = serde_json::to_string(&AgentCommand::GetNowPlaying).expect("serialize cmd");
    let decoded_cmd: AgentCommand = serde_json::from_str(&cmd_json).expect("deserialize cmd");
    assert_eq!(decoded_cmd, AgentCommand::GetNowPlaying);

    let resp_json =
        serde_json::to_string(&AgentResponse::NowPlaying(Some(sample.clone()))).expect("ser resp");
    assert!(
        resp_json.contains("\"thumbnail_bytes\":\"iVBORw==\""),
        "expected base64-encoded thumbnail_bytes, got: {resp_json}"
    );
    assert!(
        resp_json.contains("\"position_ms\":12345") && resp_json.contains("\"duration_ms\":243000"),
        "expected timeline fields in JSON, got: {resp_json}"
    );
    let decoded_resp: AgentResponse = serde_json::from_str(&resp_json).expect("de resp");
    assert_eq!(decoded_resp, AgentResponse::NowPlaying(Some(sample)));

    // Verify 0, 1, 2, 3, and 200 KiB payload lengths round-trip losslessly.
    for len in [0usize, 1, 2, 3, 200 * 1024] {
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let info = openplaten_agent::NowPlayingInfo {
            title: "T".to_owned(),
            artist: "A".to_owned(),
            album: String::new(),
            is_playing: true,
            thumbnail_bytes: Some(bytes.clone()),
            position_ms: None,
            duration_ms: None,
            source_id: None,
            source_app: None,
            sessions: Vec::new(),
            selected_source_id: None,
        };
        let encoded = serde_json::to_string(&info).expect("encode");
        assert!(
            !encoded.contains("position_ms") && !encoded.contains("duration_ms"),
            "None timeline fields should be omitted from JSON, got: {encoded}"
        );
        let decoded: openplaten_agent::NowPlayingInfo =
            serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded.thumbnail_bytes.as_deref(), Some(bytes.as_slice()));
        assert_eq!(decoded.position_ms, None);
        assert_eq!(decoded.duration_ms, None);
    }

    // Backwards compatibility: legacy JSON without position_ms / duration_ms deserializes to None.
    let legacy_json = r#"{"title":"Legacy","artist":"Artist","album":"Album","is_playing":false}"#;
    let legacy: openplaten_agent::NowPlayingInfo =
        serde_json::from_str(legacy_json).expect("legacy NowPlayingInfo must deserialize");
    assert_eq!(legacy.title, "Legacy");
    assert_eq!(legacy.position_ms, None);
    assert_eq!(legacy.duration_ms, None);
    assert_eq!(legacy.thumbnail_bytes, None);

    // Malformed base64 rejected cleanly.
    let bad_b64 =
        r#"{"title":"T","artist":"A","album":"","is_playing":true,"thumbnail_bytes":"***bad***"}"#;
    assert!(serde_json::from_str::<openplaten_agent::NowPlayingInfo>(bad_b64).is_err());
}

#[tokio::test]
async fn get_stats_gates_window_metadata_and_mock_supports_mic_and_audio_apps() {
    use openplaten_agent::{AudioAppInfo, MediaCmd, VolumeTarget};

    let backend = MockOsBackend::new(TargetOs::Windows);
    backend.set_mic_muted(true);
    backend.set_audio_apps(vec![AudioAppInfo {
        app_name: "Spotify.exe".to_owned(),
        pid: 4200,
        level_0_to_1000: 750,
        muted: false,
    }]);

    // Default policy: health_telemetry enabled, window_metadata disabled.
    let mut policy = CapabilityPolicy::default();
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    let executor = AgentExecutor::new(backend, policy);

    let ctx = ActionContext {
        deck_id: "deck-test".to_owned(),
        interaction_id: Uuid::new_v4(),
        scene_revision: 1,
        target_id: "local".to_owned(),
        target_session: 1,
        deadline: None,
    };

    // Without WindowMetadata, foreground_app / foreground_title must be stripped.
    let AgentResponse::Stats(redacted) = executor
        .execute(&ctx, AgentCommand::GetStats)
        .await
        .expect("GetStats should succeed")
    else {
        panic!("expected Stats response");
    };
    assert_eq!(redacted.mic_muted, Some(true));
    assert_eq!(redacted.foreground_app, None);
    assert_eq!(redacted.foreground_title, None);

    // Grant WindowMetadata -> foreground fields now surfaced.
    executor.modify_policy(|p| p.grant(Capability::WindowMetadata));
    let AgentResponse::Stats(full) = executor
        .execute(&ctx, AgentCommand::GetStats)
        .await
        .expect("GetStats with WindowMetadata")
    else {
        panic!("expected Stats response");
    };
    assert_eq!(full.foreground_app.as_deref(), Some("Code"));
    assert_eq!(
        full.foreground_title.as_deref(),
        Some("OpenPlaten - Visual Studio Code")
    );

    // Toggle mic mute and adjust mic volume.
    executor
        .execute(&ctx, AgentCommand::Media(MediaCmd::MicMuteToggle))
        .await
        .expect("MicMuteToggle");
    let (_, muted) = executor.get_mic_volume().await.expect("get_mic_volume");
    assert!(!muted);

    let AgentResponse::Volume(mic_vol) = executor
        .execute(
            &ctx,
            AgentCommand::VolumeSet {
                target: VolumeTarget::Mic,
                level_0_to_1000: 650,
            },
        )
        .await
        .expect("VolumeSet Mic")
    else {
        panic!("expected Volume response");
    };
    assert_eq!(mic_vol.level_0_to_1000, Some(650));

    let apps = executor.list_audio_apps().await.expect("list_audio_apps");
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].app_name, "Spotify.exe");
}
