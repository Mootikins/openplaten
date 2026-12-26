#include "openplaten/asset_cache.hpp"
#include "openplaten/auth.hpp"

#include <cstring>
#include <limits>

namespace openplaten {

namespace {

[[nodiscard]] std::optional<uint32_t> align_up_4_checked(uint32_t v) noexcept {
    constexpr uint32_t kMask = static_cast<uint32_t>(kAssetBufferAlign - 1u);
    if (v > std::numeric_limits<uint32_t>::max() - kMask) {
        return std::nullopt;
    }
    return static_cast<uint32_t>((v + kMask) & ~kMask);
}

[[nodiscard]] bool hash16_eq(const std::array<uint8_t, 16>& a,
                             const std::array<uint8_t, 16>& b) noexcept {
    return std::memcmp(a.data(), b.data(), 16u) == 0;
}

[[nodiscard]] bool is_valid_asset_size(const AssetPutStart& start) noexcept {
    if (start.width == 0u || start.height == 0u || start.total_len == 0u) {
        return false;
    }
    const uint64_t min_bytes = min_lvgl_asset_bytes(start.fmt, start.width, start.height);
    if (min_bytes == 0u) {
        return false;
    }
    return static_cast<uint64_t>(start.total_len) >= min_bytes;
}

}  // namespace

const char* asset_error_str(AssetError err) noexcept {
    switch (err) {
        case AssetError::Ok:                 return "ok";
        case AssetError::NotFound:           return "not_found";
        case AssetError::OutOfMemory:        return "oom";
        case AssetError::InvalidArg:         return "invalid_arg";
        case AssetError::InvalidState:       return "invalid_state";
        case AssetError::HashMismatch:       return "hash_mismatch";
        case AssetError::OffsetMismatch:     return "offset_mismatch";
        case AssetError::IncompleteTransfer: return "incomplete_transfer";
        case AssetError::DigestMismatch:     return "digest_mismatch";
        case AssetError::InvalidFormat:      return "invalid_format";
        default:                             return "unknown";
    }
}

bool parse_lvgl_v9_header(std::span<const uint8_t> bytes,
                          ParsedLvglImageHeader& out) noexcept {
    out = ParsedLvglImageHeader{};
    if (bytes.size() <= kLvglImageHeaderSize ||
        bytes.size() > std::numeric_limits<uint32_t>::max()) {
        return false;
    }

    const auto read_u16_le = [](const uint8_t* p) noexcept -> uint16_t {
        return static_cast<uint16_t>(static_cast<uint16_t>(p[0]) |
                                     (static_cast<uint16_t>(p[1]) << 8u));
    };

    const uint8_t magic      = bytes[0];
    const uint8_t cf         = bytes[1];
    const uint16_t flags     = read_u16_le(bytes.data() + 2u);
    const uint16_t w         = read_u16_le(bytes.data() + 4u);
    const uint16_t h         = read_u16_le(bytes.data() + 6u);
    const uint16_t stride    = read_u16_le(bytes.data() + 8u);
    const uint16_t reserved2 = read_u16_le(bytes.data() + 10u);

    if (magic != kLvglImageMagic || flags != 0u || reserved2 != 0u || w == 0u || h == 0u) {
        return false;
    }

    const uint32_t min_stride = static_cast<uint32_t>(w) * 2u;
    if (static_cast<uint32_t>(stride) < min_stride) {
        return false;
    }

    uint64_t expected_bytes = 0u;
    if (cf == kLvglCfRgb565) {
        expected_bytes = static_cast<uint64_t>(kLvglImageHeaderSize) +
                         static_cast<uint64_t>(h) * static_cast<uint64_t>(stride);
    } else if (cf == kLvglCfRgb565A8) {
        if ((stride & 1u) != 0u) {
            return false;
        }
        const uint64_t row_total = static_cast<uint64_t>(stride) +
                                   (static_cast<uint64_t>(stride) / 2ull);
        expected_bytes = static_cast<uint64_t>(kLvglImageHeaderSize) +
                         static_cast<uint64_t>(h) * row_total;
    } else {
        return false;
    }

    if (static_cast<uint64_t>(bytes.size()) != expected_bytes) {
        return false;
    }

    out.magic     = magic;
    out.cf        = cf;
    out.flags     = flags;
    out.width     = w;
    out.height    = h;
    out.stride    = stride;
    out.data_size = static_cast<uint32_t>(bytes.size() - kLvglImageHeaderSize);
    return true;
}

bool validate_lvgl_v9_header(std::span<const uint8_t> bytes,
                             AssetFormat fmt,
                             uint16_t expected_w,
                             uint16_t expected_h) noexcept {
    if (expected_w == 0u || expected_h == 0u) {
        return false;
    }
    if (fmt != AssetFormat::Rgb565 && fmt != AssetFormat::Rgb565A8) {
        return bytes.size() >= kLvglImageHeaderSize;
    }

    ParsedLvglImageHeader hdr{};
    if (!parse_lvgl_v9_header(bytes, hdr)) {
        return false;
    }
    if (hdr.width != expected_w || hdr.height != expected_h) {
        return false;
    }
    if (fmt == AssetFormat::Rgb565 && hdr.cf != kLvglCfRgb565) {
        return false;
    }
    if (fmt == AssetFormat::Rgb565A8 && hdr.cf != kLvglCfRgb565A8) {
        return false;
    }
    return true;
}

uint64_t min_lvgl_asset_bytes(AssetFormat fmt, uint16_t width, uint16_t height) noexcept {
    if (width == 0u || height == 0u) {
        return 0u;
    }
    const uint64_t pixels = static_cast<uint64_t>(width) * static_cast<uint64_t>(height);
    switch (fmt) {
        case AssetFormat::Rgb565:
            // 12-byte LVGL v9.3 lv_image_header_t + 2 bytes/pixel RGB565
            return static_cast<uint64_t>(kLvglImageHeaderSize) + pixels * 2ull;
        case AssetFormat::Rgb565A8:
            // 12-byte LVGL v9.3 lv_image_header_t + 2B/px RGB565 + 1B/px planar A8
            return static_cast<uint64_t>(kLvglImageHeaderSize) + pixels * 3ull;
        case AssetFormat::Rgb565Lz4:
        case AssetFormat::Rgb565A8Lz4:
            // Compressed payload must at least contain the 12-byte LVGL header + >= 1 byte
            return static_cast<uint64_t>(kLvglImageHeaderSize) + 1ull;
        default:
            return 0u;
    }
}

// ============================================================================
// RefCountedAssetCache
// ============================================================================

RefCountedAssetCache::RefCountedAssetCache(std::span<uint8_t> backing_storage) noexcept
    : storage_(backing_storage),
      storage_len_(backing_storage.size() > std::numeric_limits<uint32_t>::max()
                       ? std::numeric_limits<uint32_t>::max()
                       : static_cast<uint32_t>(backing_storage.size())) {}

uint32_t RefCountedAssetCache::initial_aligned_cursor() const noexcept {
    if (storage_.data() == nullptr || storage_len_ == 0u) {
        return 0u;
    }
    const uintptr_t addr = reinterpret_cast<uintptr_t>(storage_.data());
    const uintptr_t mis  = addr & static_cast<uintptr_t>(kAssetBufferAlign - 1u);
    if (mis == 0u) {
        return 0u;
    }
    const uint32_t pad = static_cast<uint32_t>(kAssetBufferAlign - mis);
    return pad <= storage_len_ ? pad : storage_len_;
}

std::optional<uint8_t> RefCountedAssetCache::find(
    const std::array<uint8_t, 16>& hash16) const noexcept {
    for (size_t i = 0; i < slots_.size(); ++i) {
        if (slots_[i].in_use && slots_[i].valid && hash16_eq(slots_[i].hash16, hash16)) {
            return static_cast<uint8_t>(i);
        }
    }
    return std::nullopt;
}

std::optional<uint8_t> RefCountedAssetCache::pin(const std::array<uint8_t, 16>& hash16) noexcept {
    const auto idx = find(hash16);
    if (!idx.has_value()) {
        return std::nullopt;
    }
    AssetSlot& slot = slots_[*idx];
    if (slot.ref_count == std::numeric_limits<uint32_t>::max()) {
        return std::nullopt;  // Refuse refcount overflow instead of saturating silently
    }
    ++slot.ref_count;
    slot.last_used_tick = ++lru_clock_;
    return idx;
}

bool RefCountedAssetCache::unpin(uint8_t slot_id) noexcept {
    if (slot_id >= slots_.size()) {
        return false;
    }
    AssetSlot& slot = slots_[slot_id];
    if (!slot.in_use || !slot.valid || slot.ref_count == 0u) {
        return false;
    }
    --slot.ref_count;
    slot.last_used_tick = ++lru_clock_;
    return true;
}

void RefCountedAssetCache::touch(uint8_t slot_id) noexcept {
    if (slot_id < slots_.size() && slots_[slot_id].in_use && slots_[slot_id].valid) {
        slots_[slot_id].last_used_tick = ++lru_clock_;
    }
}

std::span<const uint8_t> RefCountedAssetCache::slot_bytes(uint8_t slot_id) const noexcept {
    if (slot_id >= slots_.size()) {
        return {};
    }
    const AssetSlot& slot = slots_[slot_id];
    if (!slot.in_use || !slot.valid) {
        return {};
    }
    if (slot.byte_offset > storage_len_ || slot.byte_len > storage_len_ - slot.byte_offset) {
        return {};
    }
    return std::span<const uint8_t>(storage_.data() + slot.byte_offset, slot.byte_len);
}

const AssetSlot* RefCountedAssetCache::slot_info(uint8_t slot_id) const noexcept {
    if (slot_id >= slots_.size()) {
        return nullptr;
    }
    return &slots_[slot_id];
}

std::optional<uint8_t> RefCountedAssetCache::find_free_slot_index() const noexcept {
    for (size_t i = 0; i < slots_.size(); ++i) {
        if (!slots_[i].in_use) {
            return static_cast<uint8_t>(i);
        }
    }
    return std::nullopt;
}

bool RefCountedAssetCache::has_free_or_evictable_slot() const noexcept {
    for (const AssetSlot& s : slots_) {
        if (!s.in_use || (!s.uploading && s.ref_count == 0u)) {
            return true;
        }
    }
    return false;
}

std::optional<uint32_t> RefCountedAssetCache::find_contiguous_gap(
    uint32_t needed_len,
    bool immovable_only) const noexcept {
    if (needed_len == 0u || needed_len > storage_len_) {
        return std::nullopt;
    }

    struct Region {
        uint32_t start;
        uint32_t end;
    };
    std::array<Region, kMaxCachedAssets> used{};
    size_t count = 0;

    for (const AssetSlot& s : slots_) {
        if (!s.in_use) {
            continue;
        }
        if (immovable_only && !s.uploading && s.ref_count == 0u) {
            continue;  // Ignore evictable slots during feasibility pre-check
        }
        const auto aligned_len = align_up_4_checked(s.byte_len);
        if (!aligned_len.has_value() || *aligned_len > storage_len_ - s.byte_offset) {
            used[count++] = Region{s.byte_offset, storage_len_};
        } else {
            used[count++] = Region{s.byte_offset, s.byte_offset + *aligned_len};
        }
    }

    // Insertion sort (<= kMaxCachedAssets items, zero allocation)
    for (size_t i = 1; i < count; ++i) {
        const Region key = used[i];
        size_t j = i;
        while (j > 0u && used[j - 1u].start > key.start) {
            used[j] = used[j - 1u];
            --j;
        }
        used[j] = key;
    }

    const uint32_t base_cursor = initial_aligned_cursor();
    uint32_t cursor            = base_cursor;

    for (size_t i = 0; i < count; ++i) {
        if (used[i].start >= cursor && (used[i].start - cursor) >= needed_len) {
            return cursor;
        }
        if (used[i].end > cursor) {
            const uint32_t rel = used[i].end - base_cursor;
            const auto next_rel = align_up_4_checked(rel);
            if (!next_rel.has_value() || *next_rel > storage_len_ - base_cursor) {
                return std::nullopt;
            }
            cursor = base_cursor + *next_rel;
        }
    }

    if (cursor <= storage_len_ && (storage_len_ - cursor) >= needed_len) {
        return cursor;
    }
    return std::nullopt;
}

bool RefCountedAssetCache::evict_one_lru_unpinned() noexcept {
    uint8_t victim     = kInvalidAssetSlot;
    uint64_t oldest_ts = std::numeric_limits<uint64_t>::max();

    for (size_t i = 0; i < slots_.size(); ++i) {
        const AssetSlot& s = slots_[i];
        // STRICT INVARIANT: never evict pinned (ref_count > 0) or actively uploading slots!
        if (s.in_use && !s.uploading && s.ref_count == 0u) {
            if (victim == kInvalidAssetSlot || s.last_used_tick < oldest_ts) {
                victim    = static_cast<uint8_t>(i);
                oldest_ts = s.last_used_tick;
            }
        }
    }

    if (victim == kInvalidAssetSlot) {
        return false;
    }
    slots_[victim] = AssetSlot{};
    return true;
}

AssetError RefCountedAssetCache::reserve_for_upload(const AssetPutStart& start,
                                                    uint8_t& out_slot_id,
                                                    std::span<uint8_t>& out_writable) noexcept {
    out_slot_id  = kInvalidAssetSlot;
    out_writable = {};

    if (!is_valid_asset_size(start)) {
        return AssetError::InvalidArg;
    }
    if (std::memcmp(start.hash16.data(), start.sha256_full.data(), 16u) != 0) {
        return AssetError::HashMismatch;
    }
    if (start.total_len > storage_len_) {
        return AssetError::OutOfMemory;
    }
    // Never create a shadowed duplicate hash16 entry (across both valid AND uploading slots)!
    for (const AssetSlot& s : slots_) {
        if (s.in_use && hash16_eq(s.hash16, start.hash16)) {
            return AssetError::HashMismatch;
        }
    }

    // Feasibility pre-check BEFORE evicting any unpinned slot: avoids thrashing the
    // cache if pinned/uploading slots fragment memory such that `total_len` cannot fit.
    if (!has_free_or_evictable_slot() ||
        !find_contiguous_gap(start.total_len, /*immovable_only=*/true).has_value()) {
        return AssetError::OutOfMemory;
    }

    // Evict oldest unpinned slots via LRU until BOTH a free slot and a contiguous gap exist.
    while (true) {
        const auto free_slot = find_free_slot_index();
        const auto gap       = find_contiguous_gap(start.total_len, /*immovable_only=*/false);
        if (free_slot.has_value() && gap.has_value()) {
            AssetSlot& slot     = slots_[*free_slot];
            slot                = AssetSlot{};
            slot.hash16         = start.hash16;
            slot.sha256_full    = start.sha256_full;
            slot.width          = start.width;
            slot.height         = start.height;
            slot.format         = start.fmt;
            slot.target         = start.target;
            slot.ref_count      = 0u;
            slot.last_used_tick = ++lru_clock_;
            slot.byte_offset    = *gap;
            slot.byte_len       = start.total_len;
            slot.valid          = false;
            slot.in_use         = true;
            slot.uploading      = true;

            out_slot_id  = *free_slot;
            out_writable = std::span<uint8_t>(storage_.data() + slot.byte_offset, slot.byte_len);
            return AssetError::Ok;
        }
        if (!evict_one_lru_unpinned()) {
            return AssetError::OutOfMemory;
        }
    }
}

bool RefCountedAssetCache::commit_upload(uint8_t slot_id) noexcept {
    if (slot_id >= slots_.size()) {
        return false;
    }
    AssetSlot& slot = slots_[slot_id];
    if (!slot.in_use || !slot.uploading) {
        return false;
    }
    slot.uploading      = false;
    slot.valid          = true;
    slot.last_used_tick = ++lru_clock_;
    return true;
}

void RefCountedAssetCache::abort_upload(uint8_t slot_id) noexcept {
    if (slot_id >= slots_.size()) {
        return;
    }
    if (slots_[slot_id].in_use && slots_[slot_id].uploading) {
        slots_[slot_id] = AssetSlot{};
    }
}

size_t RefCountedAssetCache::valid_count() const noexcept {
    size_t n = 0;
    for (const AssetSlot& s : slots_) {
        if (s.in_use && s.valid) ++n;
    }
    return n;
}

size_t RefCountedAssetCache::pinned_count() const noexcept {
    size_t n = 0;
    for (const AssetSlot& s : slots_) {
        if (s.in_use && s.valid && s.ref_count > 0u) ++n;
    }
    return n;
}

size_t RefCountedAssetCache::used_bytes() const noexcept {
    size_t total = 0;
    for (const AssetSlot& s : slots_) {
        if (s.in_use) total += s.byte_len;
    }
    return total;
}

// ============================================================================
// AssetReceiver
// ============================================================================

void AssetReceiver::abort() noexcept {
    if (active_ && !already_cached_ && active_slot_ != kInvalidAssetSlot) {
        cache_.abort_upload(active_slot_);
    }
    active_         = false;
    already_cached_ = false;
    active_slot_    = kInvalidAssetSlot;
    expected_fmt_   = AssetFormat::Rgb565;
    expected_width_ = 0;
    expected_height_ = 0;
    expected_len_   = 0;
    received_len_   = 0;
    active_hash16_.fill(0u);
    expected_sha256_.fill(0u);
    write_buf_      = {};
    sha256_ctx_.reset();
}

AssetError AssetReceiver::on_put_start(const AssetPutStart& start,
                                       uint32_t& out_next_offset) noexcept {
    out_next_offset = 0;
    if (!is_valid_asset_size(start)) {
        return AssetError::InvalidArg;
    }
    if (std::memcmp(start.hash16.data(), start.sha256_full.data(), 16u) != 0) {
        return AssetError::HashMismatch;
    }

    // Cancel any previous incomplete upload (MAX_CONCURRENT_UPLOADS = 1)
    abort();

    // Strict deduplication check: if hash16 already exists, require exact match on
    // full SHA-256 + metadata; NEVER fall through to create a shadowed duplicate hash16!
    if (const auto existing = cache_.find(start.hash16); existing.has_value()) {
        const AssetSlot* info = cache_.slot_info(*existing);
        if (info != nullptr &&
            ct_eq_32(info->sha256_full, start.sha256_full) &&
            info->width == start.width &&
            info->height == start.height &&
            info->format == start.fmt &&
            info->byte_len == start.total_len) {
            cache_.touch(*existing);
            active_          = true;
            already_cached_  = true;
            active_slot_     = *existing;
            active_hash16_   = start.hash16;
            expected_sha256_ = start.sha256_full;
            expected_len_    = start.total_len;
            received_len_    = start.total_len;
            out_next_offset  = start.total_len;
            return AssetError::Ok;
        }
        return AssetError::HashMismatch;
    }

    uint8_t slot_id = kInvalidAssetSlot;
    std::span<uint8_t> buf{};
    const AssetError err = cache_.reserve_for_upload(start, slot_id, buf);
    if (err != AssetError::Ok) {
        return err;
    }

    active_          = true;
    already_cached_  = false;
    active_slot_     = slot_id;
    expected_fmt_    = start.fmt;
    expected_width_  = start.width;
    expected_height_ = start.height;
    active_hash16_   = start.hash16;
    expected_sha256_ = start.sha256_full;
    expected_len_    = start.total_len;
    received_len_    = 0u;
    write_buf_       = buf;
    sha256_ctx_.reset();
    out_next_offset  = 0u;
    return AssetError::Ok;
}

AssetError AssetReceiver::on_put_chunk(const AssetPutChunk& chunk,
                                       uint32_t& out_next_offset) noexcept {
    out_next_offset = received_len_;
    if (!active_) {
        return AssetError::InvalidState;
    }
    if (!hash16_eq(chunk.hash16, active_hash16_)) {
        return AssetError::HashMismatch;
    }
    if (already_cached_) {
        out_next_offset = expected_len_;
        return AssetError::Ok;
    }
    if (chunk.offset != received_len_) {
        return AssetError::OffsetMismatch;
    }
    if (chunk.data.empty() ||
        chunk.data.size() > static_cast<size_t>(expected_len_ - received_len_)) {
        return AssetError::InvalidArg;
    }

    std::memcpy(write_buf_.data() + received_len_, chunk.data.data.data(), chunk.data.size());
    // Hash incrementally per <=2 KiB chunk so commit-time verification never stalls Core 1!
    sha256_ctx_.update(chunk.data.span());
    received_len_ += static_cast<uint32_t>(chunk.data.size());
    out_next_offset = received_len_;
    return AssetError::Ok;
}

AssetError AssetReceiver::on_put_commit(const AssetPutCommit& commit,
                                        uint32_t& out_committed_len) noexcept {
    out_committed_len = 0u;
    if (!active_) {
        return AssetError::InvalidState;
    }
    if (!hash16_eq(commit.hash16, active_hash16_)) {
        abort();
        return AssetError::HashMismatch;
    }
    if (already_cached_) {
        const uint32_t committed = expected_len_;
        abort();
        out_committed_len = committed;
        return AssetError::Ok;
    }
    if (received_len_ != expected_len_) {
        abort();
        return AssetError::IncompleteTransfer;
    }

    const std::span<const uint8_t> uploaded(write_buf_.data(), expected_len_);
    std::array<uint8_t, 32> actual_sha{};
    sha256_ctx_.finalize(actual_sha);
    if (!ct_eq_32(actual_sha, expected_sha256_)) {
        abort();
        return AssetError::DigestMismatch;
    }

    // Validate 12-byte LVGL v9.3 binary header & exact stride-accounted length before committing.
    if (expected_fmt_ == AssetFormat::Rgb565 || expected_fmt_ == AssetFormat::Rgb565A8) {
        if (!validate_lvgl_v9_header(uploaded, expected_fmt_, expected_width_, expected_height_)) {
            abort();
            return AssetError::InvalidFormat;
        }
    }

    const uint8_t committed_slot = active_slot_;
    const uint32_t committed_len = expected_len_;
    active_slot_                 = kInvalidAssetSlot;
    active_                      = false;
    already_cached_              = false;
    expected_fmt_                = AssetFormat::Rgb565;
    expected_width_              = 0;
    expected_height_             = 0;
    expected_len_                = 0;
    received_len_                = 0;
    write_buf_                   = {};
    active_hash16_.fill(0u);
    expected_sha256_.fill(0u);

    if (!cache_.commit_upload(committed_slot)) {
        return AssetError::InvalidState;
    }
    out_committed_len = committed_len;
    return AssetError::Ok;
}

}  // namespace openplaten
