# OpenPlaten Lua 5.4 Scripting & Widget Guide

OpenPlaten runs a sandboxed, async **Lua 5.4** runtime (`openplaten-lua`) inside `platen-hub`. You can build custom button logic, periodic live dashboards, third-party CLI/HTTP integrations, and reusable composite widgets without recompiling Rust.

---

## Neovim-Style Directory Layout (`--scripts-dir scripts`)

```text
scripts/
  init.lua                 # Main entrypoint (loaded automatically when present)
  components/              # Self-contained widgets & integrations
    pomodoro.lua
    quick_mixer.lua
    rex_agents.lua
  lib/                     # Shared pure-Lua helper modules
```

`scripts/init.lua` pulls in components cleanly with `require(...)`:

```lua
require("components.pomodoro")
require("components.quick_mixer")
require("components.rex_agents")
```

- `require("components.<name>")` resolves to `<scripts_dir>/components/<name>.lua`.
- `require("lib.<name>")` or `require("<name>")` resolves to `<scripts_dir>/lib/<name>.lua`.
- Any extra top-level `*.lua` file dropped into `scripts/` also loads automatically.
- Editing any file via **Platen**'s built-in Lua editor or `PUT /api/v1/scripts/{*path}` performs a **transactional hot-reload**: your `ctx:state()` persists across reloads, and a syntax error leaves the previous working VM running cleanly.

---

## Top-Level `deck` Registration API

### `deck:on(widget_id, [opts], handler_fn)`
Registers a press/input handler for any widget or composite sub-node matching `widget_id`.
- `opts.concurrency`: `"drop_if_running"` (default), `"replace_pending"`, or `"queue_one"`.
- `handler_fn(ctx, event)` runs asynchronously and may yield across `ctx:ui()`, `ctx:host()`, `ctx:exec()`, or `ctx:http()`.

### `deck:every(interval_ms, [opts], timer_fn)`
Registers a periodic background timer (minimum `50 ms`, defaults to `drop_if_running`).

### `deck:define_widget(id, meta, builder_fn)`
Registers a reusable composite widget template visible in the **Platen** Library & Widget Studio.
- `meta`: `{ name, description, col_span, row_span, bg_rgb, fg_rgb }`
- `builder_fn(props)` returns a node tree built with `ui.row`, `ui.col`, `ui.button`, `ui.label`, `ui.slider`, `ui.bar`, `ui.image`, `ui.spacer`.

---

## Handler Context (`ctx`) API

### `ctx:ui()` — Update Deck Displays
| Method | Description |
|---|---|
| `ui:patch(target, fields)` | Push live delta updates to a specific `widget_id` **or** fan out to every node bound to `"lua:<key>"`. Fields: `label`, `sublabel`, `bg_rgb`, `fg_rgb`, `value`, `active`, `visible`, `enabled`, `icon` (`{ name, color_rgb, size_px }`). |
| `ui:toast(message, duration_ms)` | Show a transient toast banner (`250..=10000 ms`). |
| `ui:switch_tab(tab_id)` | Switch connected decks to `tab_id`. |

### `ctx:state()` — Hot-Reload-Safe Key/Value Store
- `state:get(key)`, `state:set(key, value)`, `state:delete(key)`, `state:keys()`, `state:version()`.
- Stored in Rust outside the Lua VM (survives hot-reloads; max 256 keys, 64 KiB JSON per value).

### `ctx:host([target_id])` — Control Target Computers
Pass `"active"` (or omit) for the deck's active computer, or an explicit target ID like `"local"` or `"impulse"`:
- `host:media(cmd)` — `"play_pause"`, `"play"`, `"pause"`, `"stop"`, `"next"`, `"previous"`, `"mute_toggle"`
- `host:volume_set(level, [target])` — `0.0..=1.0` (or `0..=1000`)
- `host:hotkey(key, [mods])`, `host:type(text)`, `host:launch(app)`, `host:stats()`

### `ctx:exec(program, [args], [opts])` — Allowlisted Zero-Shell CLI Execution
- **Deny-by-default.** Only executables explicitly listed in `hub-config.json` (`"lua_allowed_exec": ["rex"]`) or `--lua-allow-exec <program>` are permitted.
- Direct `argv` execution (zero shell interpolation, no console flash on Windows), bounded timeout (`100..=5000 ms`, default `1500 ms`), bounded stdout/stderr (`256 KiB` default).
- Returns `(res, err)` where `res = { ok = bool, exit_code = int, stdout = string, stderr = string }`.

### `json` Global & Sandbox Guarantees
- `local val, err = json.decode(str)` / `local str, err = json.encode(val)` — built-in, depth- & size-bounded.
- Blocked globals: `io`, `debug`, `package`, `dofile`, `loadfile`, `os.execute`, `os.getenv`, binary `load`, `__gc` finalizers.
- Sticky instruction, sync wall-clock (`30 ms`), and memory (`16 MiB`) budgets protect the hub from runaway loops.

---

## Declarative Data Bindings (`bind`)

Set `bind` on any widget or composite node — the hub automatically pushes live updates:

| Category | Binding Keys |
|---|---|
| **Media (SMTC)** | `media.title`, `media.artist`, `media.album`, `media.art`, `media.progress`, `media.time_elapsed`, `media.time_total`, `media.is_playing`, `media.card` |
| **Audio** | `audio.volume_pct`, `audio.volume_level`, `audio.muted` |
| **System** | `sys.cpu_pct`, `sys.cpu_bar`, `sys.ram_pct`, `sys.ram_bar`, `sys.ram_used_gb` |
| **Clock** | `clock.time`, `clock.date` |
| **Host / Deck** | `host.active_target`, `deck.battery_pct`, `deck.wifi_rssi` |
| **Userspace Lua** | `lua:<your.key>` (`1..=64` ASCII `[a-z0-9._:-]`) — updated via `ctx:ui():patch("lua:<your.key>", ...)` |
