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
--   - Handles taps and long-presses on `btn_rex_focus` and `btn_imp_rex_focus`:
--       * Short press with 1 attention pane (or 0 attention and 1 working pane): jumps straight
--         to that pane (zero friction).
--       * Long press, or multiple attention/active panes, or only recent completed panes: opens
--         the `rex_agents_picker` modal (`ui:modal`) prioritized
--         `blocked -> error -> done_unread -> working -> up to 4 recent done_read` (max 12).
--       * Selecting an item invokes `deck:on_modal("rex_agents_picker", ...)`, which focuses the
--         pane (`rex focus -s <sid> <bid>`), switches connected Rex desktop app client(s)
--         (`rex -C <cid> do session.select ...`), marks `done_unread` read (`client.tab.unread`),
--         refreshes `lua:rex.*` bindings, and shows a confirmation toast.
--
-- Enable in `hub-config.json` (`"lua_allowed_exec": ["rex"]`) or CLI:
--   platen hub --scripts-dir scripts --lua-allow-exec rex

local POLL_INTERVAL_MS = 3000
local CLI_TIMEOUT_MS = 1500
local MAX_SESSIONS = 12
local MAX_BLOCKS_PER_SESSION = 32
local MAX_PICKER_ITEMS = 12
local MAX_READ_DONE_ITEMS = 4
local PICKER_MODAL_ID = "rex_agents_picker"
local PICKER_TIMEOUT_MS = 20000
local TERMINAL_CREATOR = "com.superlogical.terminal"

local FOCUS_WIDGET_IDS = { "btn_rex_focus", "btn_imp_rex_focus" }

local BADGE_STYLES = {
    blocked = { badge = "WAIT", accent = 0xF59E0B, fallback = "Waiting for input" },
    error = { badge = "ERR", accent = 0xEF4444, fallback = "Agent error" },
    done_unread = { badge = "NEW", accent = 0x10B981, fallback = "Finished (unread)" },
    working = { badge = "RUN", accent = 0x38BDF8, fallback = "Working..." },
    done_read = { badge = "DONE", accent = 0x64748B, fallback = "Completed" },
}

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
    if type(val) ~= "string" or #val > 64 then
        return false
    end
    if val:sub(1, #prefix) ~= prefix then
        return false
    end
    local rest = val:sub(#prefix + 1)
    return #rest >= 1 and rest:match("^[A-Za-z0-9_%-]+$") ~= nil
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

local function build_snapshot(
    blocked_panes,
    error_panes,
    unread_done_panes,
    working_panes,
    read_done_panes,
    read_done_count
)
    local blocked_count = #blocked_panes
    local error_count = #error_panes
    local unread_done_count = #unread_done_panes
    local working_count = #working_panes
    local attention_count = blocked_count + error_count + unread_done_count
    local read_list = type(read_done_panes) == "table" and read_done_panes or {}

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
        read_done_count = read_done_count or #read_list,
        working_count = working_count,
        attention_count = attention_count,
        waiting_label = waiting_label,
        summary = summary,
        blocked_panes = blocked_panes,
        error_panes = error_panes,
        unread_done_panes = unread_done_panes,
        working_panes = working_panes,
        read_done_panes = read_list,
        attention_panes = attention,
        actionable_panes = actionable,
    }
end

local function build_picker_panes(
    blocked_panes,
    error_panes,
    unread_done_panes,
    working_panes,
    read_done_panes
)
    local ordered = {}
    local seen_blocks = {}

    local function append_list(list, limit)
        if type(list) ~= "table" then
            return
        end
        local added = 0
        for i = 1, #list do
            local p = list[i]
            if type(p) == "table"
                and is_valid_id(p.block_id, "block:")
                and is_valid_id(p.session_id, "session:")
                and not seen_blocks[p.block_id]
            then
                seen_blocks[p.block_id] = true
                ordered[#ordered + 1] = p
                added = added + 1
                if #ordered >= MAX_PICKER_ITEMS or (limit ~= nil and added >= limit) then
                    return
                end
            end
        end
    end

    append_list(blocked_panes)
    if #ordered < MAX_PICKER_ITEMS then append_list(error_panes) end
    if #ordered < MAX_PICKER_ITEMS then append_list(unread_done_panes) end
    if #ordered < MAX_PICKER_ITEMS then append_list(working_panes) end
    if #ordered < MAX_PICKER_ITEMS then append_list(read_done_panes, MAX_READ_DONE_ITEMS) end

    return ordered
end

local function pane_to_modal_item(pane)
    local style = BADGE_STYLES[pane.state] or BADGE_STYLES.done_read
    local app = sanitize_ascii(pane.app or "agent", 28)
    if app == "" then
        app = "agent"
    end
    local sess_label = sanitize_ascii(pane.session_label or "", 30)
    local label = app
    if sess_label ~= "" then
        label = sanitize_ascii(string.format("%s (%s)", app, sess_label), 64)
    end

    local sub_raw = nil
    if type(pane.msg) == "string" and pane.msg ~= "" then
        sub_raw = pane.msg
    elseif type(pane.title) == "string" and pane.title ~= "" then
        sub_raw = pane.title
    elseif type(pane.kind) == "string" and pane.kind ~= "" then
        sub_raw = pane.kind
    else
        sub_raw = style.fallback
    end
    local sublabel = sanitize_ascii(sub_raw, 96)
    if sublabel == "" then
        sublabel = style.fallback
    end

    return {
        id = pane.block_id,
        label = label,
        sublabel = sublabel,
        badge = style.badge,
        accent = style.accent,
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
    local all_read_done_panes = {}

    local s_limit = math.min(#sessions, MAX_SESSIONS)
    for si = 1, s_limit do
        local sess = sessions[si]
        local sid = type(sess) == "table" and sess.session_id or nil
        local sess_label = (type(sess) == "table" and type(sess.label) == "string")
            and sanitize_ascii(sess.label, 32) or ""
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
                        local title = sanitize_ascii(rec.title or "", 96)
                        local msg = sanitize_ascii(rec.msg or "", 96)
                        local updated_at = type(rec.updated_at) == "string" and rec.updated_at or ""
                        local rec_key = make_record_key(bid, rec.id)
                        active_keys[rec_key] = true

                        local pane = {
                            session_id = sid,
                            session_label = sess_label ~= "" and sess_label or nil,
                            window_id = wid,
                            block_id = bid,
                            record_key = rec_key,
                            updated_at = updated_at,
                            state = rec_state,
                            app = app,
                            kind = kind ~= "" and kind or nil,
                            title = title ~= "" and title or nil,
                            msg = msg ~= "" and msg or nil,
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
                                pane.state = "done_read"
                                all_read_done_panes[#all_read_done_panes + 1] = pane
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
                                    pane.state = "done_read"
                                    all_read_done_panes[#all_read_done_panes + 1] = pane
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

    -- M1: Reload `read_acks` AFTER the last `ctx:exec` yield so an in-flight poll can never
    -- resurrect a pane that `focus_pane` marked read while polling was suspended.
    local latest_read_acks = load_table(state, "read_acks")
    local filtered_unread = {}
    for i = 1, #unread_done_panes do
        local p = unread_done_panes[i]
        if latest_read_acks[p.record_key] == p.updated_at then
            p.state = "done_read"
            seen_done_ts[p.record_key] = p.updated_at
            unread_done[p.record_key] = nil
            all_read_done_panes[#all_read_done_panes + 1] = p
        else
            filtered_unread[#filtered_unread + 1] = p
        end
    end
    unread_done_panes = filtered_unread

    -- Keep up to MAX_READ_DONE_ITEMS most recent read `done` panes for the picker modal.
    table.sort(all_read_done_panes, function(a, b)
        local ta = type(a.updated_at) == "string" and a.updated_at or ""
        local tb = type(b.updated_at) == "string" and b.updated_at or ""
        return ta > tb
    end)
    local recent_read_done = {}
    local r_limit = math.min(#all_read_done_panes, MAX_READ_DONE_ITEMS)
    for i = 1, r_limit do
        recent_read_done[#recent_read_done + 1] = all_read_done_panes[i]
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
        recent_read_done,
        #all_read_done_panes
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
        state:set("rex_online", false)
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

    state:set("rex_online", true)
    state:set("blocked_panes", snapshot.blocked_panes)
    state:set("error_panes", snapshot.error_panes)
    state:set("unread_done_panes", snapshot.unread_done_panes)
    state:set("working_panes", snapshot.working_panes)
    state:set("read_done_panes", snapshot.read_done_panes)
    state:set("attention_panes", snapshot.attention_panes)
    state:set("actionable_panes", snapshot.actionable_panes)
    state:set("last_label", snapshot.waiting_label)

    publish_rex_bindings(ui, snapshot)
end)

local function focus_pane(ctx, state, ui, pane)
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

    -- 3) If this pane was `done_unread`, mark it read immediately (including `read_acks`
    -- so any concurrent in-flight poll cannot resurrect it to `NEW`) and refresh deck UI.
    if pane.state == "done_unread" and type(pane.record_key) == "string" then
        local read_acks = load_table(state, "read_acks")
        local seen_done_ts = load_table(state, "seen_done_ts")
        local unread_done = load_table(state, "unread_done")
        read_acks[pane.record_key] = pane.updated_at or ""
        seen_done_ts[pane.record_key] = pane.updated_at or ""
        unread_done[pane.record_key] = nil
        state:set("read_acks", read_acks)
        state:set("seen_done_ts", seen_done_ts)
        state:set("unread_done", unread_done)

        local remaining_unread = {}
        local prev_unread = load_table(state, "unread_done_panes")
        for i = 1, #prev_unread do
            if prev_unread[i].record_key ~= pane.record_key then
                remaining_unread[#remaining_unread + 1] = prev_unread[i]
            end
        end

        local read_done_panes = load_table(state, "read_done_panes")
        local updated_read = {}
        local read_copy = {
            session_id = pane.session_id,
            session_label = pane.session_label,
            window_id = pane.window_id,
            block_id = pane.block_id,
            record_key = pane.record_key,
            updated_at = pane.updated_at,
            state = "done_read",
            app = pane.app,
            kind = pane.kind,
            title = pane.title,
            msg = pane.msg,
        }
        updated_read[1] = read_copy
        for i = 1, #read_done_panes do
            if read_done_panes[i].record_key ~= pane.record_key
                and #updated_read < MAX_READ_DONE_ITEMS
            then
                updated_read[#updated_read + 1] = read_done_panes[i]
            end
        end

        local snap = build_snapshot(
            load_table(state, "blocked_panes"),
            load_table(state, "error_panes"),
            remaining_unread,
            load_table(state, "working_panes"),
            updated_read,
            #updated_read
        )
        state:set("unread_done_panes", snap.unread_done_panes)
        state:set("read_done_panes", snap.read_done_panes)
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

local function count_unique_blocks(list)
    if type(list) ~= "table" then
        return 0
    end
    local seen = {}
    local count = 0
    for i = 1, #list do
        local p = list[i]
        if type(p) == "table" and is_valid_id(p.block_id, "block:") and not seen[p.block_id] then
            seen[p.block_id] = true
            count = count + 1
        end
    end
    return count
end

local function find_pane_by_block_id(state, block_id)
    -- M2: Always prefer live polled pane lists over the stale `picker_panes` snapshot.
    local lists = {
        load_table(state, "blocked_panes"),
        load_table(state, "error_panes"),
        load_table(state, "unread_done_panes"),
        load_table(state, "working_panes"),
        load_table(state, "read_done_panes"),
        load_table(state, "picker_panes"),
    }
    for li = 1, #lists do
        local list = lists[li]
        for i = 1, #list do
            if type(list[i]) == "table" and list[i].block_id == block_id then
                return list[i]
            end
        end
    end
    return nil
end

-- Focus single urgent block directly on short_click, or pop picker modal on long_press / multiple blocks
local function handle_focus_tap(ctx, event)
    local state = ctx:state()
    local ui = ctx:ui()

    -- M7: Do not open stale cached panes when Rex is known offline.
    if state:get("rex_online") == false then
        ui:toast("Rex offline", 2000)
        return { focused = false, offline = true }
    end

    local blocked = load_table(state, "blocked_panes")
    local errored = load_table(state, "error_panes")
    local unread = load_table(state, "unread_done_panes")
    local working = load_table(state, "working_panes")
    local read_done = load_table(state, "read_done_panes")

    local snap = build_snapshot(blocked, errored, unread, working, read_done, #read_done)
    local attention = snap.attention_panes
    local picker_panes = build_picker_panes(blocked, errored, unread, working, read_done)

    if #picker_panes == 0 then
        ui:toast("All Rex agents idle", 2000)
        return { focused = false }
    end

    local meta = ctx:meta()
    local event_kind = (type(event) == "table" and event.kind)
        or (type(meta) == "table" and meta.event_kind)
        or "short_click"
    local is_long_press = (event_kind == "long_press")

    -- L2: Decide direct jump vs picker by counting UNIQUE block_ids.
    local attention_blocks = count_unique_blocks(attention)
    local working_blocks = count_unique_blocks(working)
    if not is_long_press then
        if attention_blocks == 1 then
            return focus_pane(ctx, state, ui, attention[1])
        elseif attention_blocks == 0 and working_blocks == 1 then
            return focus_pane(ctx, state, ui, working[1])
        end
    end

    state:set("picker_panes", picker_panes)

    local items = {}
    for i = 1, #picker_panes do
        items[#items + 1] = pane_to_modal_item(picker_panes[i])
    end

    local subtitle = (#attention > 0 or #working > 0)
        and snap.summary
        or string.format("%d recent completed", #items)

    local ok, err = ui:modal({
        id = PICKER_MODAL_ID,
        title = "Rex Agents",
        subtitle = sanitize_ascii(subtitle, 96),
        timeout_ms = PICKER_TIMEOUT_MS,
        items = items,
    })
    if not ok then
        -- M3/M4 fallback: older firmware without CAP_OVERLAY_MODAL (or offline deck) cycles candidates.
        local cursor = state:get("focus_cursor")
        if type(cursor) ~= "number" then
            cursor = 0
        end
        local idx = (math.floor(cursor) % #picker_panes) + 1
        state:set("focus_cursor", cursor + 1)
        local fallback_res = focus_pane(ctx, state, ui, picker_panes[idx])
        fallback_res.modal_fallback = true
        fallback_res.modal_error = err and err.message or "unknown"
        return fallback_res
    end
    return { modal_opened = true, count = #items }
end

deck:on_modal(PICKER_MODAL_ID, { concurrency = "drop_if_running" }, function(ctx, sel)
    local state = ctx:state()
    local ui = ctx:ui()

    local block_id = type(sel) == "table" and (sel.id or sel.item_id) or nil
    if not is_valid_id(block_id, "block:") then
        ui:toast("Invalid Rex selection", 2000)
        return { focused = false }
    end

    local pane = find_pane_by_block_id(state, block_id)
    if not pane then
        ui:toast("Rex pane no longer available", 2000)
        return { focused = false }
    end

    return focus_pane(ctx, state, ui, pane)
end)

for i = 1, #FOCUS_WIDGET_IDS do
    deck:on(
        FOCUS_WIDGET_IDS[i],
        { concurrency = "drop_if_running", events = { "short_click", "long_press" } },
        handle_focus_tap
    )
end
