//! Unified native `platen` desktop binary for `OpenPlaten`.
//!
//! Supports three modes from a single executable:
//! - `platen` (default, zero-arg double-click ready): auto-resolves credentials from
//!   `<data_dir>/hub-config.json`, attaches to an already-running loopback Hub if reachable, or
//!   embeds `openplaten-hub` in-process (standalone mode + local OS Agent + `wss://` + Lua) before
//!   opening the native GPUI console window.
//! - `platen hub [args...]`: runs headless or system-tray Hub mode with zero GPU initialization.
//! - `platen cli [args...]`: runs the full CLI over the loopback Control API with zero GPU init.

mod action_builder;
mod bindings;
mod deck_ops;
mod flasher;
mod history;
mod hub_client;
mod icons;
mod inputs;
mod presets;
mod studio;
mod theme;
mod ui;
mod ui_deck;
mod ui_docs;
mod ui_scripts;
mod ui_shared;
mod ui_studio;
mod ui_updates;
mod updater;

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use gpui::{
    App, AppContext as _, Bounds, SharedString, TitlebarOptions, WindowBounds, WindowOptions, px,
    size,
};
use gpui_component::Root;
use openplaten_hub::runner::{
    DEFAULT_EMBEDDED_WSS_BIND, EmbeddedHubReady, HubCliArgs, RunMode, ensure_default_hub_config,
    init_tracing, run_hub_with_shutdown,
};
use openplaten_hub::store::HubStore;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::hub_client::{BearerToken, DEFAULT_HUB_URL, HubClient, LoopbackHubUrl};
use crate::icons::{CombinedAssetSource, HubIconAssetSource};
use crate::ui::ControlConsole;

/// Default native window dimensions (`1360x820` pro-desktop studio console).
const DEFAULT_WINDOW_WIDTH: f32 = 1360.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 820.0;

/// Fast loopback probe timeout used before deciding to spawn an embedded Hub.
const HUB_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum time to wait for the embedded Hub to bind its loopback Control API listener.
const EMBEDDED_HUB_READY_TIMEOUT: Duration = Duration::from_secs(3);

/// Bounded shutdown wait for the embedded Hub thread when quitting the desktop app.
const EMBEDDED_HUB_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(
    name = "platen",
    version,
    about = "Platen — unified desktop console, Hub daemon, ESP32-S3 flasher & CLI (OpenPlaten)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<TopCommand>,

    #[command(flatten)]
    gui: GuiArgs,
}

#[derive(Debug, Subcommand)]
enum TopCommand {
    /// Run the headless or system-tray Hub daemon (zero GPU initialization).
    Hub(Box<HubCliArgs>),

    /// Run the `OpenPlaten` CLI over the loopback Control API (zero GPU initialization).
    #[command(disable_help_flag = true, disable_version_flag = true)]
    Cli {
        /// Arguments forwarded directly to `platen-cli`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
}

#[derive(Debug, Args)]
struct GuiArgs {
    /// Loopback Hub Control API URL (must be `http://127.0.0.1:<port>`, `http://localhost:<port>`,
    /// or `http://[::1]:<port>`).
    #[arg(long, default_value = DEFAULT_HUB_URL)]
    hub_url: String,

    /// Hub Control API Bearer token (can also be supplied via `PLATEN_HUB_API_TOKEN`).
    #[arg(long, env = "PLATEN_HUB_API_TOKEN", hide_env_values = true)]
    token: Option<String>,

    /// Path to a UTF-8 file containing the Hub Control API Bearer token (strips UTF-8 BOM).
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// Do not start an embedded in-process Hub if none is running on `--hub-url`.
    #[arg(long, default_value_t = false)]
    no_embedded_hub: bool,

    /// Override the loopback Control API port (targets `http://127.0.0.1:<port>`).
    #[arg(long, conflicts_with = "hub_url")]
    port: Option<u16>,

    /// Optional Lua 5.4 scripts directory passed to the embedded Hub (auto-discovered if omitted).
    #[arg(long)]
    scripts_dir: Option<PathBuf>,

    /// Application data directory for `hub-config.json`, `scene.json`, paired devices, and TLS.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// `wss://` listener bind address for the embedded Hub (defaults to `0.0.0.0:4171`).
    #[arg(long)]
    wss_bind: Option<SocketAddr>,

    /// Show a native system tray icon when launching the embedded Hub (currently Windows Win32).
    #[arg(long, default_value_t = false)]
    tray: bool,
}

struct EmbeddedHubHandle {
    cancel: CancellationToken,
    done_rx: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl EmbeddedHubHandle {
    fn shutdown(mut self) {
        self.cancel.cancel();
        match self.done_rx.recv_timeout(EMBEDDED_HUB_SHUTDOWN_TIMEOUT) {
            Ok(()) => {
                if let Some(handle) = self.thread.take() {
                    let _ = handle.join();
                }
            }
            Err(_) => {
                eprintln!(
                    "warning: embedded hub did not finish shutdown within {}s; exiting",
                    EMBEDDED_HUB_SHUTDOWN_TIMEOUT.as_secs()
                );
            }
        }
    }
}

fn resolve_effective_hub_url(gui: &GuiArgs) -> Result<LoopbackHubUrl, String> {
    let raw = gui
        .port
        .map_or_else(|| gui.hub_url.clone(), |p| format!("http://127.0.0.1:{p}"));
    LoopbackHubUrl::parse(&raw).map_err(|err| err.to_string())
}

fn resolve_gui_token(gui: &GuiArgs, data_dir: &Path) -> Result<BearerToken, String> {
    if gui.token_file.is_some() || gui.token.is_some() {
        return BearerToken::resolve(gui.token.clone(), gui.token_file.as_deref())
            .map_err(|err| err.to_string());
    }
    let (_cfg_path, token) = ensure_default_hub_config(data_dir)?;
    BearerToken::from_raw((*token).clone()).map_err(|err| err.to_string())
}

fn spawn_embedded_hub(
    gui: &GuiArgs,
    port: u16,
    data_dir: PathBuf,
) -> Result<(EmbeddedHubHandle, EmbeddedHubReady), String> {
    init_tracing();

    let default_wss: SocketAddr = DEFAULT_EMBEDDED_WSS_BIND
        .parse()
        .map_err(|err| format!("invalid default wss bind address: {err}"))?;
    let hub_args = HubCliArgs {
        mode: RunMode::Standalone,
        bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        wss_bind: Some(gui.wss_bind.unwrap_or(default_wss)),
        data_dir: Some(data_dir),
        scripts_dir: gui.scripts_dir.clone(),
        tls_dir: None,
        standalone_preset: true,
        tray: gui.tray,
        ..HubCliArgs::default()
    };

    let cancel = CancellationToken::new();
    let thread_cancel = cancel.clone();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<EmbeddedHubReady, String>>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

    let thread = thread::Builder::new()
        .name("openplaten-embedded-hub".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ =
                        ready_tx.send(Err(format!("failed to create hub Tokio runtime: {err}")));
                    let _ = done_tx.send(());
                    return;
                }
            };

            let (oneshot_tx, oneshot_rx) = oneshot::channel::<EmbeddedHubReady>();
            let ready_bridge = ready_tx.clone();
            runtime.spawn(async move {
                if let Ok(ready) = oneshot_rx.await {
                    let _ = ready_bridge.send(Ok(ready));
                }
            });

            if let Err(err) = runtime.block_on(run_hub_with_shutdown(
                hub_args,
                thread_cancel,
                Some(oneshot_tx),
            )) {
                let _ = ready_tx.send(Err(err));
            }
            drop(runtime);
            let _ = done_tx.send(());
        })
        .map_err(|err| format!("failed to spawn embedded hub thread: {err}"))?;

    match ready_rx.recv_timeout(EMBEDDED_HUB_READY_TIMEOUT) {
        Ok(Ok(ready)) => Ok((
            EmbeddedHubHandle {
                cancel,
                done_rx,
                thread: Some(thread),
            },
            ready,
        )),
        Ok(Err(err)) => {
            cancel.cancel();
            let _ = thread.join();
            Err(format!("embedded hub failed to start: {err}"))
        }
        Err(_) => {
            cancel.cancel();
            Err(format!(
                "timed out waiting {}s for embedded hub to bind Control API",
                EMBEDDED_HUB_READY_TIMEOUT.as_secs()
            ))
        }
    }
}

fn run_hub_subcommand(hub_args: HubCliArgs) -> ExitCode {
    init_tracing();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to create Tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run_hub_with_shutdown(
        hub_args,
        CancellationToken::new(),
        None,
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli_subcommand(args: Vec<OsString>) -> ExitCode {
    let mut full_args = Vec::with_capacity(args.len() + 1);
    full_args.push(OsString::from("platen cli"));
    full_args.extend(args);
    openplaten_cli::run_from_args(full_args)
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Some(TopCommand::Hub(hub_args)) => return run_hub_subcommand(*hub_args),
        Some(TopCommand::Cli { args }) => return run_cli_subcommand(args),
        None => {}
    }

    let gui = cli.gui;
    let mut base_url = match resolve_effective_hub_url(&gui) {
        Ok(url) => url,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let data_dir = gui
        .data_dir
        .clone()
        .unwrap_or_else(HubStore::default_data_dir);

    let mut token = match resolve_gui_token(&gui, &data_dir) {
        Ok(tok) => tok,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let is_default_loopback = gui.port.is_some() || base_url.as_str() == DEFAULT_HUB_URL;
    let mut embedded_hub: Option<EmbeddedHubHandle> = None;

    if !gui.no_embedded_hub && is_default_loopback {
        let probe_client =
            HubClient::with_timeout(base_url.clone(), token.clone(), HUB_PROBE_TIMEOUT);
        if !probe_client.probe_reachable() {
            match spawn_embedded_hub(&gui, base_url.port(), data_dir) {
                Ok((handle, ready)) => {
                    match LoopbackHubUrl::parse(&format!("http://{}", ready.bind_addr)) {
                        Ok(url) => base_url = url,
                        Err(err) => {
                            handle.shutdown();
                            eprintln!("error: invalid embedded hub URL: {err}");
                            return ExitCode::FAILURE;
                        }
                    }
                    match BearerToken::from_raw((*ready.token).clone()) {
                        Ok(tok) => token = tok,
                        Err(err) => {
                            handle.shutdown();
                            eprintln!("error: invalid embedded hub token: {err}");
                            return ExitCode::FAILURE;
                        }
                    }
                    embedded_hub = Some(handle);
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    let client = HubClient::new(base_url, token);
    let asset_source = HubIconAssetSource::new(client.clone());
    let combined_assets = CombinedAssetSource::new(asset_source.clone());

    gpui_platform::application()
        .with_assets(combined_assets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            theme::apply_operate_dark_theme(cx);

            let bounds = Bounds::centered(
                None,
                size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
                cx,
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from("Platen")),
                    ..TitlebarOptions::default()
                }),
                ..WindowOptions::default()
            };

            let open_task = cx.open_window(options, move |window, cx| {
                let console = cx.new(|cx| ControlConsole::new(client, asset_source, window, cx));
                cx.new(|cx| Root::new(console, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(err) = open_task.await {
                    eprintln!("error: failed to open GPUI window: {err}");
                    cx.update(|app| app.quit());
                }
            })
            .detach();

            cx.activate(true);
        });

    if let Some(hub) = embedded_hub.take() {
        hub.shutdown();
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_default_gui_flags_and_subcommands() {
        // Default zero-arg launch
        let default_cli = Cli::try_parse_from(["platen"]).expect("parse default launch");
        assert!(default_cli.command.is_none());
        assert!(!default_cli.gui.no_embedded_hub);
        assert_eq!(default_cli.gui.hub_url, DEFAULT_HUB_URL);

        // Explicit --no-embedded-hub launch
        let external_cli = Cli::try_parse_from(["platen", "--no-embedded-hub", "--port", "4250"])
            .expect("parse --no-embedded-hub");
        assert!(external_cli.command.is_none());
        assert!(external_cli.gui.no_embedded_hub);
        assert_eq!(external_cli.gui.port, Some(4250));
        assert_eq!(
            resolve_effective_hub_url(&external_cli.gui)
                .expect("resolve url")
                .as_str(),
            "http://127.0.0.1:4250"
        );

        // Hub subcommand
        let hub_cli = Cli::try_parse_from([
            "platen",
            "hub",
            "--standalone-preset",
            "--tray",
            "--wss-bind",
            "0.0.0.0:4171",
        ])
        .expect("parse platen hub --tray");
        match hub_cli.command {
            Some(TopCommand::Hub(args)) => {
                assert!(args.standalone_preset);
                assert!(args.tray);
                assert_eq!(
                    args.wss_bind,
                    Some("0.0.0.0:4171".parse().expect("valid addr"))
                );
            }
            _ => panic!("expected TopCommand::Hub"),
        }

        // CLI subcommand forwarding flags and --help intact
        let cli_status =
            Cli::try_parse_from(["platen", "cli", "status"]).expect("parse platen cli status");
        match cli_status.command {
            Some(TopCommand::Cli { args }) => {
                assert_eq!(args, vec![OsString::from("status")]);
            }
            _ => panic!("expected TopCommand::Cli"),
        }

        let cli_json = Cli::try_parse_from(["platen", "cli", "--json", "scripts", "list"])
            .expect("parse platen cli --json scripts list");
        match cli_json.command {
            Some(TopCommand::Cli { args }) => {
                assert_eq!(
                    args,
                    vec![
                        OsString::from("--json"),
                        OsString::from("scripts"),
                        OsString::from("list")
                    ]
                );
            }
            _ => panic!("expected TopCommand::Cli"),
        }

        let cli_help =
            Cli::try_parse_from(["platen", "cli", "--help"]).expect("forward --help to cli");
        match cli_help.command {
            Some(TopCommand::Cli { args }) => {
                assert_eq!(args, vec![OsString::from("--help")]);
            }
            _ => panic!("expected TopCommand::Cli"),
        }
    }
}
