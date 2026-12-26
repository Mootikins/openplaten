#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <span>

#include "openplaten/auth.hpp"
#include "openplaten/cbor_codec.hpp"

namespace openplaten {

inline constexpr size_t  kMaxCachedAssets     = 64u;
inline constexpr uint8_t kInvalidAssetSlot    = 0xFFu;
inline constexpr size_t  kAssetBufferAlign    = 4u;   // Matches LV_DRAW_BUF_ALIGN = 4
inline constexpr size_t  kLvglImageHeaderSize = 12u;   // LVGL v9.3 lv_image_header_t
inline constexpr uint8_t kLvglImageMagic      = 0x19u; // LV_IMAGE_HEADER_MAGIC
inline constexpr uint8_t kLvglCfRgb565        = 0x12u; // LV_COLOR_FORMAT_RGB565
inline constexpr uint8_t kLvglCfRgb565A8      = 0x14u; // LV_COLOR_FORMAT_RGB565A8

enum class AssetError : uint8_t {
    Ok = 0,
    NotFound,
    OutOfMemory,
    InvalidArg,
    InvalidState,
    HashMismatch,
    OffsetMismatch,
    IncompleteTransfer,
    DigestMismatch,
    InvalidFormat,
};

[[nodiscard]] const char* asset_error_str(AssetError err) noexcept;

/// Compute minimum valid LVGL v9.3 binary byte length for an asset header + pixel payload.
/// Uses 64-bit arithmetic to prevent integer overflow on large dimensions.
[[nodiscard]] uint64_t min_lvgl_asset_bytes(AssetFormat fmt, uint16_t width, uint16_t height) noexcept;

/// Parsed & validated 12-byte LVGL v9.3 `lv_image_header_t` metadata.
struct ParsedLvglImageHeader {
    uint8_t magic      = 0;
    uint8_t cf         = 0;
    uint16_t flags     = 0;
    uint16_t width     = 0;
    uint16_t height    = 0;
    uint16_t stride    = 0;
    uint32_t data_size = 0;  // bytes.size() - kLvglImageHeaderSize
};

/// Parse and strictly validate the 12-byte little-endian LVGL v9.3 `lv_image_header_t`
/// for uncompressed `RGB565` (0x12) and planar `RGB565A8` (0x14) assets.
[[nodiscard]] bool parse_lvgl_v9_header(std::span<const uint8_t> bytes,
                                        ParsedLvglImageHeader& out) noexcept;

/// Strictly validate the 12-byte little-endian LVGL v9.3 `lv_image_header_t` and exact
/// stride-accounted payload length for uncompressed `Rgb565` and planar `Rgb565A8` assets.
[[nodiscard]] bool validate_lvgl_v9_header(std::span<const uint8_t> bytes,
                                           AssetFormat fmt,
                                           uint16_t expected_w,
                                           uint16_t expected_h) noexcept;

struct AssetSlot {
    std::array<uint8_t, 16> hash16{};
    std::array<uint8_t, 32> sha256_full{};
    uint16_t width          = 0;
    uint16_t height         = 0;
    AssetFormat format      = AssetFormat::Rgb565;
    AssetTarget target      = AssetTarget::Psram;
    uint32_t ref_count      = 0;
    uint64_t last_used_tick = 0;
    uint32_t byte_offset    = 0;
    uint32_t byte_len       = 0;
    bool valid              = false;
    bool in_use             = false;
    bool uploading          = false;
};

/// Reference-counted, LRU-evicting asset cache over a caller-provided contiguous
/// backing buffer (static array on host tests, PSRAM pool on ESP32-S3).
///
/// Safety invariant (ARCHITECTURE.md Section 5.2):
///   A slot with `ref_count > 0` (or actively `uploading`) is NEVER evicted, moved,
///   or overwritten while referenced by any live LVGL object or pending flush.
class RefCountedAssetCache {
public:
    explicit RefCountedAssetCache(std::span<uint8_t> backing_storage) noexcept;

    /// Look up a valid cached asset slot by its 16-byte SHA-256 prefix without pinning.
    [[nodiscard]] std::optional<uint8_t> find(const std::array<uint8_t, 16>& hash16) const noexcept;

    /// Pin an existing valid asset slot, incrementing `ref_count` and updating LRU timestamp.
    /// Returns std::nullopt if not present/valid or if `ref_count == UINT32_MAX`.
    [[nodiscard]] std::optional<uint8_t> pin(const std::array<uint8_t, 16>& hash16) noexcept;

    /// Decrement `ref_count` on a pinned slot. Returns false if slot_id is invalid or ref_count == 0.
    bool unpin(uint8_t slot_id) noexcept;

    /// Refresh LRU timestamp on a valid slot (e.g. deduplication cache hit).
    void touch(uint8_t slot_id) noexcept;

    /// Read-only view of a valid asset's pixel/payload bytes.
    [[nodiscard]] std::span<const uint8_t> slot_bytes(uint8_t slot_id) const noexcept;

    /// Inspect metadata for a slot (returns nullptr if out of range).
    [[nodiscard]] const AssetSlot* slot_info(uint8_t slot_id) const noexcept;

    /// Reserve a slot & contiguous 4-byte-aligned byte region for an incoming upload.
    /// Pre-checks feasibility against pinned/uploading slots before evicting any unpinned
    /// entries so fragmented pinned allocations never thrash the cache.
    [[nodiscard]] AssetError reserve_for_upload(const AssetPutStart& start,
                                                uint8_t& out_slot_id,
                                                std::span<uint8_t>& out_writable) noexcept;

    /// Mark an uploading slot as valid after full SHA-256 verification succeeds.
    bool commit_upload(uint8_t slot_id) noexcept;

    /// Abort an in-progress upload and free its unvalidated slot.
    void abort_upload(uint8_t slot_id) noexcept;

    [[nodiscard]] size_t valid_count() const noexcept;
    [[nodiscard]] size_t pinned_count() const noexcept;
    [[nodiscard]] size_t used_bytes() const noexcept;
    [[nodiscard]] size_t capacity_bytes() const noexcept { return storage_len_; }

private:
    [[nodiscard]] uint32_t initial_aligned_cursor() const noexcept;
    [[nodiscard]] std::optional<uint32_t> find_contiguous_gap(uint32_t needed_len,
                                                              bool immovable_only) const noexcept;
    [[nodiscard]] bool has_free_or_evictable_slot() const noexcept;
    [[nodiscard]] std::optional<uint8_t> find_free_slot_index() const noexcept;
    [[nodiscard]] bool evict_one_lru_unpinned() noexcept;

    std::span<uint8_t> storage_;
    uint32_t storage_len_ = 0;  // Clamped <= UINT32_MAX
    std::array<AssetSlot, kMaxCachedAssets> slots_{};
    uint64_t lru_clock_ = 0;
};

/// Single-concurrent-upload incremental receiver (`MAX_CONCURRENT_UPLOADS = 1`)
/// backed by `RefCountedAssetCache`. Verifies full SHA-256 and LVGL v9.3 size
/// invariants before marking the cached slot valid.
class AssetReceiver {
public:
    explicit AssetReceiver(RefCountedAssetCache& cache) noexcept : cache_(cache) {}

    [[nodiscard]] AssetError on_put_start(const AssetPutStart& start,
                                          uint32_t& out_next_offset) noexcept;

    [[nodiscard]] AssetError on_put_chunk(const AssetPutChunk& chunk,
                                          uint32_t& out_next_offset) noexcept;

    [[nodiscard]] AssetError on_put_commit(const AssetPutCommit& commit,
                                           uint32_t& out_committed_len) noexcept;

    void abort() noexcept;

    [[nodiscard]] bool is_uploading() const noexcept { return active_; }

private:
    RefCountedAssetCache& cache_;
    bool active_               = false;
    bool already_cached_       = false;
    uint8_t active_slot_       = kInvalidAssetSlot;
    AssetFormat expected_fmt_  = AssetFormat::Rgb565;
    uint16_t expected_width_   = 0;
    uint16_t expected_height_  = 0;
    uint32_t expected_len_     = 0;
    uint32_t received_len_     = 0;
    std::array<uint8_t, 16> active_hash16_{};
    std::array<uint8_t, 32> expected_sha256_{};
    std::span<uint8_t> write_buf_{};
    Sha256 sha256_ctx_{};
};

}  // namespace openplaten
