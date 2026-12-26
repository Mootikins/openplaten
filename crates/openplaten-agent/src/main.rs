//! Standalone multi-computer interactive user-session `openplaten-agent` binary
//! (`docs/ARCHITECTURE.md` §2, §7.2, §8.1).
//!
//! Dials outbound to `openplaten-hub`'s `/ws/agent` endpoint over certificate-pinned `wss://`
//! (never opens a listening input-injection port and never bypasses TLS pinning),
//! enforces local `CapabilityPolicy`, and supervises `ActiveKeyLeaseManager` via
//! `spawn_lease_reaper` + `spawn_desktop_lock_monitor`.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use openplaten_agent::client::{AgentClientConfig, run_with_reconnect_backoff};
use openplaten_agent::{
    AgentExecutor, Capability, CapabilityPolicy, HotkeySpec, Modifier, NativeBackend, PhysicalKey,
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use zeroize::{Zeroize as _, Zeroizing};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CapabilityArg {
    HealthTelemetry,
    MediaControl,
    VolumeControl,
    WindowMetadata,
    ApprovedAppLaunch,
    NamedHotkeys,
    ArbitraryKeyboard,
    ArbitraryText,
    ArbitraryProcess,
    ShellExecution,
}

impl From<CapabilityArg> for Capability {
    fn from(value: CapabilityArg) -> Self {
        match value {
            CapabilityArg::HealthTelemetry => Self::HealthTelemetry,
            CapabilityArg::MediaControl => Self::MediaControl,
            CapabilityArg::VolumeControl => Self::VolumeControl,
            CapabilityArg::WindowMetadata => Self::WindowMetadata,
            CapabilityArg::ApprovedAppLaunch => Self::ApprovedAppLaunch,
            CapabilityArg::NamedHotkeys => Self::NamedHotkeys,
            CapabilityArg::ArbitraryKeyboard => Self::ArbitraryKeyboard,
            CapabilityArg::ArbitraryText => Self::ArbitraryText,
            CapabilityArg::ArbitraryProcess => Self::ArbitraryProcess,
            CapabilityArg::ShellExecution => Self::ShellExecution,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "platen-agent",
    version,
    about = "Standalone interactive user-session OS agent for OpenPlaten"
)]
struct Cli {
    /// Hub `wss://` URL (e.g. `wss://192.168.1.10:4171/ws/agent` or `wss://127.0.0.1:4171`).
    #[arg(long)]
    hub_url: String,

    /// Stable target/agent identifier paired on the Hub (e.g. `workstation`, `macbook`).
    #[arg(long)]
    agent_id: String,

    /// Pre-shared agent token/PSK (hex matching Hub `psk_hex`, raw string >= 16 bytes,
    /// or explicit `hex:` / `raw:` prefix). May also be provided via `PLATEN_AGENT_TOKEN`
    /// or `--token-file`.
    #[arg(
        long,
        env = "PLATEN_AGENT_TOKEN",
        hide_env_values = true,
        conflicts_with = "token_file"
    )]
    token: Option<String>,

    /// Path to a file containing the pre-shared agent token/PSK (recommended over `--token`
    /// so the secret does not appear in process command lines).
    #[arg(long, conflicts_with = "token")]
    token_file: Option<PathBuf>,

    /// Mandatory SHA-256 fingerprint of the Hub's ECDSA P-256 TLS certificate
    /// (64-char hex or colon-separated hex). Unverified TLS is never permitted.
    #[arg(long)]
    pin_sha256: String,

    /// Enable the safe standalone preset (`media_control`, `volume_control`, and allowlisted
    /// named hotkeys `edit.copy` / `edit.paste`). High-privilege capabilities stay disabled.
    #[arg(long, default_value_t = false)]
    standalone_preset: bool,

    /// Explicitly grant one or more capabilities in the local Agent policy (repeatable).
    #[arg(long = "allow-capability", value_enum)]
    allow_capabilities: Vec<CapabilityArg>,

    /// Initial reconnect backoff in milliseconds (default 500, minimum 50).
    #[arg(long, default_value_t = 500)]
    initial_backoff_ms: u64,

    /// Maximum reconnect backoff in milliseconds (default 30000, clamped >= initial).
    #[arg(long, default_value_t = 30_000)]
    max_backoff_ms: u64,
}

fn load_token_secret(cli: &mut Cli) -> Result<Zeroizing<String>, Box<dyn std::error::Error>> {
    if let Some(ref path) = cli.token_file {
        let mut raw = fs::read_to_string(path)?;
        let stripped = raw
            .strip_prefix('\u{FEFF}')
            .unwrap_or(&raw)
            .trim()
            .to_owned();
        raw.zeroize();
        return Ok(Zeroizing::new(stripped));
    }
    if let Some(mut tok) = cli.token.take() {
        let secret = Zeroizing::new(tok.clone());
        tok.zeroize();
        return Ok(secret);
    }
    Err("either --token, PLATEN_AGENT_TOKEN, or --token-file must be provided".into())
}

fn build_policy(cli: &Cli) -> CapabilityPolicy {
    let mut policy = CapabilityPolicy::default();
    if cli.standalone_preset {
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
    for &cap_arg in &cli.allow_capabilities {
        let cap: Capability = cap_arg.into();
        if cap.is_high_privilege() {
            tracing::warn!(
                capability = %cap,
                "explicitly enabling high-privilege capability via --allow-capability"
            );
        }
        policy.grant(cap);
    }
    policy
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let mut cli = Cli::parse();
    let token_secret = load_token_secret(&mut cli)?;
    let mut cfg = AgentClientConfig::from_raw(
        &cli.hub_url,
        &cli.agent_id,
        token_secret.as_str(),
        &cli.pin_sha256,
    )?;
    // Explicitly drop and zeroize the raw secret string immediately after Psk construction.
    drop(token_secret);

    cfg.initial_backoff =
        Duration::from_millis(cli.initial_backoff_ms).max(Duration::from_millis(50));
    cfg.max_backoff = Duration::from_millis(cli.max_backoff_ms).max(cfg.initial_backoff);

    let policy = build_policy(&cli);
    let executor = AgentExecutor::new(NativeBackend::new(), policy);
    let reaper_handle = executor.spawn_lease_reaper(Duration::from_millis(250));
    let lock_handle = executor.spawn_desktop_lock_monitor(Duration::from_millis(250));

    let cancel = CancellationToken::new();
    tracing::info!(
        hub_url = %cfg.hub_url.ws_uri,
        agent_id = %cfg.agent_id,
        standalone_preset = cli.standalone_preset,
        "starting standalone openplaten-agent"
    );

    let run_cancel = cancel.clone();
    let run_exec = executor.clone();
    let client_task = tokio::spawn(async move {
        run_with_reconnect_backoff(cfg, run_exec, run_cancel).await;
    });

    tokio::signal::ctrl_c().await?;
    tracing::info!("shutdown signal received; stopping openplaten-agent");
    cancel.cancel();

    let _ = client_task.await;
    let _ = executor.release_all().await;
    reaper_handle.abort();
    lock_handle.abort();

    Ok(())
}
