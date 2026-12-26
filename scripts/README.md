# OpenPlaten Lua 5.4 Plugin Scripts

This directory contains starter Lua 5.4 scripts executed inside `platen-hub`'s sandboxed `LuaSupervisor` (one isolated VM per script, allowlisted globals, sticky instruction/time budgets, and hot-reload-safe state storage).

## Running `platen-hub` with Scripts

Pass `--scripts-dir scripts` when launching `platen-hub`:

```powershell
cargo run --bin platen-hub -- --standalone-preset --scripts-dir scripts
```

All top-level `*.lua` files in `--scripts-dir` are loaded in deterministic alphabetical order at startup.

## Included Scripts

### `pomodoro.lua`
Interactive 25-minute focus timer bound to the `btn_focus_pomo` (`Focus 25m`) widget on the default `6×4` Main Deck tab:
- **1st press**: starts a 25:00 countdown, turns the button active green, and pops a `"Focus sprint started (25:00)"` toast.
- **2nd press (while running)**: pauses the countdown, switches the button to amber (`Paused`), and pops a toast showing remaining time.
- **Next press (while paused)**: resumes the countdown.
- **At 00:00**: switches to completion blue (`Done! / Take 5m`) and pops a 5-second completion toast. Pressing again starts a fresh 25-minute sprint.

## Lua 5.4 Sandbox API Quick Reference

```lua
-- Register a widget press handler (widget_id matches SceneDocument widget id)
deck:on("btn_focus_pomo", { concurrency = "drop_if_running" }, function(ctx, args)
    local ui = ctx:ui()
    local state = ctx:state()

    -- Patch any widget's visual state over the wire (WidgetPatch)
    ui:patch("btn_focus_pomo", {
        label = "25:00",
        sublabel = "Focusing",
        bg_rgb = 0x16A34A,
        fg_rgb = 0xF8FAFC,
        active = true,
    })

    -- Display a transient toast banner (duration_ms clamped to 250..=10000)
    ui:toast("Focus sprint started", 2500)

    -- Switch active tab across connected decks
    -- ui:switch_tab("utilities")

    -- Persist state across script hot-reloads
    state:set("running", true)
end)

-- Register a periodic timer (minimum interval 50ms; defaults to drop_if_running)
deck:every(1000, { name = "tick" }, function(ctx)
    local running = ctx:state():get("running")
    if running then
        -- update widgets...
    end
end)
```
