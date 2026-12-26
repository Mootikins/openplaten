//! Cross-platform OS lifecycle integration facade for `openplaten-hub`.
//!
//! Dispatches cleanly by target OS:
//! - **Windows (`#[cfg(windows)]`):** Registry `HKCU\...\Run` auto-start and native Win32
//!   `Shell_NotifyIconW` system tray (implemented in [`crate::windows_integration`]).
//! - **Linux (`#[cfg(target_os = "linux")]`):** XDG autostart desktop entry
//!   (`~/.config/autostart/openplaten-hub.desktop`) scaffolding (+ pure `systemd --user` unit
//!   generator helper).
//! - **macOS (`#[cfg(target_os = "macos")]`):** `launchd` user `LaunchAgent` plist
//!   (`~/Library/LaunchAgents/io.openplaten.hub.plist`) with best-effort `launchctl`
//!   `bootout`/`bootstrap`, and native `AppKit` `NSStatusItem` menu bar icon (implemented in
//!   [`crate::macos_integration`]).
//!
//! All file/command formatters are pure cross-platform functions unit-tested on every OS.

use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::session::HubState;
use crate::windows_integration::{self, TrayHandle};

/// Linux XDG autostart desktop file name.
pub const LINUX_AUTOSTART_DESKTOP_NAME: &str = "openplaten-hub.desktop";

/// macOS `launchd` agent label and plist filename.
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "io.openplaten.hub";

/// macOS `LaunchAgent` plist filename.
pub const MACOS_LAUNCH_AGENT_PLIST: &str = "io.openplaten.hub.plist";

/// Human-readable name of the active OS autostart mechanism.
#[must_use]
pub const fn autostart_mechanism() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "windows_registry_run"
    }
    #[cfg(target_os = "linux")]
    {
        "linux_xdg_autostart"
    }
    #[cfg(target_os = "macos")]
    {
        "macos_launch_agent"
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        "unsupported"
    }
}

/// Whether this platform implements login auto-start management.
#[must_use]
pub const fn autostart_supported() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    ))
}

/// Whether this platform currently implements a native system tray / menu bar UI.
#[must_use]
pub const fn tray_supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "macos"))
}

/// Canonical OS identifier string reported by `GET /api/v1/system/platform`.
#[must_use]
pub const fn current_os_name() -> &'static str {
    std::env::consts::OS
}

fn validate_clean_str(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty() || val.contains('\0') || val.chars().any(char::is_control) {
        return Err(format!("{label} is empty or contains invalid characters"));
    }
    Ok(())
}

fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn quote_desktop_exec_token(token: &str) -> Result<String, String> {
    validate_clean_str(token, "desktop entry token")?;
    let needs_quote = token.chars().any(|c| {
        matches!(
            c,
            ' ' | '\t'
                | '"'
                | '\''
                | '\\'
                | '>'
                | '<'
                | '~'
                | '|'
                | '&'
                | ';'
                | '$'
                | '*'
                | '?'
                | '#'
                | '('
                | ')'
                | '`'
        )
    });
    if !needs_quote {
        return Ok(token.replace('%', "%%"));
    }
    let mut out = String::with_capacity(token.len() + 2);
    out.push('"');
    for ch in token.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

/// Formats a Freedesktop XDG `.desktop` autostart entry for Linux (`~/.config/autostart/`).
pub fn format_xdg_desktop_entry(exe_path: &Path, args: &[&str]) -> Result<String, String> {
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;
    let mut exec_parts = Vec::with_capacity(1 + args.len());
    exec_parts.push(quote_desktop_exec_token(exe_str)?);
    for arg in args {
        exec_parts.push(quote_desktop_exec_token(arg)?);
    }
    let exec_line = exec_parts.join(" ");
    Ok(format!(
        "[Desktop Entry]\n\
Type=Application\n\
Version=1.0\n\
Name=OpenPlaten Hub\n\
Comment=OpenPlaten Hub daemon and local OS agent\n\
Exec={exec_line}\n\
Terminal=false\n\
Categories=Utility;\n\
X-GNOME-Autostart-enabled=true\n"
    ))
}

/// Formats a `systemd --user` unit file for Linux (`~/.config/systemd/user/`).
pub fn format_systemd_user_unit(exe_path: &Path, args: &[&str]) -> Result<String, String> {
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;
    let mut exec_parts = Vec::with_capacity(1 + args.len());
    exec_parts.push(quote_desktop_exec_token(exe_str)?);
    for arg in args {
        exec_parts.push(quote_desktop_exec_token(arg)?);
    }
    let exec_line = exec_parts.join(" ");
    Ok(format!(
        "[Unit]\n\
Description=OpenPlaten Hub Daemon\n\
After=graphical-session.target network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec_line}\n\
Restart=on-failure\n\
RestartSec=3\n\
NoNewPrivileges=true\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    ))
}

/// Formats a macOS `launchd` user agent plist (`~/Library/LaunchAgents/io.openplaten.hub.plist`).
pub fn format_launchd_plist(exe_path: &Path, args: &[&str]) -> Result<String, String> {
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;
    validate_clean_str(exe_str, "executable path")?;
    let mut program_args = format!("        <string>{}</string>\n", escape_xml(exe_str));
    for arg in args {
        use std::fmt::Write as _;
        validate_clean_str(arg, "launchd argument")?;
        let _ = writeln!(program_args, "        <string>{}</string>", escape_xml(arg));
    }
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>Label</key>\n\
    <string>{MACOS_LAUNCH_AGENT_LABEL}</string>\n\
    <key>ProgramArguments</key>\n\
    <array>\n\
{program_args}\
    </array>\n\
    <key>RunAtLoad</key>\n\
    <true/>\n\
    <key>KeepAlive</key>\n\
    <dict>\n\
        <key>SuccessfulExit</key>\n\
        <false/>\n\
    </dict>\n\
    <key>ProcessType</key>\n\
    <string>Interactive</string>\n\
</dict>\n\
</plist>\n"
    ))
}

#[cfg(target_os = "windows")]
mod os_impl {
    use super::windows_integration;

    pub fn is_autostart_enabled() -> Result<bool, String> {
        windows_integration::is_autostart_enabled()
    }

    pub fn autostart_detail() -> Result<Option<String>, String> {
        windows_integration::autostart_command_value()
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<bool, String> {
        windows_integration::set_autostart_enabled(enabled)
    }
}

#[cfg(target_os = "linux")]
mod os_impl {
    use std::fs;
    use std::path::PathBuf;

    use super::{LINUX_AUTOSTART_DESKTOP_NAME, format_xdg_desktop_entry};
    use crate::store::atomic_write_bytes;

    fn autostart_desktop_path() -> Result<PathBuf, String> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_owned())?;
        Ok(base.join("autostart").join(LINUX_AUTOSTART_DESKTOP_NAME))
    }

    pub fn is_autostart_enabled() -> Result<bool, String> {
        Ok(autostart_desktop_path()?.is_file())
    }

    pub fn autostart_detail() -> Result<Option<String>, String> {
        let path = autostart_desktop_path()?;
        if path.is_file() {
            Ok(Some(path.display().to_string()))
        } else {
            Ok(None)
        }
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<bool, String> {
        let path = autostart_desktop_path()?;
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|err| format!("failed to resolve current_exe path: {err}"))?;
            let args = super::windows_integration::default_autostart_args(false);
            let content = format_xdg_desktop_entry(&exe, &args)?;
            atomic_write_bytes(&path, content.as_bytes())
                .map_err(|err| format!("failed writing {}: {err}", path.display()))?;
            Ok(true)
        } else {
            if path.exists() {
                fs::remove_file(&path)
                    .map_err(|err| format!("failed removing {}: {err}", path.display()))?;
            }
            Ok(false)
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod os_impl {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{MACOS_LAUNCH_AGENT_PLIST, format_launchd_plist};
    use crate::macos_integration::parse_launchd_uid_domain;
    use crate::store::atomic_write_bytes;

    fn launch_agent_plist_path() -> Result<PathBuf, String> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is not set".to_owned())?;
        Ok(home
            .join("Library")
            .join("LaunchAgents")
            .join(MACOS_LAUNCH_AGENT_PLIST))
    }

    fn current_gui_domain() -> String {
        // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
        let uid = unsafe { libc::geteuid() };
        parse_launchd_uid_domain(uid)
    }

    fn run_launchctl_bootout(domain: &str, plist_path: &Path) {
        match Command::new("launchctl")
            .args(["bootout", domain])
            .arg(plist_path)
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                tracing::debug!(
                    domain = %domain,
                    path = %plist_path.display(),
                    status = ?out.status.code(),
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "launchctl bootout returned non-zero (agent may not be loaded)"
                );
            }
            Err(err) => {
                tracing::debug!(
                    domain = %domain,
                    error = %err,
                    "launchctl unavailable during bootout"
                );
            }
        }
    }

    fn run_launchctl_bootstrap(domain: &str, plist_path: &Path) {
        match Command::new("launchctl")
            .args(["bootstrap", domain])
            .arg(plist_path)
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                tracing::warn!(
                    domain = %domain,
                    path = %plist_path.display(),
                    status = ?out.status.code(),
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "launchctl bootstrap failed (headless session?); LaunchAgent plist remains installed"
                );
            }
            Err(err) => {
                tracing::warn!(
                    domain = %domain,
                    error = %err,
                    "failed to invoke launchctl bootstrap; LaunchAgent plist remains installed"
                );
            }
        }
    }

    pub fn is_autostart_enabled() -> Result<bool, String> {
        Ok(launch_agent_plist_path()?.is_file())
    }

    pub fn autostart_detail() -> Result<Option<String>, String> {
        let path = launch_agent_plist_path()?;
        if path.is_file() {
            Ok(Some(path.display().to_string()))
        } else {
            Ok(None)
        }
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<bool, String> {
        let path = launch_agent_plist_path()?;
        let domain = current_gui_domain();
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|err| format!("failed to resolve current_exe path: {err}"))?;
            let args = super::windows_integration::default_autostart_args(true);
            let content = format_launchd_plist(&exe, &args)?;
            atomic_write_bytes(&path, content.as_bytes())
                .map_err(|err| format!("failed writing {}: {err}", path.display()))?;
            run_launchctl_bootout(&domain, &path);
            run_launchctl_bootstrap(&domain, &path);
            Ok(true)
        } else {
            run_launchctl_bootout(&domain, &path);
            if path.exists() {
                fs::remove_file(&path)
                    .map_err(|err| format!("failed removing {}: {err}", path.display()))?;
            }
            Ok(false)
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod os_impl {
    pub fn is_autostart_enabled() -> Result<bool, String> {
        Ok(false)
    }

    pub fn autostart_detail() -> Result<Option<String>, String> {
        Ok(None)
    }

    pub fn set_autostart_enabled(_enabled: bool) -> Result<bool, String> {
        Err("login auto-start is not supported on this platform".to_owned())
    }
}

pub use os_impl::{autostart_detail, is_autostart_enabled, set_autostart_enabled};

/// Starts the native platform system tray when supported (currently Windows Win32).
pub fn spawn_system_tray(
    hub: Arc<HubState>,
    cancel: CancellationToken,
    tokio_handle: tokio::runtime::Handle,
) -> Result<TrayHandle, String> {
    windows_integration::spawn_system_tray(hub, cancel, tokio_handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_xdg_and_systemd_scaffolding_format_cleanly() {
        let exe = Path::new("/opt/Open Platen/platen-hub");
        let desktop =
            format_xdg_desktop_entry(exe, &["--standalone-preset", "--data-dir", "/tmp/a%b"])
                .expect("format desktop entry");
        assert!(desktop.contains("[Desktop Entry]"));
        assert!(desktop.contains(
            r#"Exec="/opt/Open Platen/platen-hub" --standalone-preset --data-dir /tmp/a%%b"#
        ));
        assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));

        let unit =
            format_systemd_user_unit(exe, &["--standalone-preset"]).expect("format systemd unit");
        assert!(unit.contains("[Unit]"));
        assert!(unit.contains(r#"ExecStart="/opt/Open Platen/platen-hub" --standalone-preset"#));
        assert!(unit.contains("NoNewPrivileges=true"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn macos_launchd_plist_escapes_xml_and_rejects_control_chars() {
        let exe = Path::new("/Applications/OpenPlaten & Friends/platen-hub");
        let plist = format_launchd_plist(exe, &["--standalone-preset", "--hub-id", "a<b>c"])
            .expect("format plist");
        assert!(plist.contains("<string>io.openplaten.hub</string>"));
        assert!(
            plist.contains("<string>/Applications/OpenPlaten &amp; Friends/platen-hub</string>")
        );
        assert!(plist.contains("<string>a&lt;b&gt;c</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(format_launchd_plist(Path::new("/bad\npath"), &[]).is_err());
    }
}
