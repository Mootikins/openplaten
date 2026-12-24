//! `cyd-hub` CLI entrypoint supporting `--mode standalone` (Hub + local OS Agent)
//! and `--mode hub` (headless Hub daemon).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use cyd_agent::{
    AgentExecutor, Capability, CapabilityPolicy, HotkeySpec, Modifier, NativeBackend, PhysicalKey,
};
use cyd_hub::{
    ApiToken, DEFAULT_BIND_ADDR, HubConfig, HubFileConfig, HubState, HubTlsIdentity,
    LocalAgentTarget, TargetAgent, TargetRegistry, default_phase1b_scene, run_usb_supervisor,
    serve_control_api, serve_wss_hub_listener,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RunMode {
    /// Run Hub + local interactive user-session OS Agent in one process (default).
    Standalone,
    /// Run central Hub daemon without registering a local OS Agent.
    Hub,
}

#[derive(Debug, Parser)]
#[command(name = "cyd-hub", version, about = "cyd-deck Hub daemon")]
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

    /// Path to persisted TLS certificate PEM file (defaults to `<tls-dir>/hub.crt`).
    #[arg(long)]
    tls_cert: Option<PathBuf>,

    /// Path to persisted TLS private key PEM file (defaults to `<tls-dir>/hub.key`).
    #[arg(long)]
    tls_key: Option<PathBuf>,

    /// Directory used to persist `hub.crt` / `hub.key` across restarts when `--wss-bind` is set.
    #[arg(long, default_value = "cyd-hub-tls")]
    tls_dir: PathBuf,

    /// Opt into ephemeral in-memory TLS cert/key generation (fingerprint changes on restart).
    #[arg(long, default_value_t = false)]
    ephemeral_tls: bool,

    /// Path to a JSON configuration file (paired devices, agent policy, flasher origins).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Opt local standalone agent into Phase 1B preset capabilities (`MediaControl`,
    /// `VolumeControl`, and allowlisted `NamedHotkeys` for `"edit.copy"` / `"edit.paste"`).
    /// High-privilege capabilities remain disabled.
    #[arg(long, default_value_t = false)]
    standalone_preset: bool,

    /// Explicit USB serial port path (e.g. `COM5` or `/dev/ttyACM0`).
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
    file_cfg: Option<&HubFileConfig>,
) -> Result<(HubConfig, bool), Box<dyn std::error::Error>> {
    let (api_token, ephemeral_generated) = match std::env::var("CYD_HUB_API_TOKEN") {
        Ok(val) if !val.is_empty() => (ApiToken::new(val)?, false),
        _ => match file_cfg.and_then(|f| f.api_token.as_ref()) {
            Some(tok) if !tok.is_empty() => (ApiToken::new(tok.clone())?, false),
            _ => (ApiToken::generate(), true),
        },
    };

    let bind_addr = cli
        .bind
        .or_else(|| file_cfg.and_then(|f| f.bind_addr))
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
        .or_else(|| file_cfg.and_then(|f| f.hub_id.clone()))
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
        config.paired_devices = fcfg.parse_paired_devices()?;
        config.paired_agents = fcfg.parse_paired_agents()?;
    }
    if cli.no_serial_scan {
        config.serial_scan_enabled = false;
    }

    Ok((config, ephemeral_generated))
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
    let mut san_hosts = Vec::new();
    if !wss_addr.ip().is_unspecified() {
        san_hosts.push(wss_addr.ip().to_string());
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
    println!(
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let file_cfg = match cli.config.as_deref() {
        Some(path) => Some(HubFileConfig::load_from_path(path)?),
        None => None,
    };
    let (config, ephemeral_generated) = build_hub_config(&cli, file_cfg.as_ref())?;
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
                "applied --standalone-preset (MediaControl, VolumeControl, NamedHotkeys: edit.copy, edit.paste)"
            );
        }

        let executor = AgentExecutor::new(NativeBackend::new(), policy);
        standalone_bg_tasks.push(executor.spawn_lease_reaper(Duration::from_millis(250)));
        standalone_bg_tasks.push(executor.spawn_desktop_lock_monitor(Duration::from_millis(250)));

        let local_target = Arc::new(LocalAgentTarget::new("local", executor));
        targets.register(local_target as Arc<dyn TargetAgent>);
        tracing::info!("registered local standalone OS agent target `local`");
    }

    let state = Arc::new(HubState::new(config, targets, default_phase1b_scene())?);
    let cancel = CancellationToken::new();

    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    if ephemeral_generated {
        // Printed explicitly once for local operator bootstrap; never logged via Debug structs.
        println!(
            "[LOCAL OPERATOR BOOTSTRAP] Control API: http://{local_addr} | Bearer token: {}",
            state.config().api_token.as_str()
        );
    }

    tracing::info!(
        mode = ?cli.mode,
        bind = %local_addr,
        serial_scan = state.config().serial_scan_enabled,
        explicit_port = ?cli.serial_port,
        paired_devices = state.config().paired_devices.len(),
        "cyd-hub started"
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

    tokio::signal::ctrl_c().await?;
    tracing::info!("shutdown signal received; stopping cyd-hub");
    cancel.cancel();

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
