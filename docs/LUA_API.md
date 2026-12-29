# OpenPlaten Lua 5.4 Scripting & Widget Guide

OpenPlaten runs a sandboxed, async **Lua 5.4** runtime (`openplaten-lua`) inside `platen-hub`. You can build custom button logic, periodic live dashboards, third-party CLI/HTTP integrations, and reusable composite widgets without recompiling Rust.

---

## Neovim-Style Directory Layout (`--scripts-dir scripts`)

```text
scripts/
  init.lua                 # Main entrypoint (loaded automatically when present)
  components/              # Self-contained widgets & integrations
    hi_res_art.lua
    pomodoro.lua
    quick_mixer.lua
    rex_agents.lua
  lib/                     # Shared pure-Lua helper modules
```

`scripts/init.lua` pulls in components cleanly with `require(...)`:

```lua
require("components.hi_res_art")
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
Registers an input handler for any widget or composite sub-node matching `widget_id`.
- `opts.concurrency`: `"drop_if_running"`, `"replace_pending"`, `"queue_one"`, or `{ bounded = N }` (default `{ bounded = 8 }`).
- `opts.events`: optional array subset of `"press"`, `"short_click"`, `"long_press"`, `"slider"` (also accepts `"slider_move"` / `"slider_end"`). **Defaults to `{ "press", "slider" }`** so existing scripts never double-fire when a user holds a button. Opt in explicitly (e.g., `events = { "short_click", "long_press" }`) to distinguish quick taps from holds without receiving touch-down `"press"`.
- `handler_fn(ctx, event)` runs asynchronously and may yield across `ctx:ui()`, `ctx:host()`, `ctx:exec()`, or `ctx:http()`.
- `event` contains `{ widget_id, event_id, kind, value }` (also exposed as `ctx:meta().event_kind`).

### `deck:on_modal(overlay_id, [opts], handler_fn)`
Registers a selection handler for a selectable picker modal overlay (`OverlayShow` / `OverlaySelect`) matching `overlay_id`.
- Staging-only (must be called during script initialization, just like `deck:on`), with the same `opts.concurrency` options and per-script `max_handlers` cap.
- When the user taps a row on the deck, `handler_fn(ctx, sel)` is invoked with:
  - `sel.overlay_id` — modal identifier string
  - `sel.id` / `sel.item_id` — selected row identifier string
  - `sel.index` — 1-based Lua index (`1..=12`)
  - `sel.zero_index` — 0-based wire index (`0..=11`)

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
| `ui:patch(target, fields)` | Push live delta updates to a specific `widget_id`, **or** fan out to every node bound to a standard `DataBinding` (e.g. `"media.art"`) or `"lua:<key>"`. Fields: `label`, `sublabel`, `bg_rgb`, `fg_rgb`, `value`, `active`, `visible`, `enabled`, `img_hash16` (32-char lowercase hex), `icon` (`{ name, color_rgb, size_px }`). When patching `"media.art"` with `img_hash16`, the Hub verifies the asset exists, updates `LiveMediaState`, and queues the asset onto target decks before sending the patch. |
| `ui:upload_image(opts)` | Fetch a remote image (`url`) via SSRF-safe DNS-pinned HTTP or ingest raw PNG/JPEG/WebP/SVG bytes (`bytes`, `<= 4 MiB`), transcode into the Hub's LVGL PSRAM asset store, and return `({ hash16, width, height, byte_len }, nil)` or `(nil, err)`. `url` and `bytes` are mutually exclusive. Options: `width` / `height` (default `96`, clamped `1..=600`), `fit` (`"cover" \| "contain" \| "stretch"`, default `"contain"`), `format` (`"rgb565" \| "rgb565a8"`, default `"rgb565"`), `timeout_ms` (for `url` fetch). |
| `ui:toast(message, duration_ms)` | Show a transient toast banner (`250..=10000 ms`). |
| `ui:modal(opts)` | Show a selectable picker modal overlay (`OverlayShow`, `msg_type = 40`). By default targets the originating deck (`ctx:meta().deck_id`); pass `broadcast = true` to send to all capable connected decks (or when called from a timer). Requires firmware `CAP_OVERLAY_MODAL` and is rate-limited to 5 modals/sec per device. `opts`: `{ id, title, subtitle?, timeout_ms?, broadcast?, items }` where `timeout_ms` is `0..=60000` (`0` = no auto-dismiss) and `items` is an array of `1..=12` tables `{ id, label, sublabel?, badge?, accent? / accent_rgb?, disabled? }`. Bounds: `id` `1..=64 B`, `title`/`label` `1..=64 B`, `subtitle`/`sublabel` `<= 96 B`, `badge` `<= 16 B`, `accent`/`accent_rgb` `0..=0x00FFFFFF`. Returns `true, nil` or `nil, err` (including when 0 capable decks received the modal). |
| `ui:dismiss_modal([overlay_id], [opts])` | Dismiss the active picker modal overlay (`OverlayDismiss`, `msg_type = 41`). Targets the originating deck by default unless `opts.broadcast = true` or called from a timer. Omit `overlay_id` to dismiss whichever modal is currently shown. Returns `true, nil` or `nil, err`. |
| `ui:switch_tab(tab_id)` | Switch connected decks to `tab_id`. |

### `ctx:state()` — Hot-Reload-Safe Key/Value Store
- `state:get(key)`, `state:set(key, value)`, `state:delete(key)`, `state:keys()`, `state:version()`.
- Stored in Rust outside the Lua VM (survives hot-reloads; max 256 keys, 64 KiB JSON per value).

### `ctx:host([target_id])` — Control Target Computers
Pass `"active"` (or omit) for the deck's active computer, or an explicit target ID like `"local"` or `"impulse"`:
- `host:media(cmd)` — `"play_pause"`, `"play"`, `"pause"`, `"stop"`, `"next"`, `"previous"`, `"mute_toggle"`
- `host:volume_set(level, [target])` — `0.0..=1.0` (or `0..=1000`)
- `host:hotkey(key, [mods])`, `host:type(text)`, `host:launch(app)`, `host:stats()`

### `ctx:get_media()` — Inspect Active Media & Source Art Resolution
Returns `(media, nil)` when media is active, or `(nil, nil)` when idle:
- `title`, `artist`, `album`, `is_playing`
- `source_id`, `source_app`, `source_label`
- `art_hash16` (current 32-char hex asset hash, if any)
- `art_src_w`, `art_src_h` (raw OS SMTC thumbnail dimensions before upscaling/transcoding, when available)
- `art_target_dim` (optimal square album-art pixel bucket across active deck scenes)

### `ctx:http()` — SSRF-Safe Outbound HTTP Client
Returns an HTTP handle with:
- `http:request({ method = "GET", url = "...", headers = ..., body = ..., timeout_ms = 5000, max_response_bytes = ... })`
- `http:get(url, [opts])`
- `http:post(url, [body], [opts])`

Returns `({ status, headers, body }, nil)` or `(nil, err)`. Enforces `http://`/`https://` only, redirects disabled, DNS resolution pinned against all returned `SocketAddr`s (blocking loopback, private RFC1918, link-local, metadata, CGNAT, multicast, unspecified, IPv6 ULA, and IPv4-mapped IPv6 addresses unless explicitly listed in `hub-config.json` `"lua_allowed_http_hosts": [...]`), default `5000 ms` / max `15000 ms` timeout in Hub, and streaming response caps (`1 MiB` default).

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
