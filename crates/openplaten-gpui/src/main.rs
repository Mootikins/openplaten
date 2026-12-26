//! Standalone native Rust/GPUI Control Console for `OpenPlaten` (`docs/ARCHITECTURE.md` §1, §4.2, §7.3, §8.3).
//!
//! Runs strictly as an independent loopback API client executable — never embeds `openplaten-hub`
//! or holds raw OS serial handles.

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

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use gpui::{
    App, AppContext as _, Bounds, SharedString, TitlebarOptions, WindowBounds, WindowOptions, px,
    size,
};
use gpui_component::Root;

use crate::hub_client::{BearerToken, DEFAULT_HUB_URL, HubClient, LoopbackHubUrl};
use crate::icons::{CombinedAssetSource, HubIconAssetSource};
use crate::ui::ControlConsole;

/// Default native window dimensions (`1360x820` pro-desktop studio console).
const DEFAULT_WINDOW_WIDTH: f32 = 1360.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 820.0;

#[derive(Parser)]
#[command(
    name = "platen",
    version,
    about = "Platen — native GPUI desktop console & ESP32-S3 flasher (OpenPlaten)"
)]
struct Cli {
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let base_url = match LoopbackHubUrl::parse(&cli.hub_url) {
        Ok(url) => url,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let token = match BearerToken::resolve(cli.token, cli.token_file.as_deref()) {
        Ok(tok) => tok,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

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

    ExitCode::SUCCESS
}
