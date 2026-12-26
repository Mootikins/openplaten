//! Offline built-in API, Lua, CLI, binding, and action documentation.

/// Embedded repo Control API reference (`docs/API.md`).
pub const API_MD: &str = include_str!("../../../docs/API.md");

/// Embedded repo Lua 5.4 scripting & widget guide (`docs/LUA_API.md`).
pub const LUA_API_MD: &str = include_str!("../../../docs/LUA_API.md");

/// Embedded repo CLI reference (`docs/CLI.md`).
pub const CLI_MD: &str = include_str!("../../../docs/CLI.md");

/// Focused reference for declarative `bind` keys.
pub const BINDINGS_MD: &str = r#"# OpenPlaten Declarative Live Bindings (`bind`)

Attach any key below to a widget or composite child node (`"bind": "<key>"`).
`platen-hub` evaluates live telemetry and pushes compact delta patches to connected decks.

## Media (SMTC / MPRIS)
- `media.title`         - Current track title (string)
- `media.artist`        - Current track artist (string)
- `media.album`         - Current album name (string)
- `media.art`           - Transcoded album art asset hash (for `image` nodes)
- `media.progress`      - Track progress `0..=1000` (for `bar`/`slider` nodes)
- `media.time_elapsed`  - Elapsed playback time (`mm:ss`)
- `media.time_total`    - Total track duration (`mm:ss`)
- `media.is_playing`    - Active playback state (`active: true` when playing)
- `media.card`          - Composite title/artist summary for single-tile media buttons

## Audio
- `audio.volume_pct`    - Master volume formatted as `"65%"` (sublabel/label)
- `audio.volume_level`  - Master volume `0..=1000` (for `slider`/`bar` nodes)
- `audio.muted`         - Active mute state (`active: true` when muted)

## System Telemetry
- `sys.cpu_pct`         - CPU utilization string (e.g. `"24%"`)
- `sys.cpu_bar`         - CPU utilization `0..=1000`
- `sys.ram_pct`         - Memory utilization string (e.g. `"58%"`)
- `sys.ram_bar`         - Memory utilization `0..=1000`
- `sys.ram_used_gb`     - Memory usage formatted as `"18.4 / 32 GB"`

## Clock, Host & Deck
- `clock.time`          - Local time (`HH:MM`)
- `clock.date`          - Local date (e.g. `"Thu, Dec 26"`)
- `host.active_target`  - Currently selected computer target ID (e.g. `"local"`, `"impulse"`)
- `deck.battery_pct`    - Battery percentage from deck telemetry
- `deck.wifi_rssi`      - Wi-Fi signal strength in dBm

## Userspace Lua Bindings (`lua:<key>`)
- `lua:<key>`           - Custom live binding (`1..=64` ASCII `[a-z0-9._:-]`), e.g. `lua:rex.agents`
- Updated from any script via:
    `ctx:ui():patch("lua:rex.agents", { label = "2 waiting", active = true, bg_rgb = 0xD97706 })`
"#;

/// Focused reference for `ButtonAction` JSON variants and Lua handlers.
pub const ACTIONS_MD: &str = r#"# OpenPlaten Button Actions Reference

Actions live in `scene.actions["<widget_id>"]` (and composite child nodes use their own `id`).

## Media & Audio
```json
{ "action": "agent", "type": "media", "data": "play_pause" }
{ "action": "agent", "type": "media", "data": "previous" }
{ "action": "agent", "type": "media", "data": "next" }
{ "action": "agent", "type": "media", "data": "stop" }
{ "action": "agent", "type": "media", "data": "mute_toggle" }
{ "action": "agent", "type": "volume_step", "data": { "target": "master", "delta": 50 } }
{ "action": "agent", "type": "volume_set", "data": { "target": "master", "level_0_to_1000": 500 } }
{ "action": "volume_slider", "target": "master" }
```

## Shortcuts, Launchers & System
```json
{ "action": "agent", "type": "named_hotkey", "data": { "id": "edit.copy", "press_or_tap": "tap" } }
{ "action": "agent", "type": "get_stats" }
{ "action": "agent", "type": "release_all" }
{ "action": "hold_key", "keys": [{ "physical": "f13" }], "mods": ["shift"], "ttl_ms": 15000 }
```

Common `named_hotkey` IDs:
- `edit.copy`, `edit.paste`, `edit.cut`, `edit.undo`, `edit.redo`, `edit.save`, `edit.select_all`
- `window.screenshot`, `window.lock`, `window.switch`, `window.minimize_all`
- `media.mute`, `media.play_pause`, `media.next`, `media.prev`

## Navigation & Multi-Computer Targets
```json
{ "action": "switch_tab", "tab_id": "utilities" }
{ "action": "cycle_target" }
{ "action": "switch_target", "target_id": "impulse" }
```

## Lua Script Handlers
Any widget ID registered with `deck:on("<widget_id>", function(ctx, ev) ... end)` in
`scripts/init.lua` or `scripts/components/*.lua` executes in Lua even if `scene.actions` has
no built-in action entry. Check active Lua handlers with `platen-cli status` or `platen-cli scripts list`.
"#;

/// Overview printed when `platen-cli docs` is called without a topic.
pub const INDEX_MD: &str = r"OpenPlaten Built-in Documentation

Usage: platen-cli docs <topic>

Topics:
  api       Hub loopback HTTP+JSON Control API reference (docs/API.md)
  lua       Modular Lua 5.4 scripting & widget guide (docs/LUA_API.md)
  cli       platen-cli command reference (docs/CLI.md)
  bindings  Declarative live data bindings (`media.*`, `sys.*`, `lua:*`, ...)
  actions   ButtonAction JSON schema & named hotkey reference
";

/// Resolve a documentation topic name to its embedded markdown content.
pub fn resolve_topic(topic: Option<&str>) -> Result<&'static str, String> {
    match topic.map(str::to_ascii_lowercase).as_deref() {
        None | Some("index" | "help" | "list") => Ok(INDEX_MD),
        Some("api" | "http" | "rest") => Ok(API_MD),
        Some("lua" | "scripts" | "scripting") => Ok(LUA_API_MD),
        Some("cli") => Ok(CLI_MD),
        Some("bindings" | "bind") => Ok(BINDINGS_MD),
        Some("actions" | "action" | "hotkeys") => Ok(ACTIONS_MD),
        Some(other) => Err(format!(
            "unknown docs topic '{other}'. Available topics: api, lua, cli, bindings, actions"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_docs_topics_resolve_non_empty() {
        for topic in [
            None,
            Some("api"),
            Some("lua"),
            Some("cli"),
            Some("bindings"),
            Some("actions"),
        ] {
            let text = resolve_topic(topic).expect("topic should resolve");
            assert_ne!(text.trim(), "");
        }
        assert!(resolve_topic(Some("nonexistent")).is_err());
    }
}
