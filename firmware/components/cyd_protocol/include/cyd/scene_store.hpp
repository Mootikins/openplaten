#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <span>
#include <string_view>

#include "cyd/cbor_codec.hpp"

namespace cyd {

/// Canonical wire scene bounds matching protocol/schema.cddl & crates/cyd-hub/src/scene.rs
inline constexpr uint32_t kWireSceneSchemaVersion = 1u;
inline constexpr size_t   kMaxSceneBytes          = 16384u;
inline constexpr size_t   kMaxTabsPerScene        = 8u;
inline constexpr size_t   kMaxWidgetsPerTab       = 24u;
inline constexpr uint8_t  kMaxColsPerTab          = 16u;
inline constexpr uint8_t  kMaxRowsPerTab          = 12u;
inline constexpr uint32_t kMaxSceneRgb24          = 0x00FFFFFFu;

enum class WireWidgetKind : uint8_t {
    Button    = 0,
    Slider    = 1,
    Gauge     = 2,
    Clock     = 3,
    MediaCard = 4,
};

/// Visual widget descriptor matching `wire_widget` in protocol/schema.cddl,
/// plus live patchable state updated by `WidgetPatch`.
struct WireWidget {
    // Wire fields (keys 0..12)
    FixedString<kMaxWidgetIdLen> id{};
    WireWidgetKind kind = WireWidgetKind::Button;
    uint8_t col         = 0;
    uint8_t row         = 0;
    uint8_t col_span    = 1;
    uint8_t row_span    = 1;
    FixedString<kMaxLabelLen> label{};
    std::optional<FixedString<kMaxLabelLen>> sublabel;
    uint32_t bg_rgb     = 0;
    uint32_t fg_rgb     = 0;
    std::optional<int32_t> initial_value;
    std::optional<int32_t> min_value;
    std::optional<int32_t> max_value;

    // Live patchable state (mutated by WidgetPatch; defaults on scene decode)
    std::optional<int32_t> sparkline_last;
    std::optional<std::array<uint8_t, 16>> img_hash16;
    bool active  = false;
    bool visible = true;
    bool enabled = true;

    void reset() noexcept {
        id.len        = 0;
        kind          = WireWidgetKind::Button;
        col           = 0;
        row           = 0;
        col_span      = 1;
        row_span      = 1;
        label.len     = 0;
        sublabel.reset();
        bg_rgb        = 0;
        fg_rgb        = 0;
        initial_value.reset();
        min_value.reset();
        max_value.reset();
        sparkline_last.reset();
        img_hash16.reset();
        active        = false;
        visible       = true;
        enabled       = true;
    }
};

/// Tab descriptor matching `wire_tab` in protocol/schema.cddl.
struct WireTab {
    FixedString<kMaxWidgetIdLen> id{};
    FixedString<kMaxWidgetIdLen> title{};
    uint8_t cols = 0;
    uint8_t rows = 0;
    FixedVec<WireWidget, kMaxWidgetsPerTab> widgets{};

    void reset() noexcept {
        id.len      = 0;
        title.len   = 0;
        cols        = 0;
        rows        = 0;
        widgets.len = 0;
    }
};

/// Wire scene document matching `wire_scene_document` in protocol/schema.cddl.
///
/// WARNING: sizeof(WireSceneDocument) is ~75 KiB (8 tabs x 24 widgets).
/// NEVER stack-allocate WireSceneDocument on FreeRTOS tasks! Allocate in static/BSS
/// or PSRAM (heap_caps_aligned_alloc + placement new) storage only.
struct WireSceneDocument {
    uint32_t schema_version = kWireSceneSchemaVersion;
    uint64_t revision       = 0;
    uint16_t screen_w       = 0;
    uint16_t screen_h       = 0;
    uint32_t long_press_ms  = 500u;
    FixedVec<WireTab, kMaxTabsPerScene> tabs{};
    std::optional<uint8_t> active_tab_index;  // Optional key 6 (validated < tabs.size())

    void reset() noexcept {
        schema_version = kWireSceneSchemaVersion;
        revision       = 0;
        screen_w       = 0;
        screen_h       = 0;
        long_press_ms  = 500u;
        tabs.len       = 0;
        active_tab_index.reset();
    }

    [[nodiscard]] WireWidget* find_widget(std::string_view widget_id) noexcept;
    [[nodiscard]] const WireWidget* find_widget(std::string_view widget_id) const noexcept;
    [[nodiscard]] std::optional<uint8_t> find_tab_index(std::string_view tab_id) const noexcept;
};

/// Decode canonical integer-keyed CBOR `wire_scene_document` into `out`.
/// Enforces schema_version == 1, revision > 0, non-empty tabs, grid bounds,
/// RGB <= 0x00FFFFFF, min_value <= max_value, unique tab/widget IDs, strict UTF-8,
/// duplicate integer-key rejection, and forward-compat skipping of unknown keys.
[[nodiscard]] CborError decode_wire_scene_document(std::span<const uint8_t> cbor,
                                                   WireSceneDocument& out) noexcept;

/// Encode a `WireSceneDocument` into canonical integer-keyed CBOR (up to `kMaxSceneBytes`).
[[nodiscard]] CborError encode_wire_scene_document(const WireSceneDocument& doc,
                                                   std::span<uint8_t> out_buf,
                                                   size_t& out_len) noexcept;

enum class SceneResult : uint8_t {
    Ok = 0,
    InvalidState,
    RevMismatch,
    TooLarge,
    InvalidOffset,
    IncompleteTransfer,
    DigestMismatch,
    DecodeFailed,
    StaleRevision,
};

[[nodiscard]] const char* scene_result_str(SceneResult r) noexcept;

/// Transactional double-buffered scene receiver (zero heap allocation, zero stack bloat).
///
/// Caller provides two static/PSRAM `WireSceneDocument` slots (`slot_a`, `slot_b`) and
/// a staging byte buffer (`staging_buf`, typically `kMaxSceneBytes` = 16 KiB).
/// Incoming `SceneBegin -> SceneChunk* -> SceneCommit` transfers are staged, SHA-256
/// verified, decoded, and validated into the inactive candidate slot before atomically
/// swapping `active_idx_`. Any failure retains the last-known-good committed scene!
class TransactionalSceneReceiver {
public:
    TransactionalSceneReceiver(WireSceneDocument& slot_a,
                               WireSceneDocument& slot_b,
                               std::span<uint8_t> staging_buf) noexcept;

    [[nodiscard]] SceneResult on_scene_begin(const SceneBegin& begin) noexcept;
    [[nodiscard]] SceneResult on_scene_chunk(const SceneChunk& chunk) noexcept;
    [[nodiscard]] SceneResult on_scene_commit(const SceneCommit& commit) noexcept;

    /// Apply a `WidgetPatch` to the active committed scene.
    /// Returns `SceneResult::StaleRevision` if no scene is committed or `patch.base_rev != active_revision()`.
    /// If `patch.active_tab_id` matches a tab in the active scene, updates `active_tab_index`
    /// and reports the resolved tab index via `out_switched_tab`.
    [[nodiscard]] SceneResult apply_widget_patch(
        const WidgetPatch& patch,
        size_t* out_applied = nullptr,
        std::optional<uint8_t>* out_switched_tab = nullptr) noexcept;

    /// Abort any in-progress staging transfer without disturbing the active committed scene.
    void abort_staging() noexcept;

    [[nodiscard]] bool has_active_scene() const noexcept { return has_active_; }
    [[nodiscard]] uint64_t active_revision() const noexcept {
        return has_active_ ? slots_[active_idx_]->revision : 0u;
    }
    [[nodiscard]] const WireSceneDocument* active_scene() const noexcept {
        return has_active_ ? slots_[active_idx_] : nullptr;
    }
    [[nodiscard]] const std::array<uint8_t, 32>& active_sha256() const noexcept {
        return active_sha256_;
    }
    [[nodiscard]] bool is_staging() const noexcept { return in_progress_; }
    [[nodiscard]] uint64_t staging_revision() const noexcept { return staging_rev_; }
    [[nodiscard]] uint32_t staging_received_bytes() const noexcept { return received_len_; }

private:
    WireSceneDocument* slots_[2];
    std::span<uint8_t> staging_buf_;
    uint8_t active_idx_ = 0;
    bool has_active_    = false;
    std::array<uint8_t, 32> active_sha256_{};

    // Active staging transfer state
    bool in_progress_       = false;
    uint64_t staging_rev_   = 0;
    uint32_t expected_len_  = 0;
    uint32_t received_len_  = 0;
    std::array<uint8_t, 32> expected_sha256_{};
};

}  // namespace cyd
