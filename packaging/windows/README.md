# OpenPlaten Windows Packaging & Setup

Zero-dependency PowerShell scripts for installing, managing auto-start/tray lifecycle, and
uninstalling OpenPlaten on Windows 10/11.

## Install

Build release binaries first (`cargo build --release -p openplaten-hub -p openplaten-agent -p openplaten-cli`), then run:

```powershell
# Standard per-user install (no admin required)
.\packaging\windows\install.ps1

# Install and enable Login Auto-Start (with system tray)
.\packaging\windows\install.ps1 -AutoStart

# Custom binary source directory
.\packaging\windows\install.ps1 -SourceDir .\target\release -AutoStart
```

`install.ps1` performs:
1. Copies `platen-hub.exe` (and optional `platen.exe`, `platen-cli.exe`, `platen-agent.exe`),
   `scripts/`, and `docs/` into `%LOCALAPPDATA%\Programs\OpenPlaten`.
2. Creates `%LOCALAPPDATA%\openplaten\config.json` with a random 256-bit `api_token` if missing
   (existing configs are preserved untouched).
3. Creates Start Menu shortcuts (**Platen Hub** and **Platen**).
4. Adds `%LOCALAPPDATA%\Programs\OpenPlaten` to your User `PATH`.
5. With `-AutoStart`, runs `platen-hub.exe --install-autostart` to register `OpenPlatenHub` under
   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

## Tray & Auto-Start CLI Flags

```powershell
platen-hub --standalone-preset --tray   # Run in background with Win32 system tray icon
platen-hub --install-autostart          # Enable HKCU\...\Run login auto-start
platen-hub --uninstall-autostart        # Disable HKCU\...\Run login auto-start
platen-hub --autostart-status           # Print current auto-start status and command line
```

Right-clicking the tray icon exposes:
- **Open Platen** — focuses an existing Platen window or launches sibling `platen.exe`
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
