-- High-Resolution Album Art Upgrader for OpenPlaten (Lua 5.4)
--
-- Periodically inspects `ctx:get_media()` for tracks whose OS SMTC thumbnail
-- source resolution is low (e.g. Tidal's 80x80 or 160x160 thumbnails) relative
-- to the active deck scene's `media.art` target box, searches the public iTunes
-- Search API over SSRF-safe HTTPS, uploads the 600x600 artwork into the Hub's
-- LVGL PSRAM asset store via `ctx:ui():upload_image(...)`, and patches
-- `media.art` with the crisp `img_hash16`.

local POLL_INTERVAL_MS = 2000
local HTTP_TIMEOUT_MS = 5000
local MAX_CACHE_ENTRIES = 32
local HIGH_RES_THRESHOLD_PX = 256
local MAX_TRANSIENT_RETRIES = 2

-- Bounded FIFO cache: track_key -> { hash16 = string?, target_dim = number, missed = bool?, retries = number? }
local art_cache = {}
local art_cache_order = {}

local function cache_put(key, entry)
    if art_cache[key] == nil then
        art_cache_order[#art_cache_order + 1] = key
        while #art_cache_order > MAX_CACHE_ENTRIES do
            local evicted = table.remove(art_cache_order, 1)
            art_cache[evicted] = nil
        end
    end
    art_cache[key] = entry
end

local function url_encode(raw)
    if type(raw) ~= "string" then
        return ""
    end
    local encoded = raw:gsub("([^A-Za-z0-9%-_%.~])", function(ch)
        return string.format("%%%02X", string.byte(ch))
    end)
    return encoded
end

local function normalize_text(raw)
    if type(raw) ~= "string" then
        return ""
    end
    local lowered = raw:lower()
    lowered = lowered:gsub("[%p]+", " ")
    lowered = lowered:gsub("%s+", " ")
    lowered = lowered:gsub("^%s+", ""):gsub("%s+$", "")
    return lowered
end

local function make_track_key(media)
    return tostring(media.artist or "")
        .. "\0"
        .. tostring(media.album or "")
        .. "\0"
        .. tostring(media.title or "")
end

local function score_candidate(item, want_title, want_artist, want_album)
    local score = 0
    local cand_title = normalize_text(item.trackName)
    local cand_artist = normalize_text(item.artistName)
    local cand_album = normalize_text(item.collectionName)

    if want_artist ~= "" and cand_artist ~= "" then
        if cand_artist == want_artist then
            score = score + 4
        elseif cand_artist:find(want_artist, 1, true) or want_artist:find(cand_artist, 1, true) then
            score = score + 2
        end
    end

    if want_album ~= "" and cand_album ~= "" then
        if cand_album == want_album then
            score = score + 3
        elseif cand_album:find(want_album, 1, true) or want_album:find(cand_album, 1, true) then
            score = score + 1
        end
    end

    if want_title ~= "" and cand_title ~= "" then
        if cand_title == want_title then
            score = score + 3
        elseif cand_title:find(want_title, 1, true) or want_title:find(cand_title, 1, true) then
            score = score + 1
        end
    end

    return score
end

local function pick_best_artwork_url(results, title, artist, album)
    if type(results) ~= "table" or #results == 0 then
        return nil
    end

    local want_title = normalize_text(title)
    local want_artist = normalize_text(artist)
    local want_album = normalize_text(album)

    local best_url = nil
    local best_score = 0

    for i = 1, #results do
        local item = results[i]
        if type(item) == "table" and type(item.artworkUrl100) == "string" and item.artworkUrl100 ~= "" then
            local s = score_candidate(item, want_title, want_artist, want_album)
            if s > best_score then
                best_score = s
                best_url = item.artworkUrl100
            end
        end
    end

    if not best_url or best_score < 2 then
        return nil
    end

    local upgraded = best_url:gsub("^http://", "https://")
    upgraded = upgraded:gsub("100x100bb", "600x600bb")
    if upgraded:sub(1, 8) ~= "https://" then
        return nil
    end
    return upgraded
end

deck:every(POLL_INTERVAL_MS, { name = "hi_res_art_sync" }, function(ctx)
    local media = ctx:get_media()
    if type(media) ~= "table" then
        return
    end

    local title = type(media.title) == "string" and media.title or ""
    local artist = type(media.artist) == "string" and media.artist or ""
    local album = type(media.album) == "string" and media.album or ""
    if title == "" and artist == "" then
        return
    end

    local target_dim = type(media.art_target_dim) == "number" and math.floor(media.art_target_dim) or HIGH_RES_THRESHOLD_PX
    if target_dim < 96 then
        target_dim = 96
    elseif target_dim > 600 then
        target_dim = 600
    end

    -- Skip immediately if SMTC already supplied a crisp thumbnail for this display bucket.
    local src_w = media.art_src_w
    local src_h = media.art_src_h
    if type(src_w) == "number" then
        local min_src = src_w
        if type(src_h) == "number" and src_h < min_src then
            min_src = src_h
        end
        if min_src >= math.min(target_dim, HIGH_RES_THRESHOLD_PX) then
            return
        end
    end

    local track_key = make_track_key(media)
    local cached = art_cache[track_key]
    if cached ~= nil and cached.target_dim == target_dim then
        if cached.missed then
            return
        end
        if type(cached.hash16) == "string" then
            if media.art_hash16 ~= cached.hash16 then
                ctx:ui():patch("media.art", { img_hash16 = cached.hash16 })
            end
            return
        end
    end

    local query = (artist ~= "" and title ~= "") and (artist .. " " .. title) or (artist ~= "" and artist or title)
    local search_url = "https://itunes.apple.com/search?term="
        .. url_encode(query)
        .. "&entity=song&limit=3"

    local resp, http_err = ctx:http():request({
        method = "GET",
        url = search_url,
        timeout_ms = HTTP_TIMEOUT_MS,
    })
    if http_err ~= nil or type(resp) ~= "table" or resp.status ~= 200 or type(resp.body) ~= "string" then
        local prev_retries = (cached and cached.target_dim == target_dim and cached.retries) or 0
        local next_retries = prev_retries + 1
        cache_put(track_key, {
            target_dim = target_dim,
            retries = next_retries,
            missed = next_retries >= MAX_TRANSIENT_RETRIES,
        })
        return
    end

    local decoded, dec_err = json.decode(resp.body)
    if dec_err ~= nil or type(decoded) ~= "table" then
        cache_put(track_key, { target_dim = target_dim, missed = true })
        return
    end

    local art_url = pick_best_artwork_url(decoded.results, title, artist, album)
    if not art_url then
        cache_put(track_key, { target_dim = target_dim, missed = true })
        return
    end

    local img, up_err = ctx:ui():upload_image({
        url = art_url,
        width = target_dim,
        height = target_dim,
        fit = "cover",
        format = "rgb565",
        timeout_ms = HTTP_TIMEOUT_MS,
    })
    if up_err ~= nil or type(img) ~= "table" or type(img.hash16) ~= "string" then
        local prev_retries = (cached and cached.target_dim == target_dim and cached.retries) or 0
        local next_retries = prev_retries + 1
        cache_put(track_key, {
            target_dim = target_dim,
            retries = next_retries,
            missed = next_retries >= MAX_TRANSIENT_RETRIES,
        })
        return
    end

    cache_put(track_key, {
        hash16 = img.hash16,
        target_dim = target_dim,
        missed = false,
    })

    -- Re-check active track after async HTTP/transcode yields to avoid stale art on rapid skips.
    local current = ctx:get_media()
    if type(current) ~= "table" or make_track_key(current) ~= track_key then
        return
    end

    ctx:ui():patch("media.art", { img_hash16 = img.hash16 })
end)
