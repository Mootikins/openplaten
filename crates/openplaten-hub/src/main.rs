//! `openplaten-hub` CLI entrypoint supporting `--mode standalone` (Hub + local OS Agent)
//! and `--mode hub` (headless Hub daemon), static Config SPA serving, live telemetry patches,
//! Lua 5.4 script loading, and `--dev-bench-device` hardware bring-up.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use openplaten_agent::{
    AgentExecutor, Capability, CapabilityPolicy, HotkeySpec, Modifier, NativeBackend, PhysicalKey,
};
use openplaten_hub::{
    ApiToken, DEFAULT_BIND_ADDR, DEFAULT_TELEMETRY_PATCH_INTERVAL, DEV_BENCH_PSK, HubConfig,
    HubFileConfig, HubLuaBridge, HubPairingInfo, HubState, HubStore, HubTlsIdentity,
    LocalAgentTarget, PairedDevice, PairedDeviceMeta, TargetAgent, TargetRegistry,
    default_phase1b_scene, load_scripts_from_dir_with_errors, run_usb_supervisor,
    serve_control_api, serve_wss_hub_listener, spawn_telemetry_patch_loop,
};
use openplaten_lua::{LuaRuntimeConfig, LuaSupervisor};
use openplaten_protocol::Psk;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use zeroize::Zeroize as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RunMode {
    /// Run Hub + local interactive user-session OS Agent in one process (default).
    Standalone,
    /// Run central Hub daemon without registering a local OS Agent.
    Hub,
}

#[derive(Debug, Parser)]
#[allow(clippy::struct_excessive_bools)]
#[command(name = "platen-hub", version, about = "Platen Hub daemon (OpenPlaten)")]
struct Cli {
    /// Operating mode (`standalone` or `hub`).
    #[arg(long, value_enum, default_value_t = RunMode::Standalone)]
    mode: RunMode,

    /// Loopback socket address for the Control API (`127.0.0.1` or `::1` required).
    #[arg(long)]
    bind: Option<SocketAddr>,

    /// Optional socket address for the ECDSA P-256 `wss://` listener (LAN Wi-Fi decks & remote
    /// outbound OS Agents, e.g. `0.0.0.0:4171`).
    #[arg(long)]
    wss_bind: Option<SocketAddr>,

    /// Additional DNS hostname or IP Subject Alternative Name(s) embedded in the Hub's generated
    /// ECDSA P-256 TLS certificate (repeatable; wildcard `0.0.0.0`/`::` binds also auto-detect LAN SANs).
    #[arg(long = "wss-san")]
    wss_sans: Vec<String>,

    /// Path to persisted TLS certificate PEM file (defaults to `<tls-dir>/hub.crt`).
    #[arg(long)]
    tls_cert: Option<PathBuf>,

    /// Path to persisted TLS private key PEM file (defaults to `<tls-dir>/hub.key`).
    #[arg(long)]
    tls_key: Option<PathBuf>,

    /// Directory used to persist `hub.crt` / `hub.key` across restarts when `--wss-bind` is set.
    #[arg(long, default_value = "openplaten-hub-tls")]
    tls_dir: PathBuf,

    /// Opt into ephemeral in-memory TLS cert/key generation (fingerprint changes on restart).
    #[arg(long, default_value_t = false)]
    ephemeral_tls: bool,

    /// Path to a JSON configuration file (paired devices, agent policy, flasher origins).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Directory used for atomic JSON persistence of `scene.json` and paired devices metadata
    /// (defaults to the per-user app data directory, e.g. `%LOCALAPPDATA%/openplaten`).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Optional directory containing Lua 5.4 scripts (`*.lua`) to load into `LuaSupervisor`.
    #[arg(long)]
    scripts_dir: Option<PathBuf>,

    /// Explicitly allowlist an executable name for userspace Lua `ctx:exec(...)` calls
    /// (repeatable; zero-shell direct `argv` only; deny-by-default when omitted).
    #[arg(long = "lua-allow-exec")]
    lua_allow_exec: Vec<String>,

    /// Opt local standalone agent into safe preset capabilities (`MediaControl`,
    /// `VolumeControl`, `WindowMetadata`, and allowlisted `NamedHotkeys` for `"edit.copy"` /
    /// `"edit.paste"`). High-privilege capabilities remain disabled.
    #[arg(long, default_value_t = false)]
    standalone_preset: bool,

    /// Register login auto-start (Windows `HKCU\...\Run`, Linux XDG `.desktop`, macOS `LaunchAgent`) and exit.
    #[arg(long, default_value_t = false)]
    install_autostart: bool,

    /// Remove login auto-start registration and exit.
    #[arg(long, default_value_t = false)]
    uninstall_autostart: bool,

    /// Print whether OS login auto-start is currently enabled and exit.
    #[arg(long, default_value_t = false)]
    autostart_status: bool,

    /// Run with a native system tray icon (currently Windows Win32).
    #[arg(long, default_value_t = false)]
    tray: bool,

    /// DEV BENCH ONLY: pair `<device_id>` with the well-known dev bench PSK for rapid local
    /// hardware bring-up (never enabled by default; emits a loud WARN log).
    #[arg(long)]
    dev_bench_device: Option<String>,

    /// Explicit USB serial port path (e.g. `COM9` or `/dev/ttyACM0`).
    #[arg(long)]
    serial_port: Option<String>,

    /// Disable automatic USB VID/PID (`303A:1001`) port scanning.
    #[arg(long, default_value_t = false)]
    no_serial_scan: bool,

    /// Logical Hub identifier.
    #[arg(long)]
    hub_id: Option<String>,
}

fn apply_standalone_preset(policy: &mut CapabilityPolicy) {
    policy.grant(Capability::MediaControl);
    policy.grant(Capability::VolumeControl);
    policy.grant(Capability::WindowMetadata);
    policy.allow_named_hotkey(
        "edit.copy",
        HotkeySpec::physical(PhysicalKey::KeyC, [Modifier::Mod]),
    );
    policy.allow_named_hotkey(
        "edit.paste",
        HotkeySpec::physical(PhysicalKey::KeyV, [Modifier::Mod]),
    );
}

fn build_hub_config(
    cli: &Cli,
    file_cfg: Option<&mut HubFileConfig>,
) -> Result<HubConfig, Box<dyn std::error::Error>> {
    let api_token = match std::env::var("PLATEN_HUB_API_TOKEN") {
        Ok(mut val) if !val.is_empty() => {
            let res = ApiToken::new(val.clone());
            val.zeroize();
            res?
        }
        _ => match file_cfg.as_deref().and_then(|f| f.api_token.as_ref()) {
            Some(tok) if !tok.is_empty() => ApiToken::new(tok.clone())?,
            _ => ApiToken::generate(),
        },
    };

    let bind_addr = cli
        .bind
        .or_else(|| file_cfg.as_deref().and_then(|f| f.bind_addr))
        .unwrap_or(DEFAULT_BIND_ADDR);

    if !bind_addr.ip().is_loopback() {
        return Err(format!(
            "refusing to bind Control API to non-loopback address `{bind_addr}` (only 127.0.0.1 or ::1 allowed)"
        )
        .into());
    }

    let mut config = HubConfig::new(api_token);
    config.bind_addr = bind_addr;
    if let Some(hub_id) = cli
        .hub_id
        .clone()
        .or_else(|| file_cfg.as_deref().and_then(|f| f.hub_id.clone()))
    {
        config.hub_id = hub_id;
    }
    if let Some(fcfg) = file_cfg {
        if let Some(scan) = fcfg.serial_scan_enabled {
            config.serial_scan_enabled = scan;
        }
        if let Some(ref tz) = fcfg.posix_tz {
            config.posix_tz = Some(tz.clone());
        }
        config
            .allowed_flasher_origins
            .clone_from(&fcfg.allowed_flasher_origins);
        config.lua_allowed_exec.clone_from(&fcfg.lua_allowed_exec);
        config.paired_devices = fcfg.parse_paired_devices()?;
        config.paired_agents = fcfg.parse_paired_agents()?;
        // Immediately wipe raw api_token and hex PSK copies from the parsed file config.
        fcfg.zeroize_secrets();
    }
    for prog in &cli.lua_allow_exec {
        let trimmed = prog.trim();
        if !trimmed.is_empty() && !config.lua_allowed_exec.iter().any(|p| p == trimmed) {
            config.lua_allowed_exec.push(trimmed.to_owned());
        }
    }
    if let Some(ref dev_id) = cli.dev_bench_device {
        tracing::warn!(
            device_id = %dev_id,
            "DEV BENCH MODE ACTIVE: pairing device with well-known insecure dev bench PSK — DO NOT USE IN PRODUCTION"
        );
        if config.find_device(dev_id).is_none() {
            let psk = Psk::new(DEV_BENCH_PSK.as_bytes().to_vec())?;
            config
                .paired_devices
                .push(PairedDevice::new(dev_id, psk, "Dev Bench Deck")?);
        }
    }
    if cli.no_serial_scan {
        config.serial_scan_enabled = false;
    }

    Ok(config)
}

async fn spawn_wss_listener_if_configured(
    cli: &Cli,
    file_cfg: Option<&HubFileConfig>,
    state: &Arc<HubState>,
    cancel: &CancellationToken,
) -> Result<Option<tokio::task::JoinHandle<()>>, Box<dyn std::error::Error>> {
    let wss_bind_addr = cli
        .wss_bind
        .or_else(|| file_cfg.and_then(|f| f.wss_bind_addr));
    let Some(wss_addr) = wss_bind_addr else {
        return Ok(None);
    };
    let detected_sans = if wss_addr.ip().is_unspecified() {
        openplaten_hub::detect_lan_san_hosts()
    } else {
        Vec::new()
    };
    let mut san_hosts: Vec<String> = cli.wss_sans.clone();
    if wss_addr.ip().is_unspecified() {
        for detected in &detected_sans {
            if !san_hosts.iter().any(|existing| existing == detected) {
                san_hosts.push(detected.clone());
            }
        }
    } else {
        let ip_str = wss_addr.ip().to_string();
        if !san_hosts.iter().any(|existing| existing == &ip_str) {
            san_hosts.push(ip_str);
        }
    }

    let tls_identity = if cli.ephemeral_tls {
        Arc::new(HubTlsIdentity::generate_ephemeral(
            &state.config().hub_id,
            &san_hosts,
        )?)
    } else {
        let cert_path = cli
            .tls_cert
            .clone()
            .or_else(|| file_cfg.and_then(|f| f.tls_cert_path.clone()))
            .unwrap_or_else(|| cli.tls_dir.join("hub.crt"));
        let key_path = cli
            .tls_key
            .clone()
            .or_else(|| file_cfg.and_then(|f| f.tls_key_path.clone()))
            .unwrap_or_else(|| cli.tls_dir.join("hub.key"));
        Arc::new(HubTlsIdentity::load_or_generate(
            &cert_path,
            &key_path,
            &state.config().hub_id,
            &san_hosts,
        )?)
    };

    let wss_listener = TcpListener::bind(wss_addr).await?;
    let wss_local = wss_listener.local_addr()?;
    let suggested_wss_urls =
        openplaten_hub::build_suggested_wss_urls(wss_local, &cli.wss_sans, &detected_sans);
    state.set_pairing_info(HubPairingInfo {
        wss_port: Some(wss_local.port()),
        cert_sha256_hex: Some(hex::encode(tls_identity.fingerprint_sha256())),
        cert_pem: Some(tls_identity.cert_pem().to_owned()),
        suggested_wss_urls,
    });
    eprintln!(
        "[WSS TLS IDENTITY] Listening on wss://{wss_local} | ECDSA P-256 SHA-256: {}",
        tls_identity.fingerprint_colon_hex()
    );
    tracing::info!(
        wss_bind = %wss_local,
        cert_sha256 = %tls_identity.fingerprint_colon_hex(),
        ephemeral = cli.ephemeral_tls,
        "started ECDSA P-256 wss:// listener (/ws/deck, /ws/agent)"
    );
    let wss_state = Arc::clone(state);
    let wss_cancel = cancel.clone();
    Ok(Some(tokio::spawn(async move {
        if let Err(err) =
            serve_wss_hub_listener(wss_listener, &tls_identity, wss_state, wss_cancel).await
        {
            tracing::error!(error = %err, "wss listener exited with error");
        }
    })))
}

async fn start_lua_if_configured(
    scripts_dir: Option<&PathBuf>,
    state: &Arc<HubState>,
) -> Result<Option<Arc<LuaSupervisor>>, Box<dyn std::error::Error>> {
    let Some(dir) = scripts_dir else {
        return Ok(None);
    };
    state.set_scripts_dir(Some(dir.clone()));
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(dir.clone());
    let bridge = Arc::new(HubLuaBridge::new(Arc::clone(state)));
    let supervisor = Arc::new(LuaSupervisor::spawn(cfg, bridge)?);
    let (reports, errors) = load_scripts_from_dir_with_errors(&supervisor, dir).await?;
    state.attach_lua_supervisor_with_errors(Arc::clone(&supervisor), &reports, errors);
    tracing::info!(
        dir = %dir.display(),
        loaded = reports.len(),
        "Lua 5.4 supervisor initialized"
    );
    Ok(Some(supervisor))
}

async fn shutdown_lua_cleanly(state: &HubState, lua_supervisor: Option<Arc<LuaSupervisor>>) {
    state.detach_lua_supervisor();
    if let Some(sup) = lua_supervisor {
        match Arc::try_unwrap(sup) {
            Ok(owned) => owned.shutdown().await,
            Err(shared) => {
                // Offload final drop/thread-join off the Tokio worker if a cancelled dispatch
                // task still briefly holds an Arc clone.
                let _ = tokio::task::spawn_blocking(move || drop(shared)).await;
            }
        }
    }
}

fn init_store_and_scene(
    cli: &Cli,
    file_cfg: Option<&HubFileConfig>,
) -> Result<(Arc<HubStore>, openplaten_hub::SceneDocument), Box<dyn std::error::Error>> {
    let data_dir = cli
        .data_dir
        .clone()
        .or_else(|| file_cfg.and_then(|f| f.data_dir.clone()))
        .unwrap_or_else(HubStore::default_data_dir);
    let store = Arc::new(HubStore::new(data_dir)?);

    let initial_scene = match store.load_scene() {
        Ok(Some(persisted)) => {
            tracing::info!(
                data_dir = %store.data_dir().display(),
                revision = persisted.revision,
                "loaded persisted scene document"
            );
            persisted
        }
        Ok(None) => default_phase1b_scene(),
        Err(err) => {
            tracing::warn!(
                data_dir = %store.data_dir().display(),
                error = %err,
                "failed loading persisted scene.json; falling back to default scene"
            );
            default_phase1b_scene()
        }
    };

    Ok((store, initial_scene))
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    if cli.install_autostart {
        let mech = openplaten_hub::platform_integration::autostart_mechanism();
        let enabled = openplaten_hub::platform_integration::set_autostart_enabled(true)?;
        println!("Login auto-start ({mech}) enabled: {enabled}");
        if let Some(detail) = openplaten_hub::platform_integration::autostart_detail()? {
            println!("Entry: {detail}");
        }
        return Ok(());
    }
    if cli.uninstall_autostart {
        let mech = openplaten_hub::platform_integration::autostart_mechanism();
        let enabled = openplaten_hub::platform_integration::set_autostart_enabled(false)?;
        println!("Login auto-start ({mech}) enabled: {enabled}");
        return Ok(());
    }
    if cli.autostart_status {
        let mech = openplaten_hub::platform_integration::autostart_mechanism();
        let enabled = openplaten_hub::platform_integration::is_autostart_enabled()?;
        println!("mechanism={mech}");
        println!("enabled={enabled}");
        if let Some(detail) = openplaten_hub::platform_integration::autostart_detail()? {
            println!("entry={detail}");
        }
        return Ok(());
    }

    let mut file_cfg = match cli.config.as_deref() {
        Some(path) => Some(HubFileConfig::load_from_path(path)?),
        None => None,
    };
    let config = build_hub_config(&cli, file_cfg.as_mut())?;
    let bind_addr = config.bind_addr;

    let targets = Arc::new(TargetRegistry::new());
    let mut standalone_bg_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    if cli.mode == RunMode::Standalone {
        let mut policy = file_cfg
            .as_ref()
            .and_then(|f| f.agent_policy.clone())
            .unwrap_or_default();
        if cli.standalone_preset {
            apply_standalone_preset(&mut policy);
            tracing::info!(
                "applied --standalone-preset (MediaControl, VolumeControl, WindowMetadata, NamedHotkeys: edit.copy, edit.paste)"
            );
        }

        let executor = AgentExecutor::new(NativeBackend::new(), policy);
        standalone_bg_tasks.push(executor.spawn_lease_reaper(Duration::from_millis(250)));
        standalone_bg_tasks.push(executor.spawn_desktop_lock_monitor(Duration::from_millis(250)));

        let local_target = Arc::new(LocalAgentTarget::new("local", executor));
        targets.register(local_target as Arc<dyn TargetAgent>);
        tracing::info!("registered local standalone OS agent target `local`");
    }

    let (store, initial_scene) = init_store_and_scene(&cli, file_cfg.as_ref())?;

    let state = Arc::new(HubState::with_store(
        config,
        targets,
        initial_scene,
        Some(Arc::clone(&store)),
    )?);

    let device_meta: Vec<PairedDeviceMeta> = state
        .paired_devices_snapshot()
        .iter()
        .map(PairedDeviceMeta::from)
        .collect();
    if let Err(err) = store.save_paired_devices(&device_meta) {
        tracing::warn!(error = %err, "failed persisting paired devices metadata");
    }

    let cancel = CancellationToken::new();

    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    eprintln!(
        "Control API: http://{local_addr} | Token: {}",
        state.config().api_token.as_str()
    );

    tracing::info!(
        mode = ?cli.mode,
        bind = %local_addr,
        serial_scan = state.config().serial_scan_enabled,
        explicit_port = ?cli.serial_port,
        paired_devices = device_meta.len(),
        "openplaten-hub started"
    );

    let lua_supervisor = start_lua_if_configured(cli.scripts_dir.as_ref(), &state).await?;
    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        DEFAULT_TELEMETRY_PATCH_INTERVAL,
        cancel.clone(),
    );
    let wss_task =
        spawn_wss_listener_if_configured(&cli, file_cfg.as_ref(), &state, &cancel).await?;

    let usb_task = if cli.serial_port.is_some() || state.config().serial_scan_enabled {
        Some(tokio::spawn(run_usb_supervisor(
            Arc::clone(&state),
            cli.serial_port,
            cancel.clone(),
        )))
    } else {
        None
    };

    let api_cancel = cancel.clone();
    let api_state = Arc::clone(&state);
    let api_task =
        tokio::spawn(async move { serve_control_api(listener, api_state, api_cancel).await });

    let mut tray_handle = if cli.tray {
        match openplaten_hub::platform_integration::spawn_system_tray(
            Arc::clone(&state),
            cancel.clone(),
            tokio::runtime::Handle::current(),
        ) {
            Ok(handle) => {
                tracing::info!("system tray initialized");
                Some(handle)
            }
            Err(err) => {
                tracing::warn!(error = %err, "system tray unavailable; continuing headless");
                None
            }
        }
    } else {
        None
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutdown signal received; stopping openplaten-hub");
            cancel.cancel();
        }
        () = cancel.cancelled() => {
            tracing::info!("cancellation requested (tray/internal); stopping openplaten-hub");
        }
    }

    if let Some(ref mut tray) = tray_handle {
        tray.shutdown();
    }
    shutdown_lua_cleanly(&state, lua_supervisor).await;
    let _ = telemetry_task.await;
    if let Some(handle) = wss_task {
        let _ = handle.await;
    }
    if let Some(handle) = usb_task {
        let _ = handle.await;
    }
    let _ = api_task.await;
    for handle in standalone_bg_tasks {
        handle.abort();
    }

    Ok(())
}
