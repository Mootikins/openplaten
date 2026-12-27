-- Userspace Rex Terminal Agent Monitor plugin for OpenPlaten (Lua 5.4)
--
-- Pure userspace integration in `scripts/components/rex_agents.lua`:
--   - Polls Rex sessions/windows (`rex window ls -s <sid> --json`) and terminal
--     `program_status` (OSC 7501) every 3 seconds via allowlisted `ctx:exec("rex", ...)`.
--   - Distinguishes newly finished (`done_unread` / "new") panes from stale/already-seen
--     (`done_read`) panes by tracking each record's `(block_id, record_id, updated_at)`:
--       * Panes already in `done` when the Hub starts are seeded as `done_read` (never
--         counted as unread notifications).
--       * Any pane that transitions into `done` (or updates its `done` timestamp) after
--         startup becomes `done_unread` until you jump to it from Platen, switch focus
--         to it in Rex, or it starts a new task (`working`/`blocked`/`idle`).
--   - Publishes live values to generic `lua:*` bindings:
--       `lua:rex.waiting_active`  (bool: true when >= 1 agent is blocked, errored, or new-done)
--       `lua:rex.waiting_label`   (string: e.g. "1 waiting: codex" / "1 new done: agy" / "2 working" / "All clear")
--       `lua:rex.summary`         (string: e.g. "0 wait, 2 run, 1 new")
--       `lua:rex.waiting_count`   (int + string count of attention-needing panes)
--   - Handles taps on `btn_rex_focus` and `btn_imp_rex_focus`:
--       1. Focuses the target pane inside its session (`rex focus -s <sid> <bid>`).
--       2. Instructs connected Rex desktop app client(s) (`info.kind == "app"`) to switch
--          directly to that session and tab (`rex -C <cid> do session.select ...`).
--       3. If the target was `done_unread`, marks it read both in Lua state and in Rex
--          (`client.tab.unread unread=false`) and immediately refreshes the deck labels.
--
-- Enable in `hub-config.json` (`"lua_allowed_exec": ["rex"]`) or CLI:
--   platen hub --scripts-dir scripts --lua-allow-exec rex

local POLL_INTERVAL_MS = 3000
local CLI_TIMEOUT_MS = 1500
local MAX_SESSIONS = 12
local MAX_BLOCKS_PER_SESSION = 32
local TERMINAL_CREATOR = "com.superlogical.terminal"

local FOCUS_WIDGET_IDS = { "btn_rex_focus", "btn_imp_rex_focus" }

local function sanitize_ascii(raw, max_len)
    if type(raw) ~= "string" then
        return ""
    end
    local cleaned = raw:gsub("[^%g ]", ""):gsub("^%s+", ""):gsub("%s+$", "")
    if #cleaned > max_len then
        cleaned = cleaned:sub(1, max_len):gsub("%s+$", "")
    end
    return cleaned
end

local function is_valid_id(val, prefix)
    if type(val) ~= "string" then
        return false
    end
    if val:sub(1, #prefix) ~= prefix then
        return false
    end
    local rest = val:sub(#prefix + 1)
    return #rest >= 1 and #rest <= 64 and rest:match("^[A-Za-z0-9_%-]+$") ~= nil
end

local function exec_rex_json(ctx, args)
    local full_args = { "--autostart=false" }
    for i = 1, #args do
        full_args[#full_args + 1] = args[i]
    end
    local res, err = ctx:exec("rex", full_args, { timeout_ms = CLI_TIMEOUT_MS })
    if err ~= nil then
        return nil, err
    end
    if not res or not res.ok or type(res.stdout) ~= "string" then
        return nil, { code = "exec_failed", message = "rex returned non-zero exit status" }
    end
    local decoded, dec_err = json.decode(res.stdout)
    if dec_err ~= nil or type(decoded) ~= "table" then
        return nil, { code = "json_error", message = tostring(dec_err) }
    end
    return decoded, nil
end

local function exec_rex_ok(ctx, args)
    local full_args = { "--autostart=false" }
    for i = 1, #args do
        full_args[#full_args + 1] = args[i]
    end
    local res, err = ctx:exec("rex", full_args, { timeout_ms = CLI_TIMEOUT_MS })
    if err ~= nil or not res or not res.ok then
        return false, err
    end
    return true, nil
end

local function load_table(state, key)
    local v = state:get(key)
    if type(v) == "table" then
        return v
    end
    return {}
end

local function make_record_key(block_id, rec_id)
    if type(rec_id) == "string" and rec_id ~= "" then
        return block_id .. "#" .. rec_id
    end
    return block_id .. "#root"
end

local function summarize_apps(panes)
    local apps = {}
    local seen = {}
    for i = 1, #panes do
        local a = panes[i].app or "agent"
        if not seen[a] then
            seen[a] = true
            apps[#apps + 1] = a
            if #apps >= 3 then
                break
            end
        end
    end
    return table.concat(apps, ", ")
end

local function build_snapshot(blocked_panes, error_panes, unread_done_panes, working_panes, read_done_count)
    local blocked_count = #blocked_panes
    local error_count = #error_panes
    local unread_done_count = #unread_done_panes
    local working_count = #working_panes
    local attention_count = blocked_count + error_count + unread_done_count

    local waiting_label
    if blocked_count > 0 then
        waiting_label = sanitize_ascii(
            string.format("%d waiting: %s", blocked_count, summarize_apps(blocked_panes)),
            48
        )
    elseif error_count > 0 then
        waiting_label = sanitize_ascii(
            string.format("%d error: %s", error_count, summarize_apps(error_panes)),
            48
        )
    elseif unread_done_count > 0 then
        waiting_label = sanitize_ascii(
            string.format("%d new done: %s", unread_done_count, summarize_apps(unread_done_panes)),
            48
        )
    elseif working_count > 0 then
        waiting_label = string.format("%d working", working_count)
    else
        waiting_label = "All clear"
    end

    local summary
    if error_count > 0 then
        summary = string.format(
            "%d wait, %d err, %d new",
            blocked_count,
            error_count,
            unread_done_count
        )
    else
        summary = string.format(
            "%d wait, %d run, %d new",
            blocked_count,
            working_count,
            unread_done_count
        )
    end

    local attention = {}
    for i = 1, #blocked_panes do attention[#attention + 1] = blocked_panes[i] end
    for i = 1, #error_panes do attention[#attention + 1] = error_panes[i] end
    for i = 1, #unread_done_panes do attention[#attention + 1] = unread_done_panes[i] end

    local actionable = {}
    for i = 1, #attention do actionable[#actionable + 1] = attention[i] end
    for i = 1, #working_panes do actionable[#actionable + 1] = working_panes[i] end

    return {
        blocked_count = blocked_count,
        error_count = error_count,
        unread_done_count = unread_done_count,
        read_done_count = read_done_count or 0,
        working_count = working_count,
        attention_count = attention_count,
        waiting_label = waiting_label,
        summary = summary,
        blocked_panes = blocked_panes,
        error_panes = error_panes,
        unread_done_panes = unread_done_panes,
        working_panes = working_panes,
        attention_panes = attention,
        actionable_panes = actionable,
    }
end

local function publish_rex_bindings(ui, snapshot)
    local needs_attention = snapshot.attention_count > 0
    ui:patch("lua:rex.waiting_active", { active = needs_attention })
    ui:patch("lua:rex.waiting_label", { label = snapshot.waiting_label })
    ui:patch("lua:rex.summary", { label = snapshot.summary })
    ui:patch("lua:rex.waiting_count", {
        label = tostring(snapshot.attention_count),
        value = snapshot.attention_count,
    })
end

local function collect_session_terminal_blocks(view_data)
    local result = {}
    local seen = {}
    local windows = (type(view_data) == "table" and type(view_data.windows) == "table")
        and view_data.windows or {}
    local active_win = type(view_data) == "table" and view_data.active_window_id or nil
    local active_focused_block = nil

    for wi = 1, #windows do
        local win = windows[wi]
        if type(win) == "table" and is_valid_id(win.window_id, "window:") then
            local wid = win.window_id
            if wid == active_win and is_valid_id(win.focused_block_id, "block:") then
                active_focused_block = win.focused_block_id
            end
            local layers = type(win.layers) == "table" and win.layers or {}
            for li = 1, #layers do
                local blocks = (type(layers[li]) == "table" and type(layers[li].blocks) == "table")
                    and layers[li].blocks or {}
                for bi = 1, #blocks do
                    local blk = blocks[bi]
                    if type(blk) == "table"
                        and blk.creator_name == TERMINAL_CREATOR
                        and is_valid_id(blk.block_id, "block:")
                        and not seen[blk.block_id]
                    then
                        seen[blk.block_id] = true
                        result[#result + 1] = {
                            block_id = blk.block_id,
                            window_id = wid,
                            is_session_focused = (wid == active_win and blk.block_id == win.focused_block_id),
                        }
                        if #result >= MAX_BLOCKS_PER_SESSION then
                            return result, active_win, active_focused_block
                        end
                    end
                end
            end
        end
    end

    return result, active_win, active_focused_block
end

local function poll_rex_panes(ctx, state)
    local ls_data, ls_err = exec_rex_json(ctx, { "ls", "--json" })
    if not ls_data then
        return nil, ls_err
    end

    local initialized = state:get("baseline_ready") == true
    local seen_done_ts = load_table(state, "seen_done_ts")
    local unread_done = load_table(state, "unread_done")
    local prev_focus = load_table(state, "prev_focus")
    local next_focus = {}
    local active_keys = {}

    local sessions = type(ls_data.sessions) == "table" and ls_data.sessions or {}
    local blocked_panes = {}
    local error_panes = {}
    local unread_done_panes = {}
    local working_panes = {}
    local read_done_count = 0

    local s_limit = math.min(#sessions, MAX_SESSIONS)
    for si = 1, s_limit do
        local sess = sessions[si]
        local sid = type(sess) == "table" and sess.session_id or nil
        if is_valid_id(sid, "session:") then
            local view_data = exec_rex_json(ctx, { "window", "ls", "-s", sid, "--json" })
            local term_blocks, active_win, active_focused_block =
                collect_session_terminal_blocks(view_data)

            local focus_sig = tostring(active_win or "") .. "|" .. tostring(active_focused_block or "")
            local focus_changed = initialized
                and prev_focus[sid] ~= nil
                and prev_focus[sid] ~= focus_sig
            next_focus[sid] = focus_sig

            for bi = 1, #term_blocks do
                local tb = term_blocks[bi]
                local bid = tb.block_id
                local wid = tb.window_id
                local st_data = exec_rex_json(
                    ctx,
                    { "block", "call", "-s", sid, "-b", bid, "program_status" }
                )
                local records = (type(st_data) == "table" and type(st_data.records) == "table")
                    and st_data.records or {}
                for ri = 1, #records do
                    local rec = records[ri]
                    if type(rec) == "table" and type(rec.state) == "string" then
                        local rec_state = rec.state:lower():gsub("^%s+", ""):gsub("%s+$", "")
                        local app = sanitize_ascii(rec.effective_app or rec.app or "agent", 24)
                        if app == "" then
                            app = "agent"
                        end
                        local kind = sanitize_ascii(rec.kind or "", 24)
                        local updated_at = type(rec.updated_at) == "string" and rec.updated_at or ""
                        local rec_key = make_record_key(bid, rec.id)
                        active_keys[rec_key] = true

                        local pane = {
                            session_id = sid,
                            window_id = wid,
                            block_id = bid,
                            record_key = rec_key,
                            updated_at = updated_at,
                            state = rec_state,
                            app = app,
                            kind = kind ~= "" and kind or nil,
                        }

                        if rec_state == "blocked" then
                            unread_done[rec_key] = nil
                            blocked_panes[#blocked_panes + 1] = pane
                        elseif rec_state == "error" then
                            unread_done[rec_key] = nil
                            error_panes[#error_panes + 1] = pane
                        elseif rec_state == "working" then
                            unread_done[rec_key] = nil
                            working_panes[#working_panes + 1] = pane
                        elseif rec_state == "done" then
                            if not initialized then
                                -- Seed pre-existing `done` records as already read at startup
                                seen_done_ts[rec_key] = updated_at
                                unread_done[rec_key] = nil
                                read_done_count = read_done_count + 1
                            else
                                if seen_done_ts[rec_key] ~= updated_at then
                                    unread_done[rec_key] = updated_at
                                end
                                -- If user switched focus directly to this pane after it finished, mark read
                                if unread_done[rec_key] ~= nil
                                    and focus_changed
                                    and tb.is_session_focused
                                then
                                    seen_done_ts[rec_key] = updated_at
                                    unread_done[rec_key] = nil
                                end
                                if unread_done[rec_key] ~= nil then
                                    pane.state = "done_unread"
                                    unread_done_panes[#unread_done_panes + 1] = pane
                                else
                                    read_done_count = read_done_count + 1
                                end
                            end
                        else
                            unread_done[rec_key] = nil
                        end
                    end
                end
            end
        end
    end

    -- Prune stale unread entries for closed blocks / cleared records
    for k, _ in pairs(unread_done) do
        if not active_keys[k] then
            unread_done[k] = nil
        end
    end

    state:set("baseline_ready", true)
    state:set("seen_done_ts", seen_done_ts)
    state:set("unread_done", unread_done)
    state:set("prev_focus", next_focus)

    return build_snapshot(
        blocked_panes,
        error_panes,
        unread_done_panes,
        working_panes,
        read_done_count
    ), nil
end

local function find_desktop_app_clients(ctx)
    local data = exec_rex_json(ctx, { "client", "ls", "--json" })
    local clients = (type(data) == "table" and type(data.clients) == "table") and data.clients or {}
    local preferred = {}
    local fallback = {}

    for i = 1, #clients do
        local c = clients[i]
        local cid = type(c) == "table" and c.client_id or nil
        local info = type(c) == "table" and type(c.info) == "table" and c.info or nil
        if is_valid_id(cid, "client:") and info and info.kind == "app" then
            local name = type(info.name) == "string" and info.name:lower() or ""
            local platform = type(info.platform) == "string" and info.platform:lower() or ""
            if name:find("rex%-win32") or name:find("rex%-mac") or platform == "windows" or platform == "macos" then
                preferred[#preferred + 1] = cid
            else
                fallback[#fallback + 1] = cid
            end
        end
    end

    return (#preferred > 0) and preferred or fallback
end

-- Periodic Rex status poll (userspace Lua timer)
deck:every(POLL_INTERVAL_MS, { name = "rex_agents_poll" }, function(ctx)
    local state = ctx:state()
    local ui = ctx:ui()

    local snapshot, err = poll_rex_panes(ctx, state)
    if not snapshot then
        local status_label = (err and err.code == "permission_denied")
            and "Allow 'rex' exec"
            or "Rex offline"
        if state:get("last_label") ~= status_label then
            state:set("last_label", status_label)
            ui:patch("lua:rex.waiting_active", { active = false })
            ui:patch("lua:rex.waiting_label", { label = status_label })
            ui:patch("lua:rex.summary", { label = "0 wait, 0 run, 0 new" })
            ui:patch("lua:rex.waiting_count", { label = "0", value = 0 })
        end
        return
    end

    state:set("blocked_panes", snapshot.blocked_panes)
    state:set("error_panes", snapshot.error_panes)
    state:set("unread_done_panes", snapshot.unread_done_panes)
    state:set("working_panes", snapshot.working_panes)
    state:set("attention_panes", snapshot.attention_panes)
    state:set("actionable_panes", snapshot.actionable_panes)
    state:set("last_label", snapshot.waiting_label)

    publish_rex_bindings(ui, snapshot)
end)

-- Focus next attention-needing (or working) Rex agent pane on button tap
local function handle_focus_tap(ctx)
    local state = ctx:state()
    local ui = ctx:ui()

    local attention = state:get("attention_panes")
    local actionable = state:get("actionable_panes")
    local candidates = (type(attention) == "table" and #attention > 0) and attention or actionable

    if type(candidates) ~= "table" or #candidates == 0 then
        ui:toast("All Rex agents idle", 2000)
        return { focused = false }
    end

    local cursor = state:get("focus_cursor")
    if type(cursor) ~= "number" then
        cursor = 0
    end
    local idx = (math.floor(cursor) % #candidates) + 1
    state:set("focus_cursor", cursor + 1)

    local pane = candidates[idx]
    if type(pane) ~= "table"
        or not is_valid_id(pane.block_id, "block:")
        or not is_valid_id(pane.session_id, "session:")
    then
        ui:toast("Invalid Rex pane target", 2000)
        return { focused = false }
    end

    -- 1) Focus the exact split pane & activate its window inside the target session.
    local focused_server = exec_rex_ok(ctx, { "focus", "-s", pane.session_id, pane.block_id })

    -- 2) Instruct the connected Rex desktop app client(s) to switch to that session + tab.
    local app_clients = find_desktop_app_clients(ctx)
    local switched_client = false
    local select_payload = { session_id = pane.session_id }
    if is_valid_id(pane.window_id, "window:") then
        select_payload.window_id = pane.window_id
    end
    local select_json = json.encode(select_payload)

    for i = 1, #app_clients do
        local cid = app_clients[i]
        local ok = exec_rex_ok(ctx, { "-C", cid, "do", "session.select", "--args", select_json })
        if ok then
            switched_client = true
            -- Re-assert pane focus after session/tab switch in case the client restored another split.
            exec_rex_ok(ctx, { "focus", "-s", pane.session_id, pane.block_id })
            if pane.state == "done_unread" then
                local read_payload = { block_id = pane.block_id, unread = false }
                if is_valid_id(pane.window_id, "window:") then
                    read_payload.window_id = pane.window_id
                end
                exec_rex_ok(
                    ctx,
                    { "-C", cid, "do", "client.tab.unread", "--args", json.encode(read_payload) }
                )
            end
        end
    end

    if not focused_server and not switched_client then
        ui:toast("Rex focus failed", 2000)
        return { focused = false }
    end

    -- 3) If this pane was `done_unread`, mark it read immediately and refresh the deck UI.
    if pane.state == "done_unread" and type(pane.record_key) == "string" then
        local seen_done_ts = load_table(state, "seen_done_ts")
        local unread_done = load_table(state, "unread_done")
        seen_done_ts[pane.record_key] = pane.updated_at or ""
        unread_done[pane.record_key] = nil
        state:set("seen_done_ts", seen_done_ts)
        state:set("unread_done", unread_done)

        local remaining_unread = {}
        local prev_unread = load_table(state, "unread_done_panes")
        for i = 1, #prev_unread do
            if prev_unread[i].record_key ~= pane.record_key then
                remaining_unread[#remaining_unread + 1] = prev_unread[i]
            end
        end
        local snap = build_snapshot(
            load_table(state, "blocked_panes"),
            load_table(state, "error_panes"),
            remaining_unread,
            load_table(state, "working_panes"),
            0
        )
        state:set("unread_done_panes", snap.unread_done_panes)
        state:set("attention_panes", snap.attention_panes)
        state:set("actionable_panes", snap.actionable_panes)
        state:set("last_label", snap.waiting_label)
        publish_rex_bindings(ui, snap)
    end

    local detail = pane.kind
        or (pane.state == "done_unread" and "done - new" or pane.state)
        or "active"
    local msg = sanitize_ascii(string.format("Focused %s (%s)", pane.app or "agent", detail), 64)
    ui:toast(msg, 2500)
    return {
        focused = true,
        switched_client = switched_client,
        session_id = pane.session_id,
        window_id = pane.window_id,
        block_id = pane.block_id,
        app = pane.app,
    }
end

for i = 1, #FOCUS_WIDGET_IDS do
    deck:on(FOCUS_WIDGET_IDS[i], { concurrency = "drop_if_running" }, handle_focus_tap)
end
