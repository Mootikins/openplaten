# OpenPlaten Control API Reference

`platen-hub` exposes a hardened loopback-only HTTP+JSON Control API (default `http://127.0.0.1:4170`). Both the native desktop app (`platen`) and the headless CLI (`platen-cli`) talk exclusively to this API.

## Security & Request Rules

- **Loopback only:** Binds strictly to `127.0.0.1` or `::1` and validates the `Host` header against the exact bound loopback port (prevents DNS rebinding).
- **Bearer auth:** Every endpoint requires `Authorization: Bearer <PLATEN_HUB_API_TOKEN>` (constant-time verified).
- **JSON Content-Type:** Every `POST`, `PUT`, `PATCH`, and `DELETE` mutation requires `Content-Type: application/json`.
- **Body caps:** `64 KiB` on standard routes; `2 MiB` on `POST /api/v1/assets`.

```bash
export PLATEN_HUB_API_TOKEN="<your-64-char-hex-token>"
curl -H "Authorization: Bearer $PLATEN_HUB_API_TOKEN" http://127.0.0.1:4170/api/v1/health
```

---

## Endpoints

### Health & Pairing Metadata

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/health` | Hub liveness, mode, and version |
| `GET` | `/api/v1/hub/pairing` | Public `wss://` port, ECDSA P-256 leaf SHA-256 fingerprint, PEM cert, and suggested LAN URLs (never leaks secrets) |
| `GET` | `/api/v1/live-state` | Live snapshot of clock, active target, CPU/RAM, volume/mute, SMTC Now Playing, cached `lua:*` bindings, and active Lua widget handlers (`lua_handlers`) |
| `POST` | `/api/v1/toast` | Broadcast a transient toast banner (`{ "message": "Hello", "duration_ms": 2500 }`, clamped `250..=10000`) |
| `POST` | `/api/v1/overlay` | Show a selectable picker modal overlay (`OverlayShow`) on all connected decks that negotiated `CAP_OVERLAY_MODAL` or one optional `device_id`. JSON body: `{ "overlay_id": "rex_agents_picker", "title": "Rex Agents", "subtitle": "1 wait, 1 run", "timeout_ms": 20000, "device_id": "<optional>", "items": [{ "id": "block:abc", "label": "codex (main)", "sublabel": "Waiting for input", "badge": "WAIT", "accent_rgb": 16096779, "disabled": false }] }` (`1..=12` items, `timeout_ms` clamped to `<= 60000`, rate-limited to 5 modals/sec per device). Returns `{ "sent": count }` where `sent` is the count of matching device session control channels the frame was queued onto (`400` invalid payload, `404` targeted device offline, `429` rate limited, `501` device lacks `CAP_OVERLAY_MODAL`) |
| `DELETE` | `/api/v1/overlay` | Dismiss active picker modal overlay (`OverlayDismiss`) on all connected capable decks or one optional `device_id`. Accepts optional `?overlay_id=...&device_id=...` query params or optional JSON body `{ "overlay_id": "...", "device_id": "..." }` (still requires `Content-Type: application/json`). Returns `{ "sent": count }` (queued count; `404` targeted device offline, `501` device lacks `CAP_OVERLAY_MODAL`) |

### Devices & Flashing / Provisioning

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/devices` | List paired devices with live USB/Wi-Fi transport, COM port, resolution, firmware version, battery/RSSI telemetry, and latency percentiles |
| `POST` | `/api/v1/devices/pair` | Live-pair a device without restarting hub: `{ "device_id": "platen-aabbccddeeff", "name": "Desk Deck", "psk_hex": "<optional>" }` -> returns `{ device_id, name, psk_hex, already_paired }` and persists to `paired_device_keys.json` |
| `POST` | `/api/v1/devices/{id}/release-serial` | Close hub's USB serial handle for `{id}` (device ID, raw COM port like `COM9`, or `all`) for `{ "ttl_secs": 180 }` before flashing |
| `POST` | `/api/v1/devices/{id}/reclaim-serial` | Immediately cancel a serial release lease so the hub reconnects |
| `POST` | `/api/v1/devices/{id}/scene/resync` | Force a full transactional scene re-transfer to `{id}` |
| `POST` | `/api/v1/devices/{id}/provision-net` | Push Wi-Fi SSID/password + pinned `wss://` hub URL and PEM cert over an active USB session |

### Multi-Computer Targets

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/targets` | List local + remote OS agents (`target_id`, `online`, `active`, `capabilities`) |
| `POST` | `/api/v1/targets/active` | Switch active target computer (`{ "target_id": "impulse" }`); automatically flips deck screen if a `target_bound` tab matches `target_id` |

### Scenes & Layouts

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/scene` | Fetch the current committed `SceneDocument` (`revision`, `name`, `tabs`, `actions`) |
| `PUT` | `/api/v1/scene` | Validate, atomically persist, increment `revision`, and broadcast an updated `SceneDocument` to all connected decks |
| `POST` | `/api/v1/actions/test` | Live-test a single `ButtonAction` (`{ "action": { ... } }`) against the active target (or simulate deck-local actions like `switch_tab`) |

#### Common `ButtonAction` Shapes (`scene.actions[widget_id]`)

```json
{ "action": "agent", "type": "media", "data": "play_pause" }
{ "action": "agent", "type": "volume_step", "data": { "target": "master", "delta": 50 } }
{ "action": "agent", "type": "volume_set", "data": { "target": "master", "level_0_to_1000": 500 } }
{ "action": "agent", "type": "named_hotkey", "data": { "id": "edit.copy", "press_or_tap": "tap" } }
{ "action": "agent", "type": "get_stats" }
{ "action": "agent", "type": "release_all" }
{ "action": "volume_slider", "target": "master" }
{ "action": "switch_tab", "tab_id": "utilities" }
{ "action": "cycle_target" }
{ "action": "switch_target", "target_id": "impulse" }
{ "action": "hold_key", "keys": [{ "physical": "f13" }], "mods": ["shift"], "ttl_ms": 15000 }
```

### Reusable Meta-Widget Library

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/meta-widgets` | List editable built-in starter templates (`media_player`, `sys_monitor`, `volume_strip`), Lua-defined templates, and user-saved templates |
| `PUT` | `/api/v1/meta-widgets/{id}` | Create or update a reusable widget template |
| `DELETE` | `/api/v1/meta-widgets/{id}` | Delete a user template, or reset an edited built-in starter back to factory defaults |
| `POST` | `/api/v1/meta-widgets/{id}/sync-instances` | Propagate template changes to placed instances across the scene |
| `POST` | `/api/v1/meta-widgets/eval-lua` | Ephemerally evaluate `deck:define_widget(...)` Lua 5.4 code in a sandboxed VM and return the parsed template preview |

### Modular Lua Scripts & Hot-Reload

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/scripts` | List `init.lua`, `components/*.lua`, `lib/*.lua`, and standalone scripts with loaded status, handler IDs, timer counts, and last error |
| `GET` | `/api/v1/scripts/{*path}` | Read UTF-8 Lua source for a script inside `--scripts-dir` |
| `PUT` | `/api/v1/scripts/{*path}` | Write `{ "content": "..." }` and transactionally hot-reload affected scripts (keeps previous live VM running on syntax error, returning `422` with line number) |
| `DELETE` | `/api/v1/scripts/{*path}` | Delete a non-entrypoint component/lib/standalone script and reload dependents |
| `POST` | `/api/v1/scripts/reload` | Reload all scripts from `--scripts-dir` |

### Icons & Assets

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/icons?q=<query>&category=<cat>&limit=<n>` | Search bundled 2,200+ Lucide icons |
| `GET` | `/api/v1/icons/{name}` | Fetch raw Lucide SVG |
| `POST` | `/api/v1/icons/render` | Render a Lucide icon to RGB565A8 and cache in hub asset store |
| `GET` | `/api/v1/assets` | List cached binary assets (`hash16`, dimensions, format) |
| `POST` | `/api/v1/assets` | Upload & transcode PNG/JPEG/WebP/SVG (`base64`) to LVGL RGB565/RGB565A8 |
