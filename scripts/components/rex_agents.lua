-- Userspace Rex Terminal Agent Monitor plugin for OpenPlaten (Lua 5.4)
--
-- Pure userspace example showing how third-party integrations live in `scripts/`
-- rather than inside the Rust `openplaten-hub` core:
--   - Uses allowlisted `ctx:exec("rex", ...)` + `json.decode(...)` to poll Rex
--     terminal panes' `program_status` every 3 seconds.
--   - Publishes live values to generic `lua:*` bindings:
--       `lua:rex.waiting_active`  (bool: true when >= 1 agent is blocked/waiting)
--       `lua:rex.waiting_label`   (string: e.g. "1 waiting: codex" / "1 working" / "All clear")
--       `lua:rex.summary`         (string: e.g. "1 wait, 1 run, 2 done")
--       `lua:rex.waiting_count`   (int + string count of blocked agents)
--   - Handles taps on `btn_rex_focus` and `btn_imp_rex_focus` to focus the next
--     waiting (or actionable) agent pane in Rex and show a deck toast.
--
-- Enable in `hub-config.json` (`"lua_allowed_exec": ["rex"]`) or CLI:
--   platen-hub --scripts-dir scripts --lua-allow-exec rex

local POLL_INTERVAL_MS = 3000
local CLI_TIMEOUT_MS = 1200
local MAX_SESSIONS = 12
local MAX_BLOCKS_PER_SESSION = 24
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

local function poll_rex_panes(ctx)
    local ls_data, ls_err = exec_rex_json(ctx, { "ls", "--json" })
    if not ls_data then
        return nil, ls_err
    end

    local sessions = type(ls_data.sessions) == "table" and ls_data.sessions or {}
    local blocked_panes = {}
    local working_panes = {}
    local done_panes = {}
    local error_count = 0

    local s_limit = math.min(#sessions, MAX_SESSIONS)
    for si = 1, s_limit do
        local sid = type(sessions[si]) == "table" and sessions[si].session_id or nil
        if is_valid_id(sid, "session:") then
            local blk_data = exec_rex_json(ctx, { "block", "ls", "-s", sid, "--json" })
            local blocks = (type(blk_data) == "table" and type(blk_data.blocks) == "table")
                and blk_data.blocks or {}
            local b_limit = math.min(#blocks, MAX_BLOCKS_PER_SESSION)
            for bi = 1, b_limit do
                local blk = blocks[bi]
                if type(blk) == "table"
                    and blk.creator_name == TERMINAL_CREATOR
                    and is_valid_id(blk.block_id, "block:")
                then
                    local bid = blk.block_id
                    local st_data = exec_rex_json(
                        ctx,
                        { "block", "call", "-s", sid, "-b", bid, "program_status" }
                    )
                    local records = (type(st_data) == "table" and type(st_data.records) == "table")
                        and st_data.records or {}
                    for ri = 1, #records do
                        local rec = records[ri]
                        if type(rec) == "table" and type(rec.state) == "string" then
                            local state = rec.state:lower():gsub("^%s+", ""):gsub("%s+$", "")
                            local app = sanitize_ascii(rec.effective_app or rec.app or "agent", 24)
                            if app == "" then
                                app = "agent"
                            end
                            local kind = sanitize_ascii(rec.kind or "", 24)
                            local pane = {
                                session_id = sid,
                                block_id = bid,
                                state = state,
                                app = app,
                                kind = kind ~= "" and kind or nil,
                            }
                            if state == "blocked" then
                                blocked_panes[#blocked_panes + 1] = pane
                            elseif state == "working" then
                                working_panes[#working_panes + 1] = pane
                            elseif state == "done" then
                                done_panes[#done_panes + 1] = pane
                            elseif state == "error" then
                                error_count = error_count + 1
                            end
                        end
                    end
                end
            end
        end
    end

    local blocked_count = #blocked_panes
    local working_count = #working_panes
    local done_count = #done_panes

    local waiting_label
    if blocked_count > 0 then
        local apps = {}
        local seen = {}
        for i = 1, blocked_count do
            local a = blocked_panes[i].app
            if not seen[a] then
                seen[a] = true
                apps[#apps + 1] = a
                if #apps >= 3 then
                    break
                end
            end
        end
        waiting_label = sanitize_ascii(
            string.format("%d waiting: %s", blocked_count, table.concat(apps, ", ")),
            48
        )
    elseif working_count > 0 then
        waiting_label = string.format("%d working", working_count)
    elseif done_count > 0 then
        waiting_label = string.format("%d done", done_count)
    elseif error_count > 0 then
        waiting_label = string.format("%d error", error_count)
    else
        waiting_label = "All clear"
    end

    local summary = string.format("%d wait, %d run, %d done", blocked_count, working_count, done_count)

    local actionable = {}
    for i = 1, #blocked_panes do actionable[#actionable + 1] = blocked_panes[i] end
    for i = 1, #done_panes do actionable[#actionable + 1] = done_panes[i] end
    for i = 1, #working_panes do actionable[#actionable + 1] = working_panes[i] end

    return {
        blocked_count = blocked_count,
        waiting_label = waiting_label,
        summary = summary,
        blocked_panes = blocked_panes,
        actionable_panes = actionable,
    }, nil
end

local function publish_rex_bindings(ui, snapshot)
    local is_waiting = snapshot.blocked_count > 0
    ui:patch("lua:rex.waiting_active", { active = is_waiting })
    ui:patch("lua:rex.waiting_label", { label = snapshot.waiting_label })
    ui:patch("lua:rex.summary", { label = snapshot.summary })
    ui:patch("lua:rex.waiting_count", {
        label = tostring(snapshot.blocked_count),
        value = snapshot.blocked_count,
    })
end

-- Periodic Rex status poll (userspace Lua timer)
deck:every(POLL_INTERVAL_MS, { name = "rex_agents_poll" }, function(ctx)
    local state = ctx:state()
    local ui = ctx:ui()

    local snapshot, err = poll_rex_panes(ctx)
    if not snapshot then
        local status_label = (err and err.code == "permission_denied")
            and "Allow 'rex' exec"
            or "Rex offline"
        if state:get("last_label") ~= status_label then
            state:set("last_label", status_label)
            ui:patch("lua:rex.waiting_active", { active = false })
            ui:patch("lua:rex.waiting_label", { label = status_label })
            ui:patch("lua:rex.summary", { label = "0 wait, 0 run, 0 done" })
        end
        return
    end

    state:set("blocked_panes", snapshot.blocked_panes)
    state:set("actionable_panes", snapshot.actionable_panes)
    state:set("last_label", snapshot.waiting_label)

    publish_rex_bindings(ui, snapshot)
end)

-- Focus next waiting/actionable Rex agent pane on button tap
local function handle_focus_tap(ctx)
    local state = ctx:state()
    local ui = ctx:ui()

    local blocked = state:get("blocked_panes")
    local actionable = state:get("actionable_panes")
    local candidates = (type(blocked) == "table" and #blocked > 0) and blocked or actionable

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

    local res, err = ctx:exec(
        "rex",
        { "--autostart=false", "focus", "-s", pane.session_id, pane.block_id },
        { timeout_ms = CLI_TIMEOUT_MS }
    )
    if err ~= nil or not res or not res.ok then
        ui:toast("Rex focus failed", 2000)
        return { focused = false }
    end

    local detail = pane.kind or pane.state or "active"
    local msg = sanitize_ascii(string.format("Focused %s (%s)", pane.app or "agent", detail), 64)
    ui:toast(msg, 2500)
    return { focused = true, block_id = pane.block_id, app = pane.app }
end

for i = 1, #FOCUS_WIDGET_IDS do
    deck:on(FOCUS_WIDGET_IDS[i], { concurrency = "drop_if_running" }, handle_focus_tap)
end
