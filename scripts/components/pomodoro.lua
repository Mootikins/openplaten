-- Pomodoro Focus Timer plugin for OpenPlaten (Lua 5.4 sandbox)
--
-- Bound to widget `btn_focus_pomo` on the default 6x4 Main Deck layout.
-- Press once to start a 25-minute focus sprint, press again to pause/resume,
-- and receive a deck Toast banner + color/label updates as the timer ticks.
--
-- Run with:
--   platen-hub --standalone-preset --scripts-dir scripts

local WIDGET_ID = "btn_focus_pomo"
local FOCUS_DURATION_SECS = 25 * 60

local COLOR_RUNNING = 0x16A34A -- active green
local COLOR_PAUSED  = 0xD97706 -- amber
local COLOR_DONE    = 0x2563EB -- completion blue
local COLOR_TEXT    = 0xF8FAFC

local function format_mmss(total_secs)
    if total_secs < 0 then
        total_secs = 0
    end
    local mins = math.floor(total_secs / 60)
    local secs = total_secs % 60
    return string.format("%02d:%02d", mins, secs)
end

local function load_timer_state(state)
    local mode = state:get("mode") or "idle"
    local remaining = state:get("remaining_secs")
    if type(remaining) ~= "number" then
        remaining = FOCUS_DURATION_SECS
    end
    return mode, math.floor(remaining)
end

-- Toggle start -> pause -> resume -> restart on widget press (ignore long_press so holding never double-toggles).
deck:on(WIDGET_ID, { concurrency = "drop_if_running" }, function(ctx, event)
    if type(event) == "table" and event.kind == "long_press" then
        return
    end
    local state = ctx:state()
    local ui = ctx:ui()
    local mode, remaining = load_timer_state(state)

    if mode == "running" then
        state:set("mode", "paused")
        local formatted = format_mmss(remaining)
        ui:patch(WIDGET_ID, {
            label = formatted,
            sublabel = "Paused",
            bg_rgb = COLOR_PAUSED,
            fg_rgb = COLOR_TEXT,
            active = false,
        })
        ui:toast("Pomodoro paused (" .. formatted .. " left)", 2000)
        return { mode = "paused", remaining_secs = remaining }
    end

    if mode == "paused" and remaining > 0 then
        state:set("mode", "running")
        local formatted = format_mmss(remaining)
        ui:patch(WIDGET_ID, {
            label = formatted,
            sublabel = "Focusing",
            bg_rgb = COLOR_RUNNING,
            fg_rgb = COLOR_TEXT,
            active = true,
        })
        ui:toast("Pomodoro resumed (" .. formatted .. " left)", 2000)
        return { mode = "running", remaining_secs = remaining }
    end

    -- Start (from idle or done)
    remaining = FOCUS_DURATION_SECS
    state:set("mode", "running")
    state:set("remaining_secs", remaining)
    local formatted = format_mmss(remaining)
    ui:patch(WIDGET_ID, {
        label = formatted,
        sublabel = "Focusing",
        bg_rgb = COLOR_RUNNING,
        fg_rgb = COLOR_TEXT,
        active = true,
    })
    ui:toast("Focus sprint started (25:00)", 2500)
    return { mode = "running", remaining_secs = remaining }
end)

-- Tick once per second while running (idle/paused emits zero wire traffic).
deck:every(1000, { name = "pomodoro_tick" }, function(ctx)
    local state = ctx:state()
    local mode, remaining = load_timer_state(state)
    if mode ~= "running" then
        return
    end

    local ui = ctx:ui()
    remaining = remaining - 1
    if remaining <= 0 then
        state:set("mode", "done")
        state:set("remaining_secs", 0)
        ui:patch(WIDGET_ID, {
            label = "Done!",
            sublabel = "Take 5m",
            bg_rgb = COLOR_DONE,
            fg_rgb = COLOR_TEXT,
            active = false,
        })
        ui:toast("Pomodoro complete! Take a 5-minute break.", 5000)
        return
    end

    state:set("remaining_secs", remaining)
    ui:patch(WIDGET_ID, {
        label = format_mmss(remaining),
        sublabel = "Focusing",
        bg_rgb = COLOR_RUNNING,
        fg_rgb = COLOR_TEXT,
        active = true,
    })
end)
