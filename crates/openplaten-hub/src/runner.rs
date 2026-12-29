//! Reusable `openplaten-hub` startup runner, CLI argument schema, zero-config bootstrap,
//! and script discovery shared by the standalone `platen-hub` daemon and the unified `platen`
//! desktop binary.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, ValueEnum};
use openplaten_agent::{
    AgentExecutor, Capability, CapabilityPolicy, HotkeySpec, Modifier, NativeBackend, PhysicalKey,
};
use openplaten_lua::{LuaRuntimeConfig, LuaSupervisor};
use openplaten_protocol::Psk;
use serde_json::{Map, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use zeroize::{Zeroize as _, Zeroizing};

use crate::config::{
    ApiToken, DEFAULT_BIND_ADDR, DEFAULT_HUB_ID, HubConfig, HubFileConfig, PairedDevice,
};
use crate::lua_bridge::{HubLuaBridge, load_scripts_from_dir_with_errors};
use crate::scene::{SceneDocument, default_phase1b_scene};
use crate::session::{HubPairingInfo, HubState};
use crate::store::{HubStore, atomic_write_bytes};
use crate::tls::HubTlsIdentity;
use crate::{
    DEFAULT_TELEMETRY_PATCH_INTERVAL, DEV_BENCH_PSK, LocalAgentTarget, TargetAgent, TargetRegistry,
    platform_integration, run_usb_supervisor, serve_control_api, serve_wss_hub_listener,
    spawn_telemetry_patch_loop,
};

/// Default on-disk JSON config filename created inside `<data_dir>`.
pub const HUB_CONFIG_FILE_NAME: &str = "hub-config.json";

/// Default `wss://` listener bind address used by the embedded desktop Hub and `platen hub` autostart.
pub const DEFAULT_EMBEDDED_WSS_BIND: &str = "0.0.0.0:4171";

/// Operating mode for `openplaten-hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum RunMode {
    /// Run Hub + local interactive user-session OS Agent in one process (default).
    #[default]
    Standalone,
    /// Run central Hub daemon without registering a local OS Agent.
    Hub,
}

/// Reusable Clap argument struct shared by `platen-hub` and `platen hub`.
#[derive(Debug, Clone, Args, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct HubCliArgs {
    /// Operating mode (`standalone` or `hub`).
    #[arg(long, value_enum, default_value_t = RunMode::Standalone)]
    pub mode: RunMode,

    /// Loopback socket address for the Control API (`127.0.0.1` or `::1` required).
    #[arg(long, conflicts_with = "port")]
    pub bind: Option<SocketAddr>,

    /// Convenience loopback Control API port override (binds `127.0.0.1:<port>`).
    #[arg(long, conflicts_with = "bind")]
    pub port: Option<u16>,

    /// Optional socket address for the ECDSA P-256 `wss://` listener (LAN Wi-Fi decks & remote
    /// outbound OS Agents, e.g. `0.0.0.0:4171`).
    #[arg(long)]
    pub wss_bind: Option<SocketAddr>,

    /// Additional DNS hostname or IP Subject Alternative Name(s) embedded in the Hub's generated
    /// ECDSA P-256 TLS certificate (repeatable; wildcard `0.0.0.0`/`::` binds also auto-detect LAN SANs).
    #[arg(long = "wss-san")]
    pub wss_sans: Vec<String>,

    /// Path to persisted TLS certificate PEM file (defaults to `<tls-dir>/hub.crt`).
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,

    /// Path to persisted TLS private key PEM file (defaults to `<tls-dir>/hub.key`).
    #[arg(long)]
    pub tls_key: Option<PathBuf>,

    /// Directory used to persist `hub.crt` / `hub.key` across restarts when `--wss-bind` is set
    /// (defaults to `<data-dir>/tls`).
    #[arg(long)]
    pub tls_dir: Option<PathBuf>,

    /// Opt into ephemeral in-memory TLS cert/key generation (fingerprint changes on restart).
    #[arg(long, default_value_t = false)]
    pub ephemeral_tls: bool,

    /// Path to a JSON configuration file (paired devices, agent policy, flasher origins).
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Directory used for atomic JSON persistence of `scene.json` and paired devices metadata
    /// (defaults to the per-user app data directory, e.g. `%LOCALAPPDATA%/openplaten`).
    #[arg(long)]
    pub data_dir: Option<PathBuf>,

    /// Optional directory containing Lua 5.4 scripts (`*.lua`) to load into `LuaSupervisor`
    /// (auto-discovers `<data-dir>/scripts`, `<exe-dir>/scripts`, or `./scripts` when omitted).
    #[arg(long)]
    pub scripts_dir: Option<PathBuf>,

    /// Explicitly allowlist an executable name for userspace Lua `ctx:exec(...)` calls
    /// (repeatable; zero-shell direct `argv` only; deny-by-default when omitted).
    #[arg(long = "lua-allow-exec")]
    pub lua_allow_exec: Vec<String>,

    /// Opt local standalone agent into safe preset capabilities (`MediaControl`,
    /// `VolumeControl`, `WindowMetadata`, and allowlisted `NamedHotkeys` for `"edit.copy"` /
    /// `"edit.paste"`). High-privilege capabilities remain disabled.
    #[arg(long, default_value_t = false)]
    pub standalone_preset: bool,

    /// Register login auto-start (Windows `HKCU\...\Run`, Linux XDG `.desktop`, macOS `LaunchAgent`) and exit.
    #[arg(long, default_value_t = false)]
    pub install_autostart: bool,

    /// Remove login auto-start registration and exit.
    #[arg(long, default_value_t = false)]
    pub uninstall_autostart: bool,

    /// Print whether OS login auto-start is currently enabled and exit.
    #[arg(long, default_value_t = false)]
    pub autostart_status: bool,

    /// Run with a native system tray / menu bar icon (Windows Win32 / macOS `NSStatusItem`).
    #[arg(long, default_value_t = false)]
    pub tray: bool,

    /// DEV BENCH ONLY: pair `<device_id>` with the well-known dev bench PSK for rapid local
    /// hardware bring-up (never enabled by default; emits a loud WARN log).
    #[arg(long)]
    pub dev_bench_device: Option<String>,

    /// Explicit USB serial port path (e.g. `COM9` or `/dev/ttyACM0`).
    #[arg(long)]
    pub serial_port: Option<String>,

    /// Disable automatic USB VID/PID (`303A:1001`) port scanning.
    #[arg(long, default_value_t = false)]
    pub no_serial_scan: bool,

    /// Logical Hub identifier.
    #[arg(long)]
    pub hub_id: Option<String>,
}

/// Readiness signal emitted immediately after the Hub binds its loopback Control API listener.
pub struct EmbeddedHubReady {
    /// Actual bound loopback socket address.
    pub bind_addr: SocketAddr,
    /// Active bearer token protecting the Control API.
    pub token: Zeroizing<String>,
}

#[derive(Debug, Parser)]
#[command(name = "platen-hub", version, about = "Platen Hub daemon (OpenPlaten)")]
struct StandaloneCli {
    #[command(flatten)]
    hub: HubCliArgs,
}

/// Ensure `<data_dir>/hub-config.json` exists with a valid `api_token`.
///
/// - When the file is missing, writes a clean BOM-free default JSON config with a
///   cryptographically random 64-char hex token generated via `OsRng` using atomic rename.
/// - When the file already exists, preserves all existing fields and returns its `api_token`
///   (generating and persisting a fresh token only if `api_token` is missing, `null`, or empty).
pub fn ensure_default_hub_config(data_dir: &Path) -> Result<(PathBuf, Zeroizing<String>), String> {
    let store = HubStore::new(data_dir.to_path_buf())
        .map_err(|err| format!("failed to prepare data dir '{}': {err}", data_dir.display()))?;
    let config_path = store.data_dir().join(HUB_CONFIG_FILE_NAME);

    if config_path.exists() {
        let raw_bytes = fs::read(&config_path)
            .map_err(|err| format!("failed to read '{}': {err}", config_path.display()))?;
        let raw_text = Zeroizing::new(
            String::from_utf8(raw_bytes)
                .map_err(|err| format!("invalid UTF-8 in '{}': {err}", config_path.display()))?,
        );
        let trimmed = raw_text
            .strip_prefix('\u{FEFF}')
            .unwrap_or(raw_text.as_str());
        let mut value: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("invalid JSON in '{}': {err}", config_path.display()))?;
        let Some(obj) = value.as_object_mut() else {
            return Err(format!(
                "expected top-level JSON object in '{}'",
                config_path.display()
            ));
        };

        if let Some(existing) = obj.get("api_token").and_then(Value::as_str) {
            let tok = existing.trim();
            if !tok.is_empty() {
                ApiToken::new(tok.to_owned()).map_err(|err| {
                    format!("invalid api_token in '{}': {err}", config_path.display())
                })?;
                return Ok((config_path, Zeroizing::new(tok.to_owned())));
            }
        }

        let generated = ApiToken::generate();
        let token_copy = Zeroizing::new(generated.as_str().to_owned());
        obj.insert(
            "api_token".to_owned(),
            Value::String(token_copy.to_string()),
        );
        write_json_no_bom_atomic(&config_path, &value)?;
        return Ok((config_path, token_copy));
    }

    let generated = ApiToken::generate();
    let token_copy = Zeroizing::new(generated.as_str().to_owned());
    let mut obj = Map::new();
    obj.insert(
        "hub_id".to_owned(),
        Value::String(DEFAULT_HUB_ID.to_owned()),
    );
    obj.insert(
        "api_token".to_owned(),
        Value::String(token_copy.to_string()),
    );
    obj.insert(
        "bind_addr".to_owned(),
        Value::String(DEFAULT_BIND_ADDR.to_string()),
    );
    obj.insert("serial_scan_enabled".to_owned(), Value::Bool(true));

    write_json_no_bom_atomic(&config_path, &Value::Object(obj))?;
    Ok((config_path, token_copy))
}

fn write_json_no_bom_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let mut serialized = serde_json::to_vec_pretty(value)
        .map_err(|err| format!("failed to serialize '{}': {err}", path.display()))?;
    serialized.push(b'\n');
    let bytes = Zeroizing::new(serialized);
    atomic_write_bytes(path, &bytes)
        .map_err(|err| format!("failed to atomically write '{}': {err}", path.display()))
}

fn dir_has_lua_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let p = entry.path();
        p.is_file()
            && p.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
    })
}

/// Auto-discover the default Lua `scripts/` directory when `--scripts-dir` is omitted.
///
/// Checks `<data_dir>/scripts`, `<exe_dir>/scripts`, `<app_bundle>/Contents/Resources/scripts`,
/// and `./scripts` in order, preferring directories containing `init.lua` and falling back to
/// directories containing any `*.lua` file.
#[must_use]
pub fn discover_default_scripts_dir(data_dir: &Path) -> Option<PathBuf> {
    let mut candidates = vec![data_dir.join("scripts")];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("scripts"));
        if dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
            && let Some(contents) = dir.parent()
            && contents.file_name().and_then(|n| n.to_str()) == Some("Contents")
        {
            candidates.push(contents.join("Resources").join("scripts"));
        }
    }
    candidates.push(PathBuf::from("scripts"));

    for candidate in &candidates {
        if candidate.is_dir() && candidate.join("init.lua").is_file() {
            return Some(candidate.clone());
        }
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.is_dir() && dir_has_lua_file(candidate))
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

fn env_api_token_present() -> bool {
    std::env::var("PLATEN_HUB_API_TOKEN").is_ok_and(|val| !val.trim().is_empty())
}

fn build_hub_config(
    args: &HubCliArgs,
    file_cfg: Option<&mut HubFileConfig>,
) -> Result<HubConfig, String> {
    let api_token = match std::env::var("PLATEN_HUB_API_TOKEN") {
        Ok(mut val) if !val.is_empty() => {
            let trimmed = val.trim().to_owned();
            val.zeroize();
            ApiToken::new(trimmed).map_err(|err| err.to_string())?
        }
        _ => match file_cfg.as_deref().and_then(|f| f.api_token.as_ref()) {
            Some(tok) if !tok.is_empty() => {
                ApiToken::new(tok.clone()).map_err(|err| err.to_string())?
            }
            _ => ApiToken::generate(),
        },
    };

    let bind_addr = args
        .bind
        .or_else(|| {
            args.port
                .map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
        })
        .or_else(|| file_cfg.as_deref().and_then(|f| f.bind_addr))
        .unwrap_or(DEFAULT_BIND_ADDR);

    if !bind_addr.ip().is_loopback() {
        return Err(format!(
            "refusing to bind Control API to non-loopback address `{bind_addr}` (only 127.0.0.1 or ::1 allowed)"
        ));
    }

    let mut config = HubConfig::new(api_token);
    config.bind_addr = bind_addr;
    if let Some(hub_id) = args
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
        config
            .lua_allowed_http_hosts
            .clone_from(&fcfg.lua_allowed_http_hosts);
        config.paired_devices = fcfg.parse_paired_devices().map_err(|err| err.to_string())?;
        config.paired_agents = fcfg.parse_paired_agents().map_err(|err| err.to_string())?;
        // Immediately wipe raw api_token and hex PSK copies from the parsed file config.
        fcfg.zeroize_secrets();
    }
    for prog in &args.lua_allow_exec {
        let trimmed = prog.trim();
        if !trimmed.is_empty() && !config.lua_allowed_exec.iter().any(|p| p == trimmed) {
            config.lua_allowed_exec.push(trimmed.to_owned());
        }
    }
    if let Some(ref dev_id) = args.dev_bench_device {
        tracing::warn!(
            device_id = %dev_id,
            "DEV BENCH MODE ACTIVE: pairing device with well-known insecure dev bench PSK — DO NOT USE IN PRODUCTION"
        );
        if config.find_device(dev_id).is_none() {
            let psk = Psk::new(DEV_BENCH_PSK.as_bytes().to_vec()).map_err(|err| err.to_string())?;
            config
                .paired_devices
                .push(PairedDevice::new(dev_id, psk, "Dev Bench Deck").map_err(|e| e.to_string())?);
        }
    }
    if args.no_serial_scan {
        config.serial_scan_enabled = false;
    }

    Ok(config)
}

async fn spawn_wss_listener_if_configured(
    args: &HubCliArgs,
    file_cfg: Option<&HubFileConfig>,
    data_dir: &Path,
    state: &Arc<HubState>,
    cancel: &CancellationToken,
) -> Result<Option<tokio::task::JoinHandle<()>>, String> {
    let wss_bind_addr = args
        .wss_bind
        .or_else(|| file_cfg.and_then(|f| f.wss_bind_addr));
    let Some(wss_addr) = wss_bind_addr else {
        return Ok(None);
    };
    let detected_sans = if wss_addr.ip().is_unspecified() {
        crate::detect_lan_san_hosts()
    } else {
        Vec::new()
    };
    let mut san_hosts: Vec<String> = args.wss_sans.clone();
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

    let tls_identity = if args.ephemeral_tls {
        Arc::new(
            HubTlsIdentity::generate_ephemeral(&state.config().hub_id, &san_hosts)
                .map_err(|err| err.to_string())?,
        )
    } else {
        let default_tls_dir = args.tls_dir.clone().unwrap_or_else(|| data_dir.join("tls"));
        let cert_path = args
            .tls_cert
            .clone()
            .or_else(|| file_cfg.and_then(|f| f.tls_cert_path.clone()))
            .unwrap_or_else(|| default_tls_dir.join("hub.crt"));
        let key_path = args
            .tls_key
            .clone()
            .or_else(|| file_cfg.and_then(|f| f.tls_key_path.clone()))
            .unwrap_or_else(|| default_tls_dir.join("hub.key"));
        Arc::new(
            HubTlsIdentity::load_or_generate(
                &cert_path,
                &key_path,
                &state.config().hub_id,
                &san_hosts,
            )
            .map_err(|err| err.to_string())?,
        )
    };

    let wss_listener = TcpListener::bind(wss_addr)
        .await
        .map_err(|err| format!("failed to bind wss listener on {wss_addr}: {err}"))?;
    let wss_local = wss_listener
        .local_addr()
        .map_err(|err| format!("failed to read wss local address: {err}"))?;
    let suggested_wss_urls =
        crate::build_suggested_wss_urls(wss_local, &args.wss_sans, &detected_sans);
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
        ephemeral = args.ephemeral_tls,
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
) -> Result<Option<Arc<LuaSupervisor>>, String> {
    let Some(dir) = scripts_dir else {
        return Ok(None);
    };
    state.set_scripts_dir(Some(dir.clone()));
    let mut cfg = LuaRuntimeConfig::default();
    cfg.sandbox.scripts_dir = Some(dir.clone());
    cfg.http_policy
        .allow_private_hosts
        .clone_from(&state.config().lua_allowed_http_hosts);
    cfg.http_policy.max_timeout_ms = crate::lua_bridge::MAX_LUA_HTTP_TIMEOUT_MS;
    let bridge = Arc::new(HubLuaBridge::new(Arc::clone(state)));
    let supervisor = Arc::new(LuaSupervisor::spawn(cfg, bridge).map_err(|err| err.to_string())?);
    let (reports, errors) = load_scripts_from_dir_with_errors(&supervisor, dir)
        .await
        .map_err(|err| err.to_string())?;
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

fn load_hub_file_config_for_args(args: &HubCliArgs) -> Result<Option<HubFileConfig>, String> {
    if let Some(path) = args.config.as_deref() {
        return HubFileConfig::load_from_path(path)
            .map(Some)
            .map_err(|err| format!("failed to load config '{}': {err}", path.display()));
    }

    let bootstrap_dir = args
        .data_dir
        .clone()
        .unwrap_or_else(HubStore::default_data_dir);
    let default_cfg_path = bootstrap_dir.join(HUB_CONFIG_FILE_NAME);

    if env_api_token_present() {
        if default_cfg_path.is_file() {
            return HubFileConfig::load_from_path(&default_cfg_path)
                .map(Some)
                .map_err(|err| {
                    format!(
                        "failed to load config '{}': {err}",
                        default_cfg_path.display()
                    )
                });
        }
        return Ok(None);
    }

    let (cfg_path, _) = ensure_default_hub_config(&bootstrap_dir)?;
    HubFileConfig::load_from_path(&cfg_path)
        .map(Some)
        .map_err(|err| format!("failed to load config '{}': {err}", cfg_path.display()))
}

fn init_store_and_scene(
    args: &HubCliArgs,
    file_cfg: Option<&HubFileConfig>,
) -> Result<(Arc<HubStore>, SceneDocument), String> {
    let data_dir = args
        .data_dir
        .clone()
        .or_else(|| file_cfg.and_then(|f| f.data_dir.clone()))
        .unwrap_or_else(HubStore::default_data_dir);
    let store = Arc::new(HubStore::new(data_dir).map_err(|err| err.to_string())?);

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

fn handle_autostart_flags(args: &HubCliArgs) -> Result<bool, String> {
    if args.install_autostart {
        let mech = platform_integration::autostart_mechanism();
        let enabled = platform_integration::set_autostart_enabled(true)?;
        println!("Login auto-start ({mech}) enabled: {enabled}");
        if let Some(detail) = platform_integration::autostart_detail()? {
            println!("Entry: {detail}");
        }
        return Ok(true);
    }
    if args.uninstall_autostart {
        let mech = platform_integration::autostart_mechanism();
        let enabled = platform_integration::set_autostart_enabled(false)?;
        println!("Login auto-start ({mech}) enabled: {enabled}");
        return Ok(true);
    }
    if args.autostart_status {
        let mech = platform_integration::autostart_mechanism();
        let enabled = platform_integration::is_autostart_enabled()?;
        println!("mechanism={mech}");
        println!("enabled={enabled}");
        if let Some(detail) = platform_integration::autostart_detail()? {
            println!("entry={detail}");
        }
        return Ok(true);
    }
    Ok(false)
}

/// Run the Hub lifecycle asynchronously until `cancel` is triggered or Ctrl-C arrives.
///
/// When `ready_tx` is provided, sends [`EmbeddedHubReady`] immediately after binding the
/// loopback Control API socket so an embedded desktop shell can connect with zero race condition.
pub async fn run_hub_with_shutdown(
    args: HubCliArgs,
    cancel: CancellationToken,
    ready_tx: Option<oneshot::Sender<EmbeddedHubReady>>,
) -> Result<(), String> {
    run_hub_with_menubar_state(args, cancel, ready_tx, None).await
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn run_hub_with_menubar_state(
    args: HubCliArgs,
    cancel: CancellationToken,
    ready_tx: Option<oneshot::Sender<EmbeddedHubReady>>,
    hub_state_tx: Option<std::sync::mpsc::SyncSender<Arc<HubState>>>,
) -> Result<(), String> {
    if handle_autostart_flags(&args)? {
        return Ok(());
    }

    let mut file_cfg = load_hub_file_config_for_args(&args)?;
    let config = build_hub_config(&args, file_cfg.as_mut())?;
    let bind_addr = config.bind_addr;

    let targets = Arc::new(TargetRegistry::new());
    let mut standalone_bg_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    if args.mode == RunMode::Standalone {
        let mut policy = file_cfg
            .as_ref()
            .and_then(|f| f.agent_policy.clone())
            .unwrap_or_default();
        if args.standalone_preset {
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

    let (store, initial_scene) = init_store_and_scene(&args, file_cfg.as_ref())?;

    let state = Arc::new(
        HubState::with_store(config, targets, initial_scene, Some(Arc::clone(&store)))
            .map_err(|err| err.to_string())?,
    );

    let device_meta = state.paired_device_metas_snapshot();
    if let Err(err) = store.save_paired_devices(&device_meta) {
        tracing::warn!(error = %err, "failed persisting paired devices metadata");
    }

    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| format!("failed to bind Control API on {bind_addr}: {err}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| format!("failed to inspect Control API address: {err}"))?;

    let is_embedded = ready_tx.is_some();
    if let Some(tx) = ready_tx {
        let _ = tx.send(EmbeddedHubReady {
            bind_addr: local_addr,
            token: Zeroizing::new(state.config().api_token.as_str().to_owned()),
        });
    } else {
        eprintln!(
            "Control API: http://{local_addr} | Token: {}",
            state.config().api_token.as_str()
        );
    }

    let effective_scripts_dir = args
        .scripts_dir
        .clone()
        .or_else(|| discover_default_scripts_dir(store.data_dir()));

    tracing::info!(
        mode = ?args.mode,
        embedded = is_embedded,
        bind = %local_addr,
        serial_scan = state.config().serial_scan_enabled,
        explicit_port = ?args.serial_port,
        scripts_dir = ?effective_scripts_dir,
        paired_devices = device_meta.len(),
        "openplaten-hub started"
    );

    let lua_supervisor = start_lua_if_configured(effective_scripts_dir.as_ref(), &state).await?;
    let telemetry_task = spawn_telemetry_patch_loop(
        Arc::clone(&state),
        DEFAULT_TELEMETRY_PATCH_INTERVAL,
        cancel.clone(),
    );
    let wss_task = spawn_wss_listener_if_configured(
        &args,
        file_cfg.as_ref(),
        store.data_dir(),
        &state,
        &cancel,
    )
    .await?;

    let usb_task = if args.serial_port.is_some() || state.config().serial_scan_enabled {
        Some(tokio::spawn(run_usb_supervisor(
            Arc::clone(&state),
            args.serial_port,
            cancel.clone(),
        )))
    } else {
        None
    };

    let api_cancel = cancel.clone();
    let api_state = Arc::clone(&state);
    let api_task =
        tokio::spawn(async move { serve_control_api(listener, api_state, api_cancel).await });

    let external_menubar = hub_state_tx.is_some();
    if let Some(tx) = hub_state_tx {
        let _ = tx.send(Arc::clone(&state));
    }

    let mut tray_handle = if args.tray && !external_menubar {
        match platform_integration::spawn_system_tray(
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

/// Initialize default `tracing_subscriber` formatting safely (idempotent if already initialized).
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();
}

/// Run parsed [`HubCliArgs`] with platform-appropriate event-loop placement:
/// - On macOS with `--tray`, runs `NSApplication` + `NSStatusItem` on the main thread and the
///   Tokio Hub runtime on a background thread.
/// - On Windows with `--tray`, runs Tokio on the main thread and spawns the Win32 tray thread.
/// - On all other targets / headless runs, runs Tokio directly until shutdown.
pub fn run_hub_cli(args: HubCliArgs) -> Result<(), String> {
    if handle_autostart_flags(&args)? {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    if args.tray {
        return crate::macos_integration::run_hub_with_macos_menubar(args);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to create Tokio runtime: {err}"))?;
    runtime.block_on(run_hub_with_shutdown(args, CancellationToken::new(), None))
}

/// Parse standalone `platen-hub` CLI arguments and run the Hub until shutdown.
pub fn run_cli() -> Result<(), String> {
    init_tracing();
    let cli = StandaloneCli::parse();
    run_hub_cli(cli.hub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("openplaten-runner-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ensure_default_hub_config_creates_bom_free_json_and_preserves_existing_token() {
        let tmp = TempDirGuard::new("ensure-cfg");
        let (path, token1) = ensure_default_hub_config(&tmp.0).expect("create default config");
        assert_eq!(path, tmp.0.join(HUB_CONFIG_FILE_NAME));
        assert_eq!(token1.len(), 64);
        assert!(token1.bytes().all(|b| b.is_ascii_hexdigit()));

        let raw_bytes = fs::read(&path).expect("read config bytes");
        assert!(
            !raw_bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "hub-config.json must not contain a UTF-8 BOM"
        );
        let parsed: Value = serde_json::from_slice(&raw_bytes).expect("parse config json");
        assert_eq!(parsed["api_token"].as_str(), Some(token1.as_str()));
        assert_eq!(parsed["bind_addr"].as_str(), Some("127.0.0.1:4170"));
        assert_eq!(parsed["serial_scan_enabled"].as_bool(), Some(true));

        // Second call preserves the exact token.
        let (_, token2) = ensure_default_hub_config(&tmp.0).expect("reload default config");
        assert_eq!(token1.as_str(), token2.as_str());

        // Existing config missing/empty api_token gets populated while keeping sibling fields.
        let custom = serde_json::json!({
            "hub_id": "custom-hub",
            "api_token": "",
            "lua_allowed_exec": ["rex"]
        });
        fs::write(&path, serde_json::to_vec(&custom).expect("serialize")).expect("write");
        let (_, token3) = ensure_default_hub_config(&tmp.0).expect("backfill empty token");
        assert_eq!(token3.len(), 64);
        assert!(token3.bytes().all(|b| b.is_ascii_hexdigit()));
        let after: Value =
            serde_json::from_slice(&fs::read(&path).expect("read")).expect("parse after");
        assert_eq!(after["hub_id"].as_str(), Some("custom-hub"));
        assert_eq!(after["lua_allowed_exec"][0].as_str(), Some("rex"));
        assert_eq!(after["api_token"].as_str(), Some(token3.as_str()));
    }

    #[test]
    fn discover_default_scripts_dir_prefers_data_dir_init_lua() {
        let tmp = TempDirGuard::new("scripts");
        let scripts = tmp.0.join("scripts");
        fs::create_dir_all(&scripts).expect("create scripts dir");
        fs::write(scripts.join("init.lua"), "-- init\n").expect("write init.lua");

        assert_eq!(discover_default_scripts_dir(&tmp.0), Some(scripts));
    }

    #[test]
    fn hub_cli_args_parses_port_and_standalone_flags() {
        let cli = StandaloneCli::try_parse_from([
            "platen-hub",
            "--port",
            "4299",
            "--standalone-preset",
            "--tray",
            "--wss-bind",
            "0.0.0.0:4171",
        ])
        .expect("parse standalone hub args");
        assert_eq!(cli.hub.port, Some(4299));
        assert!(cli.hub.standalone_preset);
        assert!(cli.hub.tray);
        assert_eq!(
            cli.hub.wss_bind,
            Some("0.0.0.0:4171".parse().expect("valid socket addr"))
        );
    }
}
