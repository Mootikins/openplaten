-- Quick Mixer custom meta-widget plugin for OpenPlaten (Lua 5.4 sandbox)
--
-- Registers a reusable `2x1` composite meta-widget template (`quick_mixer`) in the Hub's
-- Meta-Widget Library (`GET /api/v1/meta-widgets`) using `deck:define_widget(...)` and the
-- read-only `ui.*` builders, plus live event handlers for its preset buttons and slider.
--
-- Run with:
--   platen-hub --standalone-preset --scripts-dir scripts

deck:define_widget("quick_mixer", {
    name = "Quick Mixer",
    description = "2x1 audio quick-preset strip with live slider and 25% / 50% / 100% buttons",
    col_span = 2,
    row_span = 1,
    bg_rgb = 0x0F172A,
    fg_rgb = 0xF8FAFC,
}, function(props)
    return ui.col({ gap_px = 6, pad_px = 10 }, {
        ui.row({ gap_px = 6 }, {
            ui.label({ id = "qm_title", text = "QUICK MIXER", font_size = 14, fg_rgb = 0x94A3B8, grow = 1 }),
            ui.label({ id = "qm_level", text = "50%", font_size = 14, fg_rgb = 0x38BDF8 }),
        }),
        ui.slider({
            id = "qm_slider",
            vertical = false,
            value = 500,
            min_value = 0,
            max_value = 1000,
            grow = 1,
            bg_rgb = 0x1E293B,
            fg_rgb = 0x38BDF8,
        }),
        ui.row({ gap_px = 6, h_px = 36 }, {
            ui.button({ id = "qm_25", text = "25%", grow = 1, bg_rgb = 0x1E293B, fg_rgb = 0xF8FAFC, font_size = 14 }),
            ui.button({ id = "qm_50", text = "50%", grow = 1, bg_rgb = 0x1E293B, fg_rgb = 0xF8FAFC, font_size = 14 }),
            ui.button({ id = "qm_100", text = "100%", grow = 1, bg_rgb = 0x2563EB, fg_rgb = 0xF8FAFC, font_size = 14 }),
        }),
    })
end)

local function apply_level(ctx, pct, update_slider)
    local norm = pct / 100.0
    local permille = math.floor(pct * 10)
    local host = ctx:host()
    local ui_ctx = ctx:ui()

    host:volume_set(norm)
    if update_slider then
        ui_ctx:patch("qm_slider", { value = permille })
    end
    ui_ctx:patch("qm_level", { label = string.format("%d%%", pct) })
    return { level_pct = pct }
end

deck:on("qm_25", { concurrency = "drop_if_running" }, function(ctx, event)
    if type(event) == "table" and event.kind == "long_press" then return end
    return apply_level(ctx, 25, true)
end)

deck:on("qm_50", { concurrency = "drop_if_running" }, function(ctx, event)
    if type(event) == "table" and event.kind == "long_press" then return end
    return apply_level(ctx, 50, true)
end)

deck:on("qm_100", { concurrency = "drop_if_running" }, function(ctx, event)
    if type(event) == "table" and event.kind == "long_press" then return end
    return apply_level(ctx, 100, true)
end)

deck:on("qm_slider", { concurrency = "replace_pending" }, function(ctx, args)
    local raw = 500
    if type(args) == "table" and type(args.value) == "number" then
        raw = math.floor(args.value)
    end
    if raw < 0 then raw = 0 end
    if raw > 1000 then raw = 1000 end
    local pct = math.floor((raw + 5) / 10)
    -- Skip self-patching `qm_slider` during user drag so Hub never fights the finger.
    return apply_level(ctx, pct, false)
end)
