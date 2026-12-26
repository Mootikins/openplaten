<p align="center">
  <img src="assets/branding/openplaten-logo-256.png" alt="OpenPlaten Logo" width="128" height="128" />
</p>

<h1 align="center">OpenPlaten</h1>

**OpenPlaten** is an open-source, Wi-Fi and USB touch deck & live system dashboard for ESP32-S3 touchscreens — with a native GPU-accelerated desktop designer (**GPUI**), multi-computer control (**Windows, macOS, Linux**), and a sandboxed **Lua 5.4** widget & plugin runtime.

---

## Features

- **Native Desktop App (`platen`)** — Built in Rust with GPUI: WYSIWYG grid designer, composite **Widget Studio**, drag-and-drop layout editing, 2,200+ Lucide icons, live hardware-accurate preview, and an inline Lua 5.4 script editor.
- **Built-In ESP32-S3 Flasher & Auto-Pairing** — Flash brand-new or existing boards directly from the desktop app over USB (pure Rust `espflash`, no browser WebSerial or Python required), with automatic per-device 256-bit PSK generation and NVS provisioning.
- **One Display, Multiple Computers** — Control your local machine and remote Windows/Linux/macOS agents over certificate-pinned `wss://` with automatic per-machine screens (`TabScope::TargetBound`).
- **USB & Wi-Fi + Battery Support** — Seamless USB-Serial/JTAG or LAN Wi-Fi (`wss://` + ECDSA P-256 pinning) with top-bar clock, signal, and battery telemetry.
- **Sandboxed Lua 5.4 Plugins** — Write custom buttons, timers, composite widgets, and third-party tool integrations in `scripts/*.lua` without touching Rust.

## Supported Hardware

| Board | Resolution | Status |
|---|---|---|
| Waveshare **ESP32-S3-Touch-LCD-5B** | 1024×600 IPS (GT911 touch) | Verified on hardware |
| Waveshare **ESP32-S3-Touch-LCD-5** (Rev 1.2) | 800×480 IPS (GT911 touch) | Supported profile |
| Waveshare **ESP32-S3-Touch-LCD-7B** | 1024×600 IPS | Planned (`CH32V003` IO expander) |

---

## Quick Start

### Single-Binary Desktop App (`platen`)

Desktop releases ship **one unified binary** (`platen` / `platen.exe`) bundling the native GPUI
studio, embedded Hub daemon, local OS Agent, ESP32-S3 flasher, and CLI.

```bash
# Just run it (or double-click platen.exe)!
# Auto-generates hub-config.json, attaches to a running Hub if present, or embeds one automatically.
./platen

# Run headless / system-tray Hub mode (no GPU window)
./platen hub --standalone-preset --tray

# Manage the Hub from any terminal (auto-reads hub-config.json, zero env vars needed)
./platen cli status
```

### Build from Source

Requires [Rust](https://rustup.rs/) (stable, edition 2024).

```bash
# Build the unified desktop binary (GUI + embedded Hub + CLI)
cargo build --release --manifest-path crates/openplaten-gpui/Cargo.toml --bin platen

# Optional: build lean zero-GUI binaries for headless Linux servers / remote computers
cargo build --release --bin platen-hub --bin platen-agent --bin platen-cli
```

*(Pass `--no-embedded-hub` to `platen` when connecting strictly to a separately managed Hub.)*

### 3. Flash & Pair an ESP32-S3 Board

1. Plug your ESP32-S3 touchscreen in over USB. *(For a brand-new board whose factory firmware occupies USB, hold **BOOT** while plugging in once.)*
2. Click **Flash Firmware** in the bottom bar of **Platen**.
3. Pick your serial port and firmware image (`firmware/build_phase1b_usb/flasher_args.json` or a `.bin`), leave **Auto-pair new device** checked, and click **Flash ESP32-S3**.
4. The app releases the serial port from the hub, writes the firmware + a unique 256-bit pairing key to NVS, resets the board, and reconnects automatically.
5. *(Optional)* Click **Wi-Fi Setup** to push your Wi-Fi credentials and pinned hub TLS certificate over USB, then unplug USB to run wirelessly.

---

## Controlling Multiple Computers

Run `platen-agent` on any additional Linux, macOS, or Windows machine:

```bash
./platen-agent \
  --hub-url wss://<hub-lan-ip>:4171/ws/agent \
  --agent-id workstation \
  --token-file ~/.config/openplaten/agent.psk \
  --pin-sha256 <HUB_TLS_CERT_SHA256> \
  --standalone-preset
```

Pair the matching `agent_id` and `psk_hex` in your hub's `hub-config.json` (`paired_agents`). Create a **Target-Bound** tab in the desktop app to automatically switch deck layouts whenever you switch computers.

---

## Userspace Lua 5.4 Scripts

Drop `*.lua` scripts into `scripts/` (see [`scripts/pomodoro.lua`](scripts/pomodoro.lua), [`scripts/quick_mixer.lua`](scripts/quick_mixer.lua), and [`scripts/rex_agents.lua`](scripts/rex_agents.lua)):

- Bind any widget or composite node to `lua:<your.key>` and update it from Lua with `ctx:ui():patch("lua:<your.key>", { label = "...", active = true })`.
- External CLI execution (`ctx:exec(...)`) is **deny-by-default** and zero-shell; explicitly allowlist tools per hub via `--lua-allow-exec <program>` or `"lua_allowed_exec": ["..."]` in `hub-config.json`.

---

## Building Firmware from Source

Requires [ESP-IDF 5.5](https://docs.espressif.com/projects/esp-idf/en/v5.5/) with `esp32s3` target installed:

```bash
cd firmware
idf.py -B build_phase1b_usb -D SDKCONFIG_DEFAULTS="sdkconfig.defaults;sdkconfig.phase1b_usb" set-target esp32s3
idf.py -B build_phase1b_usb build
```

Then flash directly from the **OpenPlaten** desktop app (or `idf.py -B build_phase1b_usb flash`).

---

## Repository Layout

| Path | Description |
|---|---|
| `crates/openplaten-gpui` | Unified native `platen` desktop binary (GPUI studio, embedded Hub, CLI, and `espflash` flasher) |
| `crates/openplaten-hub` | Core Hub library & zero-GUI `platen-hub` daemon for headless servers |
| `crates/openplaten-cli` | CLI library & zero-GUI `platen-cli` binary for SSH / headless management & scripting |
| `crates/openplaten-agent` | Cross-platform OS control & telemetry agent (`platen-agent`) for Windows / Linux / macOS |
| `crates/openplaten-lua` | Sandboxed async Lua 5.4 runtime (`init.lua` + `components/`) and meta-widget evaluator |
| `crates/openplaten-assets` | Image transcoder (RGB565 / RGB565A8) and bundled Lucide icon pack |
| `crates/openplaten-protocol` | Shared CBOR + COBS wire protocol and mutual HMAC-SHA256 auth |
| `firmware/` | ESP-IDF 5.5 C++20 + LVGL 9.3 firmware and host test suite |
| `scripts/` | Modular Lua 5.4 entrypoint (`init.lua`) and example components (`components/*.lua`) |
| `docs/` | [Control API](docs/API.md) · [Lua 5.4 API](docs/LUA_API.md) · [Headless CLI](docs/CLI.md) · [Architecture](docs/ARCHITECTURE.md) |

## License

Dual-licensed under `MIT OR Apache-2.0`.
