# OpenPlaten Windows Packaging & Setup

Zero-dependency PowerShell scripts for installing, managing auto-start/tray lifecycle, and
uninstalling OpenPlaten on Windows 10/11.

The desktop package ships as a **single unified binary (`platen.exe`)** containing the native
GPUI desktop studio, embedded Hub daemon, ESP32-S3 flasher, and CLI (`platen cli ...`).

## Install

Build `platen.exe` first (`cargo build --release --manifest-path crates/openplaten-gpui/Cargo.toml --bin platen`)
or extract `openplaten-windows-x86_64.zip`, then run:

```powershell
# Standard per-user install (no admin required)
.\packaging\windows\install.ps1

# Install and enable Login Auto-Start (with system tray)
.\packaging\windows\install.ps1 -AutoStart

# Install from an extracted release archive directory
.\packaging\windows\install.ps1 -SourceDir .\openplaten-windows-x86_64 -AutoStart
```

`install.ps1` performs:
1. Copies `platen.exe` (and fallback-copies `platen-hub.exe`, `platen-cli.exe`, `platen-agent.exe`
   only if present), plus `scripts/`, `docs/`, and `assets/` into `%LOCALAPPDATA%\Programs\OpenPlaten`.
2. Creates `%LOCALAPPDATA%\openplaten\hub-config.json` with a random 256-bit `api_token` if missing
   (existing configs are preserved untouched, BOM-free UTF-8).
3. Creates Start Menu shortcuts:
   - **Platen** (`platen.exe`) — attaches to a running Hub or embeds one automatically
   - **Platen (Tray)** (`platen.exe hub --standalone-preset --tray --wss-bind 0.0.0.0:4171`)
4. Adds `%LOCALAPPDATA%\Programs\OpenPlaten` to your User `PATH` so `platen cli status` works from
   any terminal with zero environment variables.
5. With `-AutoStart`, runs `platen.exe hub --install-autostart` to register `OpenPlatenHub` under
   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

## Tray, Auto-Start & CLI Commands

```powershell
platen                                  # Open GUI (auto-attaches to tray Hub or embeds one)
platen hub --standalone-preset --tray   # Run Hub in background with Win32 system tray icon
platen hub --install-autostart          # Enable HKCU\...\Run login auto-start
platen hub --uninstall-autostart        # Disable HKCU\...\Run login auto-start
platen hub --autostart-status           # Print current auto-start status and command line
platen cli status                       # Query Hub status (auto-reads hub-config.json)
```

Right-clicking the tray icon exposes:
- **Open Platen** — focuses an existing Platen window or launches `platen.exe` (attached to the tray Hub)
- **Start on Login** — live checkmarked toggle wired directly to `HKCU\...\Run`
- **Reload Lua Scripts** — hot-reloads Lua scripts without restarting the Hub
- **Quit OpenPlaten Hub** — shuts down gracefully

## Control API Endpoints

Authenticated loopback endpoints (`Authorization: Bearer <token>`):
- `GET /api/v1/system/windows` — `{ supported, autostart_enabled, foreground_app, foreground_title, mic_muted, audio_apps }`
- `GET /api/v1/system/platform` — cross-platform variant including `os`, `autostart_mechanism`, and `tray_supported`
- `POST /api/v1/system/autostart` — `{ "enabled": true | false }`

## Uninstall

```powershell
# Remove binaries, shortcuts, PATH entry, and auto-start (keeps user data/config)
.\packaging\windows\uninstall.ps1

# Also delete %LOCALAPPDATA%\openplaten
.\packaging\windows\uninstall.ps1 -PurgeData
```
