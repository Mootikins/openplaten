# OpenPlaten Headless CLI (`platen-cli`)

`platen-cli` is a lightweight, zero-GUI Rust CLI for managing a running `platen-hub` from SSH sessions, headless servers, or shell scripts (no GPU, X11, or Wayland required).

## Authentication & Global Flags

```bash
export PLATEN_HUB_API_TOKEN="<your-hub-token>"
platen-cli --hub-url http://127.0.0.1:4170 status
```

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--hub-url <URL>` | `PLATEN_HUB_URL` | `http://127.0.0.1:4170` | Loopback hub API URL |
| `--token <TOK>` | `PLATEN_HUB_API_TOKEN` | — | Control API bearer token |
| `--token-file <PATH>` | — | — | Read bearer token from file |
| `--json` | — | `false` | Emit raw JSON for `jq` / scripting |

## Commands

```bash
# Overview (health, connected devices, active target, live stats)
platen-cli status

# Devices & pairing
platen-cli devices list
platen-cli devices pair platen-e8f60aa641e0 --name "Desk 5B"
platen-cli devices resync platen-e8f60aa641e0
platen-cli devices release-serial COM9 --ttl 180
platen-cli devices reclaim-serial COM9

# Multi-computer targets
platen-cli targets list
platen-cli targets set impulse

# Scene export / import
platen-cli scene get
platen-cli scene export backup-scene.json
platen-cli scene apply backup-scene.json

# Modular Lua scripts (read, edit, hot-reload)
platen-cli scripts list
platen-cli scripts get components/pomodoro.lua
platen-cli scripts put components/pomodoro.lua ./pomodoro.lua
platen-cli scripts delete components/custom.lua
platen-cli scripts reload

# Reusable widgets, icons, and deck notifications
platen-cli widgets list
platen-cli widgets eval-lua ./my_widget.lua
platen-cli icons search terminal --limit 10
platen-cli toast "Deploy complete!" --ms 3000

# Built-in offline API & Lua reference in your terminal
platen-cli docs api
platen-cli docs lua
platen-cli docs bindings
platen-cli docs actions
```
