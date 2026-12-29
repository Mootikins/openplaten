//! Reusable `platen-cli` library for managing `OpenPlaten` Hub over its loopback Control API.

mod client;
mod docs;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory as _, FromArgMatches as _, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::client::{DEFAULT_HUB_URL, HubClient, encode_component, encode_rel_path};

/// Default Hub config file name inside the per-user data directory.
pub const HUB_CONFIG_FILE_NAME: &str = "hub-config.json";

/// Headless CLI for controlling `OpenPlaten` Hub from SSH, scripts, or terminals.
#[derive(Debug, Parser)]
#[command(name = "platen-cli", version, about)]
struct Cli {
    /// Loopback Hub Control API URL.
    #[arg(long, env = "PLATEN_HUB_URL", default_value = DEFAULT_HUB_URL, global = true)]
    hub_url: String,

    /// Control API bearer token (or set `PLATEN_HUB_API_TOKEN`).
    #[arg(long, env = "PLATEN_HUB_API_TOKEN", global = true)]
    token: Option<String>,

    /// Read Control API bearer token from a file.
    #[arg(long, global = true)]
    token_file: Option<PathBuf>,

    /// Emit raw JSON output for scripting / jq.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show hub health, connected devices, active target, and live telemetry.
    Status,

    /// Manage paired `OpenPlaten` devices and USB/Wi-Fi provisioning.
    Devices {
        #[command(subcommand)]
        action: DevicesCommand,
    },

    /// Manage named multi-display scene profiles.
    Profiles {
        #[command(subcommand)]
        action: ProfilesCommand,
    },

    /// List or switch active multi-computer OS agent targets.
    Targets {
        #[command(subcommand)]
        action: TargetsCommand,
    },

    /// Inspect, export, or apply the committed deck scene.
    Scene {
        #[command(subcommand)]
        action: SceneCommand,
    },

    /// Inspect, edit, delete, and hot-reload modular Lua scripts.
    Scripts {
        #[command(subcommand)]
        action: ScriptsCommand,
    },

    /// Inspect, test-evaluate, or delete reusable meta-widgets.
    Widgets {
        #[command(subcommand)]
        action: WidgetsCommand,
    },

    /// Search bundled Lucide icons.
    Icons {
        #[command(subcommand)]
        action: IconsCommand,
    },

    /// Broadcast a transient toast banner to connected decks.
    Toast {
        /// Message text to display on deck screens.
        message: String,
        /// Display duration in milliseconds (clamped to 250..=10000).
        #[arg(long, default_value_t = 2500)]
        ms: u32,
    },

    /// Print built-in offline `OpenPlaten` API, Lua, CLI, bindings, or actions docs.
    Docs {
        /// Topic: api, lua, cli, bindings, or actions.
        topic: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DisplayPowerModeArg {
    /// Dim after dim timeout, then sleep/blank backlight after blank timeout.
    Sleep,
    /// Dim after dim timeout and keep backlight dimly lit.
    DimOnly,
    /// Keep backlight continuously on at full brightness.
    AlwaysOn,
}

impl DisplayPowerModeArg {
    const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::DimOnly => "dim_only",
            Self::AlwaysOn => "always_on",
        }
    }
}

#[derive(Debug, Subcommand)]
enum ProfilesCommand {
    /// List all scene profiles (`default` and named profiles) with assigned devices.
    List,
    /// Create a new named scene profile cloned from an existing profile (default: `default`).
    Create {
        /// Profile slug (`[a-z0-9][a-z0-9_-]{0,47}`, cannot be `default`).
        id: String,
        /// Optional human-readable display name.
        #[arg(long)]
        name: Option<String>,
        /// Existing profile ID to clone from (defaults to `default`).
        #[arg(long)]
        clone_from: Option<String>,
    },
    /// Delete a named scene profile and reassign its devices back to `default`.
    Delete {
        /// Profile ID to delete (cannot be `default`).
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum DevicesCommand {
    /// List paired and connected devices.
    List,
    /// Assign a device to a named scene profile (use `default` for shared default).
    SetProfile {
        /// Device ID.
        device_id: String,
        /// Profile ID (`default` resets to shared default).
        profile: String,
    },
    /// Configure and push per-device display sleep / backlight policy.
    DisplayPower {
        /// Device ID.
        device_id: String,
        /// Sleep mode (`sleep`, `dim-only`, or `always-on`).
        #[arg(long, value_enum)]
        mode: Option<DisplayPowerModeArg>,
        /// Active brightness percentage (`10..=100`).
        #[arg(long)]
        brightness: Option<u8>,
        /// Idle dimmed brightness percentage (`1..=100`).
        #[arg(long)]
        dim_level: Option<u8>,
        /// Seconds before dimming (`5..=3600`).
        #[arg(long)]
        dim_timeout: Option<u32>,
        /// Seconds before blanking/sleeping (`10..=7200`).
        #[arg(long)]
        blank_timeout: Option<u32>,
    },
    /// Live-pair a device without restarting platen-hub.
    Pair {
        /// Device ID (e.g. platen-e8f60aa641e0).
        device_id: String,
        /// Friendly display name.
        #[arg(long)]
        name: Option<String>,
        /// Optional 64-char hex PSK (hub generates a random 256-bit key if omitted).
        #[arg(long)]
        psk_hex: Option<String>,
    },
    /// Force a transactional scene resync to a device.
    Resync {
        /// Device ID.
        device_id: String,
    },
    /// Temporarily release a USB serial port lease so a flasher can access it.
    ReleaseSerial {
        /// Device ID, COM port (e.g. COM9), or `all`.
        target: String,
        /// Lease duration in seconds.
        #[arg(long, default_value_t = 180)]
        ttl: u64,
    },
    /// Cancel a USB serial release lease immediately.
    ReclaimSerial {
        /// Device ID, COM port (e.g. COM9), or `all`.
        target: String,
    },
    /// Push Wi-Fi credentials and pinned WSS hub certificate over USB.
    ProvisionNet {
        /// Device ID.
        device_id: String,
        /// Wi-Fi SSID.
        #[arg(long)]
        ssid: String,
        /// Wi-Fi password.
        #[arg(long)]
        password: String,
        /// Optional `wss://` hub URL (defaults to hub pairing suggestion).
        #[arg(long)]
        wss_url: Option<String>,
        /// Optional PEM certificate file (defaults to hub pairing certificate).
        #[arg(long)]
        cert_pem: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum TargetsCommand {
    /// List local and remote OS agent targets.
    List,
    /// Switch the active target computer.
    Set {
        /// Target ID (e.g. local, impulse).
        target_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum SceneCommand {
    /// Print the committed `SceneDocument`.
    Get,
    /// Export the committed `SceneDocument` to a pretty-printed JSON file.
    Export {
        /// Destination file path.
        file: PathBuf,
    },
    /// Apply a `SceneDocument` JSON file (use `-` for stdin).
    Apply {
        /// Source JSON file path (or `-` for stdin).
        file: String,
    },
}

#[derive(Debug, Subcommand)]
enum ScriptsCommand {
    /// List scripts in `--scripts-dir` with loaded status and handler IDs.
    List,
    /// Print UTF-8 Lua source of a script (e.g. `components/pomodoro.lua`).
    Get {
        /// Relative script path.
        path: String,
    },
    /// Upload a Lua script from a local file (or `-` for stdin) and hot-reload.
    Put {
        /// Relative script path inside `--scripts-dir`.
        path: String,
        /// Local file path to upload (or `-` for stdin).
        file: String,
    },
    /// Delete a non-entrypoint script and reload dependents.
    Delete {
        /// Relative script path.
        path: String,
    },
    /// Reload all scripts from `--scripts-dir`.
    Reload,
}

#[derive(Debug, Subcommand)]
enum WidgetsCommand {
    /// List reusable meta-widget templates.
    List,
    /// Ephemerally evaluate a `deck:define_widget(...)` Lua file (or `-` for stdin).
    EvalLua {
        /// Local Lua file path (or `-` for stdin).
        file: String,
    },
    /// Delete a user template or reset an edited starter template.
    Delete {
        /// Template ID.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum IconsCommand {
    /// Search bundled Lucide icons by name/tag.
    Search {
        /// Search query string.
        query: String,
        /// Optional category filter.
        #[arg(long)]
        category: Option<String>,
        /// Maximum results to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

/// Resolve the per-user default `OpenPlaten` application data directory (matching `HubStore`).
#[must_use]
pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("APPDATA").filter(|v| !v.is_empty()))
        {
            return PathBuf::from(dir).join("openplaten");
        }
        PathBuf::from(".openplaten")
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("openplaten");
        }
        PathBuf::from(".openplaten")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("openplaten");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("openplaten");
        }
        PathBuf::from(".openplaten")
    }
}

/// Run the CLI from an explicit argument iterator (first element is the program name).
pub fn run_from_args<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let collected_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let mut cmd = Cli::command();
    if let Some(first) = collected_args.first().and_then(|s| s.to_str())
        && first == "platen cli"
    {
        cmd = cmd.bin_name("platen cli");
    }

    let matches = match cmd.try_get_matches_from(collected_args) {
        Ok(m) => m,
        Err(err) => {
            let code = if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
            let _ = err.print();
            return code;
        }
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(err) => {
            let _ = err.print();
            return ExitCode::FAILURE;
        }
    };

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    if let Command::Docs { topic } = &cli.command {
        let content = docs::resolve_topic(topic.as_deref())?;
        if cli.json {
            print_json(&json!({
                "topic": topic.as_deref().unwrap_or("index"),
                "content": content,
            }))?;
        } else {
            print!("{content}");
        }
        return Ok(());
    }

    let data_dir = default_data_dir();
    let token =
        load_token_with_default_dir(cli.token.as_deref(), cli.token_file.as_ref(), &data_dir)?;
    let hub = HubClient::new(&cli.hub_url, &token)?;

    match cli.command {
        Command::Status => cmd_status(&hub, cli.json),
        Command::Devices { action } => cmd_devices(&hub, action, cli.json),
        Command::Profiles { action } => cmd_profiles(&hub, action, cli.json),
        Command::Targets { action } => cmd_targets(&hub, action, cli.json),
        Command::Scene { action } => cmd_scene(&hub, action, cli.json),
        Command::Scripts { action } => cmd_scripts(&hub, action, cli.json),
        Command::Widgets { action } => cmd_widgets(&hub, action, cli.json),
        Command::Icons { action } => cmd_icons(&hub, action, cli.json),
        Command::Toast { message, ms } => cmd_toast(&hub, &message, ms, cli.json),
        Command::Docs { .. } => unreachable!(),
    }
}

/// Read `api_token` from `<data_dir>/hub-config.json` when present and non-empty.
#[must_use]
pub fn load_token_from_hub_config(data_dir: &Path) -> Option<Zeroizing<String>> {
    let config_path = data_dir.join(HUB_CONFIG_FILE_NAME);
    let raw = Zeroizing::new(fs::read_to_string(config_path).ok()?);
    let trimmed = raw.strip_prefix('\u{FEFF}').unwrap_or(raw.as_str());
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let tok = parsed.get("api_token")?.as_str()?.trim();
    (!tok.is_empty()).then(|| Zeroizing::new(tok.to_owned()))
}

/// Resolve the bearer token from `--token`/`PLATEN_HUB_API_TOKEN`, `--token-file`, or
/// `<data_dir>/hub-config.json`.
pub fn load_token_with_default_dir(
    flag: Option<&str>,
    file: Option<&PathBuf>,
    data_dir: &Path,
) -> Result<Zeroizing<String>, String> {
    if let Some(raw) = flag {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(Zeroizing::new(trimmed.to_string()));
        }
    }
    if let Some(path) = file {
        let content =
            Zeroizing::new(fs::read_to_string(path).map_err(|err| {
                format!("failed to read --token-file '{}': {err}", path.display())
            })?);
        let trimmed = content
            .strip_prefix('\u{FEFF}')
            .unwrap_or(content.as_str())
            .trim();
        if trimmed.is_empty() {
            return Err(format!("token file '{}' is empty", path.display()));
        }
        return Ok(Zeroizing::new(trimmed.to_string()));
    }
    if let Some(tok) = load_token_from_hub_config(data_dir) {
        return Ok(tok);
    }
    Err(format!(
        "missing API token: pass --token, --token-file, set PLATEN_HUB_API_TOKEN, or run `platen` once to create '{}'",
        data_dir.join(HUB_CONFIG_FILE_NAME).display()
    ))
}

fn read_text_source(source: &str) -> Result<String, String> {
    if source == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| format!("failed to read stdin: {err}"))?;
        Ok(buf)
    } else {
        fs::read_to_string(source).map_err(|err| format!("failed to read '{source}': {err}"))
    }
}

fn extract_list<'a>(resp: &'a Value, key: &str) -> &'a [Value] {
    resp.get(key)
        .and_then(Value::as_array)
        .or_else(|| resp.as_array())
        .map_or(&[], Vec::as_slice)
}

fn print_json(value: &Value) -> Result<(), String> {
    let pretty =
        serde_json::to_string_pretty(value).map_err(|err| format!("format json failed: {err}"))?;
    println!("{pretty}");
    Ok(())
}

fn cmd_status(hub: &HubClient, as_json: bool) -> Result<(), String> {
    let health = hub.get_json("/api/v1/health")?;
    let devices = hub.get_json("/api/v1/devices")?;
    let targets = hub.get_json("/api/v1/targets")?;
    let live = hub.get_json("/api/v1/live-state")?;

    if as_json {
        return print_json(&json!({
            "health": health,
            "devices": devices,
            "targets": targets,
            "live_state": live,
        }));
    }

    let hub_id = health
        .get("hub_id")
        .and_then(Value::as_str)
        .unwrap_or("openplaten-hub");
    let status = health.get("status").and_then(Value::as_str).unwrap_or("ok");
    let rev = health
        .get("scene_revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    println!("OpenPlaten Hub '{hub_id}' [{status}] (scene rev {rev})");

    let active_target = live
        .get("active_target")
        .and_then(Value::as_str)
        .unwrap_or("local");
    let target_count = targets
        .get("targets")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    println!("Active Target: {active_target} ({target_count} configured)");

    let device_list = devices
        .get("devices")
        .and_then(Value::as_array)
        .or_else(|| devices.as_array());
    if let Some(list) = device_list {
        let online = list
            .iter()
            .filter(|d| {
                d.get("connected").and_then(Value::as_bool).unwrap_or(false)
                    || d.get("transport").and_then(Value::as_str).is_some()
            })
            .count();
        println!("Devices: {online}/{} connected", list.len());
        for dev in list {
            let id = dev.get("device_id").and_then(Value::as_str).unwrap_or("?");
            let name = dev.get("name").and_then(Value::as_str).unwrap_or(id);
            let transport = dev
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("offline");
            let battery = dev
                .get("latest_telemetry")
                .and_then(|t| t.get("power"))
                .and_then(|p| p.get("state_of_charge"))
                .and_then(Value::as_u64)
                .map_or_else(String::new, |pct| format!(" | battery {pct}%"));
            let port = dev
                .get("port_name")
                .and_then(Value::as_str)
                .map_or_else(String::new, |p| format!(" on {p}"));
            println!("  - {id} ({name}) [{transport}{port}{battery}]");
        }
    }

    if let Some(cpu) = live.get("cpu_pct").and_then(Value::as_f64) {
        let ram = live.get("ram_pct").and_then(Value::as_f64).unwrap_or(0.0);
        let vol = live
            .get("volume_pct")
            .and_then(Value::as_u64)
            .or_else(|| {
                live.get("volume_level")
                    .and_then(Value::as_u64)
                    .map(|v| v / 10)
            })
            .unwrap_or(0);
        println!("Live Telemetry: CPU {cpu:.0}% | RAM {ram:.0}% | Volume {vol}%");
    }

    if let Some(handlers) = live.get("lua_handlers").and_then(Value::as_object)
        && !handlers.is_empty()
    {
        println!("Active Lua Handlers ({}):", handlers.len());
        for (widget_id, scripts) in handlers {
            let src = scripts.as_array().map_or_else(
                || scripts.as_str().unwrap_or("?").to_string(),
                |arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            );
            println!("  - {widget_id} -> {src}");
        }
    }

    Ok(())
}

fn cmd_devices(hub: &HubClient, action: DevicesCommand, as_json: bool) -> Result<(), String> {
    match action {
        DevicesCommand::List => cmd_devices_list(hub, as_json),
        DevicesCommand::SetProfile { device_id, profile } => {
            cmd_device_set_profile(hub, &device_id, &profile, as_json)
        }
        DevicesCommand::DisplayPower {
            device_id,
            mode,
            brightness,
            dim_level,
            dim_timeout,
            blank_timeout,
        } => cmd_device_display_power(
            hub,
            &device_id,
            mode,
            brightness,
            dim_level,
            dim_timeout,
            blank_timeout,
            as_json,
        ),
        DevicesCommand::Pair {
            device_id,
            name,
            psk_hex,
        } => cmd_device_pair(hub, &device_id, name, psk_hex, as_json),
        DevicesCommand::Resync { device_id } => {
            let path = format!(
                "/api/v1/devices/{}/scene/resync",
                encode_component(&device_id)
            );
            let resp = hub.post_json(&path, &json!({}))?;
            if as_json {
                return print_json(&resp);
            }
            println!("Triggered scene resync for '{device_id}'.");
            Ok(())
        }
        DevicesCommand::ReleaseSerial { target, ttl } => {
            let path = format!(
                "/api/v1/devices/{}/release-serial",
                encode_component(&target)
            );
            let resp = hub.post_json(&path, &json!({ "ttl_secs": ttl }))?;
            if as_json {
                return print_json(&resp);
            }
            println!("Released serial lease for '{target}' for {ttl}s.");
            Ok(())
        }
        DevicesCommand::ReclaimSerial { target } => {
            let path = format!(
                "/api/v1/devices/{}/reclaim-serial",
                encode_component(&target)
            );
            let resp = hub.post_json(&path, &json!({}))?;
            if as_json {
                return print_json(&resp);
            }
            println!("Reclaimed serial port for '{target}'.");
            Ok(())
        }
        DevicesCommand::ProvisionNet {
            device_id,
            ssid,
            password,
            wss_url,
            cert_pem,
        } => cmd_device_provision_net(
            hub,
            &device_id,
            &ssid,
            &password,
            wss_url,
            cert_pem.as_deref(),
            as_json,
        ),
    }
}

fn cmd_devices_list(hub: &HubClient, as_json: bool) -> Result<(), String> {
    let resp = hub.get_json("/api/v1/devices")?;
    if as_json {
        return print_json(&resp);
    }
    let list = extract_list(&resp, "devices");
    if list.is_empty() {
        println!("No paired devices.");
        return Ok(());
    }
    for dev in list {
        let id = dev.get("device_id").and_then(Value::as_str).unwrap_or("?");
        let name = dev.get("name").and_then(Value::as_str).unwrap_or("-");
        let transport = dev
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or("offline");
        let port = dev
            .get("port_name")
            .or_else(|| dev.get("serial_port"))
            .and_then(Value::as_str)
            .map_or_else(String::new, |p| format!(" ({p})"));
        let fw = dev
            .get("fw_version")
            .or_else(|| dev.get("firmware_version"))
            .and_then(Value::as_str)
            .map_or_else(String::new, |v| format!(" fw={v}"));
        let profile = dev
            .get("scene_profile")
            .and_then(Value::as_str)
            .map_or_else(String::new, |p| format!(" profile={p}"));
        let power_mode = dev
            .get("display_power")
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            .map_or_else(String::new, |m| format!(" power={m}"));
        println!("{id:<22} {name:<18} {transport}{port}{fw}{profile}{power_mode}");
    }
    Ok(())
}

fn cmd_device_set_profile(
    hub: &HubClient,
    device_id: &str,
    profile: &str,
    as_json: bool,
) -> Result<(), String> {
    let path = format!("/api/v1/devices/{}/profile", encode_component(device_id));
    let body = if profile == "default" {
        json!({ "profile": Value::Null })
    } else {
        json!({ "profile": profile })
    };
    let resp = hub.put_json(&path, &body)?;
    if as_json {
        return print_json(&resp);
    }
    let assigned = resp
        .get("scene_profile")
        .and_then(Value::as_str)
        .unwrap_or(profile);
    println!("Assigned device '{device_id}' to profile '{assigned}'.");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_device_display_power(
    hub: &HubClient,
    device_id: &str,
    mode: Option<DisplayPowerModeArg>,
    brightness: Option<u8>,
    dim_level: Option<u8>,
    dim_timeout: Option<u32>,
    blank_timeout: Option<u32>,
    as_json: bool,
) -> Result<(), String> {
    let mut merged = json!({
        "mode": "sleep",
        "brightness_pct": 100,
        "idle_dim_pct": 25,
        "dim_timeout_s": 30,
        "blank_timeout_s": 60,
    });
    if let Ok(devices_resp) = hub.get_json("/api/v1/devices")
        && let Some(existing) = extract_list(&devices_resp, "devices")
            .iter()
            .find(|d| d.get("device_id").and_then(Value::as_str) == Some(device_id))
            .and_then(|d| d.get("display_power"))
            .and_then(Value::as_object)
        && let Some(obj) = merged.as_object_mut()
    {
        for (k, v) in existing {
            obj.insert(k.clone(), v.clone());
        }
    }
    if let Some(obj) = merged.as_object_mut() {
        if let Some(m) = mode {
            obj.insert("mode".to_string(), json!(m.as_wire_str()));
        }
        if let Some(b) = brightness {
            obj.insert("brightness_pct".to_string(), json!(b));
        }
        if let Some(dl) = dim_level {
            obj.insert("idle_dim_pct".to_string(), json!(dl));
        }
        if let Some(dt) = dim_timeout {
            obj.insert("dim_timeout_s".to_string(), json!(dt));
        }
        if let Some(bt) = blank_timeout {
            obj.insert("blank_timeout_s".to_string(), json!(bt));
        }
    }
    let path = format!(
        "/api/v1/devices/{}/display-power",
        encode_component(device_id)
    );
    let resp = hub.put_json(&path, &merged)?;
    if as_json {
        return print_json(&resp);
    }
    let pushed = resp.get("pushed").and_then(Value::as_bool).unwrap_or(false);
    let dp = resp.get("display_power").unwrap_or(&merged);
    let mode_s = dp.get("mode").and_then(Value::as_str).unwrap_or("sleep");
    let bri = dp
        .get("brightness_pct")
        .and_then(Value::as_u64)
        .unwrap_or(100);
    let dim = dp.get("idle_dim_pct").and_then(Value::as_u64).unwrap_or(25);
    let dt = dp
        .get("dim_timeout_s")
        .and_then(Value::as_u64)
        .unwrap_or(30);
    let bt = dp
        .get("blank_timeout_s")
        .and_then(Value::as_u64)
        .unwrap_or(60);
    println!(
        "Updated display power for '{device_id}': mode={mode_s} brightness={bri}% dim={dim}% dim_timeout={dt}s blank_timeout={bt}s (pushed={pushed})."
    );
    Ok(())
}

fn cmd_device_pair(
    hub: &HubClient,
    device_id: &str,
    name: Option<String>,
    psk_hex: Option<String>,
    as_json: bool,
) -> Result<(), String> {
    let mut body = json!({ "device_id": device_id });
    if let Some(obj) = body.as_object_mut() {
        if let Some(n) = name {
            obj.insert("name".to_string(), json!(n));
        }
        if let Some(psk) = psk_hex {
            obj.insert("psk_hex".to_string(), json!(psk));
        }
    }
    let resp = hub.post_json("/api/v1/devices/pair", &body)?;
    if as_json {
        return print_json(&resp);
    }
    let id = resp
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or(device_id);
    let already = resp
        .get("already_paired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let psk = resp.get("psk_hex").and_then(Value::as_str).unwrap_or("");
    println!(
        "{} device '{id}' (psk_hex: {psk})",
        if already { "Already paired" } else { "Paired" }
    );
    Ok(())
}

fn cmd_device_provision_net(
    hub: &HubClient,
    device_id: &str,
    ssid: &str,
    password: &str,
    wss_url: Option<String>,
    cert_pem: Option<&Path>,
    as_json: bool,
) -> Result<(), String> {
    let pairing = if wss_url.is_none() || cert_pem.is_none() {
        Some(hub.get_json("/api/v1/hub/pairing")?)
    } else {
        None
    };
    let resolved_url = match wss_url {
        Some(u) => u,
        None => pairing
            .as_ref()
            .and_then(|p| p.get("suggested_urls"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                "could not determine suggested WSS URL from /api/v1/hub/pairing; pass --wss-url"
                    .to_string()
            })?,
    };
    let resolved_pem = match cert_pem {
        Some(path) => fs::read_to_string(path)
            .map_err(|err| format!("failed to read --cert-pem '{}': {err}", path.display()))?,
        None => pairing
            .as_ref()
            .and_then(|p| p.get("cert_pem"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                "could not fetch cert_pem from /api/v1/hub/pairing; pass --cert-pem".to_string()
            })?,
    };

    let path = format!(
        "/api/v1/devices/{}/provision-net",
        encode_component(device_id)
    );
    let resp = hub.post_json(
        &path,
        &json!({
            "ssid": ssid,
            "password": password,
            "hub_wss_url": resolved_url,
            "hub_cert_pem": resolved_pem,
        }),
    )?;
    if as_json {
        return print_json(&resp);
    }
    println!("Provisioned Wi-Fi '{ssid}' and WSS '{resolved_url}' to '{device_id}'.");
    Ok(())
}

fn cmd_profiles(hub: &HubClient, action: ProfilesCommand, as_json: bool) -> Result<(), String> {
    match action {
        ProfilesCommand::List => {
            let resp = hub.get_json("/api/v1/profiles")?;
            if as_json {
                return print_json(&resp);
            }
            let list = extract_list(&resp, "profiles");
            if list.is_empty() {
                println!("No profiles found.");
                return Ok(());
            }
            for item in list {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("?");
                let name = item.get("name").and_then(Value::as_str).unwrap_or(id);
                let rev = item.get("revision").and_then(Value::as_u64).unwrap_or(0);
                let w = item.get("screen_w").and_then(Value::as_u64).unwrap_or(0);
                let h = item.get("screen_h").and_then(Value::as_u64).unwrap_or(0);
                let is_def = item
                    .get("is_default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let marker = if is_def { "*" } else { " " };
                let devs = item
                    .get("assigned_devices")
                    .and_then(Value::as_array)
                    .map_or_else(String::new, |arr| {
                        let names: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                        if names.is_empty() {
                            String::new()
                        } else {
                            format!(" devices={}", names.join(","))
                        }
                    });
                println!("{marker} {id:<20} {name:<24} {w}x{h} rev={rev}{devs}");
            }
            Ok(())
        }
        ProfilesCommand::Create {
            id,
            name,
            clone_from,
        } => {
            let mut body = json!({ "id": id });
            if let Some(obj) = body.as_object_mut() {
                if let Some(n) = name {
                    obj.insert("name".to_string(), json!(n));
                }
                if let Some(src) = clone_from {
                    obj.insert("clone_from".to_string(), json!(src));
                }
            }
            let resp = hub.post_json("/api/v1/profiles", &body)?;
            if as_json {
                return print_json(&resp);
            }
            let created_id = resp.get("id").and_then(Value::as_str).unwrap_or(&id);
            let created_name = resp
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(created_id);
            println!("Created profile '{created_id}' ({created_name}).");
            Ok(())
        }
        ProfilesCommand::Delete { id } => {
            let path = format!("/api/v1/profiles/{}", encode_component(&id));
            let resp = hub.delete_json(&path)?;
            if as_json {
                return print_json(&resp);
            }
            let reassigned = resp
                .get("reassigned_devices")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            println!("Deleted profile '{id}' (reassigned {reassigned} device(s) to 'default').");
            Ok(())
        }
    }
}

fn cmd_targets(hub: &HubClient, action: TargetsCommand, as_json: bool) -> Result<(), String> {
    match action {
        TargetsCommand::List => {
            let resp = hub.get_json("/api/v1/targets")?;
            if as_json {
                return print_json(&resp);
            }
            let list = extract_list(&resp, "targets");
            for target in list {
                let id = target
                    .get("target_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let online = target
                    .get("online")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let active = target
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let marker = if active { "*" } else { " " };
                let state = if online { "online" } else { "offline" };
                println!("{marker} {id:<18} [{state}]");
            }
            Ok(())
        }
        TargetsCommand::Set { target_id } => {
            let resp =
                hub.post_json("/api/v1/targets/active", &json!({ "target_id": target_id }))?;
            if as_json {
                return print_json(&resp);
            }
            println!("Active target set to '{target_id}'.");
            Ok(())
        }
    }
}

fn cmd_scene(hub: &HubClient, action: SceneCommand, as_json: bool) -> Result<(), String> {
    match action {
        SceneCommand::Get => {
            let resp = hub.get_json("/api/v1/scene")?;
            print_json(&resp)
        }
        SceneCommand::Export { file } => {
            let resp = hub.get_json("/api/v1/scene")?;
            let pretty = serde_json::to_string_pretty(&resp)
                .map_err(|err| format!("format scene failed: {err}"))?;
            fs::write(&file, format!("{pretty}\n"))
                .map_err(|err| format!("failed to write '{}': {err}", file.display()))?;
            if as_json {
                return print_json(
                    &json!({ "ok": true, "exported_to": file.display().to_string() }),
                );
            }
            println!("Exported scene to '{}'.", file.display());
            Ok(())
        }
        SceneCommand::Apply { file } => {
            let raw = read_text_source(&file)?;
            let doc: Value = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid scene JSON in '{file}': {err}"))?;
            let resp = hub.put_json("/api/v1/scene", &doc)?;
            if as_json {
                return print_json(&resp);
            }
            let rev = resp.get("revision").and_then(Value::as_u64).unwrap_or(0);
            println!("Applied scene '{file}' (revision {rev}).");
            Ok(())
        }
    }
}

fn cmd_scripts(hub: &HubClient, action: ScriptsCommand, as_json: bool) -> Result<(), String> {
    match action {
        ScriptsCommand::List => {
            let resp = hub.get_json("/api/v1/scripts")?;
            if as_json {
                return print_json(&resp);
            }
            let list = extract_list(&resp, "scripts");
            if list.is_empty() {
                println!("No scripts found.");
                return Ok(());
            }
            for item in list {
                let path = item.get("path").and_then(Value::as_str).unwrap_or("?");
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("-");
                let loaded = item.get("loaded").and_then(Value::as_bool).unwrap_or(false);
                let handlers = item
                    .get("handlers")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let timers = item.get("timers").and_then(Value::as_u64).unwrap_or(0);
                let err = item
                    .get("error")
                    .or_else(|| item.get("last_error"))
                    .and_then(Value::as_str)
                    .map_or_else(String::new, |e| format!(" ERROR: {e}"));
                let status = if loaded { "loaded" } else { "idle" };
                println!(
                    "{path:<30} {kind:<10} [{status}] handlers={handlers} timers={timers}{err}"
                );
            }
            Ok(())
        }
        ScriptsCommand::Get { path } => {
            let encoded = encode_rel_path(&path)?;
            let resp = hub.get_json(&format!("/api/v1/scripts/{encoded}"))?;
            if as_json {
                return print_json(&resp);
            }
            if let Some(content) = resp.get("content").and_then(Value::as_str) {
                print!("{content}");
                if !content.ends_with('\n') {
                    println!();
                }
            } else {
                print_json(&resp)?;
            }
            Ok(())
        }
        ScriptsCommand::Put { path, file } => {
            let encoded = encode_rel_path(&path)?;
            let content = read_text_source(&file)?;
            let resp = hub.put_json(
                &format!("/api/v1/scripts/{encoded}"),
                &json!({ "content": content }),
            )?;
            if as_json {
                return print_json(&resp);
            }
            println!("Saved and hot-reloaded '{path}'.");
            Ok(())
        }
        ScriptsCommand::Delete { path } => {
            let encoded = encode_rel_path(&path)?;
            let resp = hub.delete_json(&format!("/api/v1/scripts/{encoded}"))?;
            if as_json {
                return print_json(&resp);
            }
            println!("Deleted '{path}' and reloaded scripts.");
            Ok(())
        }
        ScriptsCommand::Reload => {
            let resp = hub.post_json("/api/v1/scripts/reload", &json!({}))?;
            if as_json {
                return print_json(&resp);
            }
            println!("Reloaded all Lua scripts.");
            Ok(())
        }
    }
}

fn cmd_widgets(hub: &HubClient, action: WidgetsCommand, as_json: bool) -> Result<(), String> {
    match action {
        WidgetsCommand::List => {
            let resp = hub.get_json("/api/v1/meta-widgets")?;
            if as_json {
                return print_json(&resp);
            }
            let list = extract_list(&resp, "templates");
            for item in list {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("?");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("-");
                let source = item.get("source").and_then(Value::as_str).unwrap_or("-");
                let cols = item.get("col_span").and_then(Value::as_u64).unwrap_or(1);
                let rows = item.get("row_span").and_then(Value::as_u64).unwrap_or(1);
                println!("{id:<24} {name:<24} {cols}x{rows}  [{source}]");
            }
            Ok(())
        }
        WidgetsCommand::EvalLua { file } => {
            let code = read_text_source(&file)?;
            let resp = hub.post_json("/api/v1/meta-widgets/eval-lua", &json!({ "lua": code }))?;
            print_json(&resp)
        }
        WidgetsCommand::Delete { id } => {
            let path = format!("/api/v1/meta-widgets/{}", encode_component(&id));
            let resp = hub.delete_json(&path)?;
            if as_json {
                return print_json(&resp);
            }
            println!("Deleted/reset widget template '{id}'.");
            Ok(())
        }
    }
}

fn cmd_icons(hub: &HubClient, action: IconsCommand, as_json: bool) -> Result<(), String> {
    match action {
        IconsCommand::Search {
            query,
            category,
            limit,
        } => {
            let mut path = format!("/api/v1/icons?q={}&limit={limit}", encode_component(&query));
            if let Some(cat) = category {
                let _ = write!(path, "&category={}", encode_component(&cat));
            }
            let resp = hub.get_json(&path)?;
            if as_json {
                return print_json(&resp);
            }
            let list = extract_list(&resp, "icons");
            if list.is_empty() {
                println!("No icons matched '{query}'.");
                return Ok(());
            }
            for icon in list {
                if let Some(name) = icon.as_str() {
                    println!("{name}");
                } else if let Some(name) = icon.get("name").and_then(Value::as_str) {
                    let cat = icon.get("category").and_then(Value::as_str).unwrap_or("");
                    if cat.is_empty() {
                        println!("{name}");
                    } else {
                        println!("{name:<28} [{cat}]");
                    }
                }
            }
            Ok(())
        }
    }
}

fn cmd_toast(hub: &HubClient, message: &str, ms: u32, as_json: bool) -> Result<(), String> {
    let clamped = ms.clamp(250, 10_000);
    let resp = hub.post_json(
        "/api/v1/toast",
        &json!({ "message": message, "duration_ms": clamped }),
    )?;
    if as_json {
        return print_json(&resp);
    }
    println!("Sent toast ({clamped} ms): {message}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn cli_parses_representative_commands() {
        let cli = Cli::try_parse_from(["platen-cli", "docs", "lua"]).unwrap();
        assert!(matches!(cli.command, Command::Docs { topic: Some(ref t) } if t == "lua"));

        let cli = Cli::try_parse_from([
            "platen-cli",
            "--json",
            "scripts",
            "put",
            "components/pomodoro.lua",
            "local.lua",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Command::Scripts {
                action: ScriptsCommand::Put { .. }
            }
        ));

        let cli =
            Cli::try_parse_from(["platen-cli", "toast", "Build passed", "--ms", "3000"]).unwrap();
        assert!(matches!(cli.command, Command::Toast { ms: 3000, .. }));
    }

    #[test]
    fn cli_parses_profiles_and_device_power_commands() {
        let cli = Cli::try_parse_from(["platen-cli", "profiles", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Profiles {
                action: ProfilesCommand::List
            }
        ));

        let cli = Cli::try_parse_from([
            "platen-cli",
            "profiles",
            "create",
            "7b-studio",
            "--name",
            "7B Studio",
            "--clone-from",
            "default",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Profiles {
                action: ProfilesCommand::Create {
                    ref id,
                    name: Some(ref n),
                    clone_from: Some(ref src),
                }
            } if id == "7b-studio" && n == "7B Studio" && src == "default"
        ));

        let cli = Cli::try_parse_from(["platen-cli", "profiles", "delete", "7b-studio"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Profiles {
                action: ProfilesCommand::Delete { ref id }
            } if id == "7b-studio"
        ));

        let cli = Cli::try_parse_from([
            "platen-cli",
            "devices",
            "set-profile",
            "deck-a",
            "7b-studio",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Devices {
                action: DevicesCommand::SetProfile {
                    ref device_id,
                    ref profile,
                }
            } if device_id == "deck-a" && profile == "7b-studio"
        ));

        let cli = Cli::try_parse_from([
            "platen-cli",
            "devices",
            "display-power",
            "deck-a",
            "--mode",
            "dim-only",
            "--brightness",
            "85",
            "--dim-level",
            "20",
            "--dim-timeout",
            "45",
            "--blank-timeout",
            "120",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Devices {
                action: DevicesCommand::DisplayPower {
                    ref device_id,
                    mode: Some(DisplayPowerModeArg::DimOnly),
                    brightness: Some(85),
                    dim_level: Some(20),
                    dim_timeout: Some(45),
                    blank_timeout: Some(120),
                }
            } if device_id == "deck-a"
        ));
        assert_eq!(DisplayPowerModeArg::DimOnly.as_wire_str(), "dim_only");
        assert_eq!(DisplayPowerModeArg::AlwaysOn.as_wire_str(), "always_on");
        assert_eq!(DisplayPowerModeArg::Sleep.as_wire_str(), "sleep");
    }

    #[test]
    fn run_from_args_succeeds_for_offline_docs() {
        assert_eq!(
            run_from_args(["platen cli", "docs", "lua"]),
            ExitCode::SUCCESS
        );
        assert_eq!(run_from_args(["platen-cli", "--help"]), ExitCode::SUCCESS);
    }

    #[test]
    fn load_token_falls_back_to_hub_config_json() {
        let dir = std::env::temp_dir().join(format!(
            "openplaten-cli-token-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let cfg_path = dir.join(HUB_CONFIG_FILE_NAME);
        fs::write(
            &cfg_path,
            "\u{FEFF}{\"api_token\":\"0123456789abcdef0123456789abcdef\"}\n",
        )
        .expect("write hub-config.json");

        let from_cfg =
            load_token_with_default_dir(None, None, &dir).expect("fallback to hub-config.json");
        assert_eq!(from_cfg.as_str(), "0123456789abcdef0123456789abcdef");

        let from_flag = load_token_with_default_dir(Some("override-token-value"), None, &dir)
            .expect("explicit flag takes precedence");
        assert_eq!(from_flag.as_str(), "override-token-value");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hub_client_roundtrip_over_mock_loopback_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut req_bytes = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                req_bytes.extend_from_slice(&chunk[..n]);
                if let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&req_bytes[..pos]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if req_bytes.len() >= pos + 4 + content_len {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&req_bytes).to_string();
            let req_lower = req.to_ascii_lowercase();
            assert!(req.contains("POST /api/v1/toast HTTP/1.1"));
            assert!(req_lower.contains("authorization: bearer test-secret-token"));
            assert!(req_lower.contains("content-type: application/json"));
            assert!(req.contains("\"message\":\"hi\""));

            let body = r#"{"ok":true,"sent":1}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let client = HubClient::new(
            &format!("http://{addr}"),
            &Zeroizing::new("test-secret-token".to_string()),
        )
        .unwrap();
        let resp = client
            .post_json(
                "/api/v1/toast",
                &json!({ "message": "hi", "duration_ms": 1000 }),
            )
            .unwrap();
        assert_eq!(resp["ok"], true);
        server.join().unwrap();
    }
}
