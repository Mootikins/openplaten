# OpenPlaten Lua 5.4 Plugin Scripts

This directory uses a Neovim-style modular Lua layout executed inside `platen-hub`'s sandboxed `LuaSupervisor` (allowlisted globals, sticky instruction/time budgets, transactional hot-reload, and reload-safe state storage):

```text
scripts/
├── init.lua                    -- Modular entrypoint (`require("components.*")`)
├── components/
│   ├── pomodoro.lua            -- Focus 25m timer (`btn_focus_pomo`)
│   ├── quick_mixer.lua         -- Quick Mixer meta-widget & volume presets
│   └── rex_agents.lua          -- Userspace Rex terminal agent monitor
└── lib/                        -- Optional shared Lua helper modules (`require("lib.*")`)
```

## Running `platen-hub` with Scripts

Pass `--scripts-dir scripts` when launching `platen-hub`:

```powershell
cargo run --bin platen-hub -- --standalone-preset --scripts-dir scripts
```

When `init.lua` is present, `platen-hub` loads `init.lua` first (requiring all `components.*` and `lib.*` modules inside its VM with per-handler source file attribution), plus any extra standalone top-level `*.lua` files.

## Included Components

- **`components/pomodoro.lua`**: Interactive 25-minute focus timer bound to `btn_focus_pomo` (`Focus 25m`) with start/pause/resume/reset, live countdown patches, and deck toast notifications.
- **`components/quick_mixer.lua`**: Registers the reusable `quick_mixer` (`2x1`) composite meta-widget template via `deck:define_widget(...)` plus live slider and 25% / 50% / 100% preset handlers.
- **`components/rex_agents.lua`**: Userspace Rex terminal agent monitor using allowlisted `ctx:exec("rex", ...)` + `json.decode(...)` to publish `lua:rex.*` bindings and focus waiting agent panes.

## Lua 5.4 Sandbox API Quick Reference

```lua
-- Register a widget press handler (widget_id matches SceneDocument widget id)
deck:on("btn_focus_pomo", { concurrency = "drop_if_running" }, function(ctx, args)
    local ui = ctx:ui()
    local state = ctx:state()

    ui:patch("btn_focus_pomo", {
        label = "25:00",
        sublabel = "Focusing",
        bg_rgb = 0x16A34A,
        fg_rgb = 0xF8FAFC,
        active = true,
    })

    ui:toast("Focus sprint started", 2500)
    state:set("running", true)
end)

-- Register a periodic timer (minimum interval 50ms; defaults to drop_if_running)
deck:every(1000, { name = "tick" }, function(ctx)
    if ctx:state():get("running") then
        -- update widgets...
    end
end)
```
