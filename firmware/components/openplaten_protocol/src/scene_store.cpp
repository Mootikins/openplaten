#include "openplaten/scene_store.hpp"
#include "openplaten/auth.hpp"

#include <cstring>
#include <limits>

namespace openplaten {

namespace {

struct SceneKeyTracker {
    uint64_t low_mask = 0;
    std::array<std::pair<bool, uint64_t>, 16> extra{};
    size_t extra_len = 0;

    [[nodiscard]] CborError mark(bool is_neg, uint64_t arg) noexcept {
        if (!is_neg && arg < 64u) {
            const uint64_t bit = uint64_t{1} << arg;
            if ((low_mask & bit) != 0u) return CborError::DuplicateKey;
            low_mask |= bit;
            return CborError::Ok;
        }
        for (size_t i = 0; i < extra_len; ++i) {
            if (extra[i].first == is_neg && extra[i].second == arg) {
                return CborError::DuplicateKey;
            }
        }
        if (extra_len >= extra.size()) return CborError::TooManyUnknownKeys;
        extra[extra_len++] = {is_neg, arg};
        return CborError::Ok;
    }

    [[nodiscard]] bool has(uint8_t k) const noexcept {
        return k < 64u && ((low_mask & (uint64_t{1} << k)) != 0u);
    }
};

inline int key_switch(bool is_neg, uint64_t arg) noexcept {
    return (!is_neg && arg < 64u) ? static_cast<int>(arg) : -1;
}

[[nodiscard]] bool is_all_zero_16(const std::array<uint8_t, 16>& h) noexcept {
    uint8_t acc = 0u;
    for (uint8_t b : h) {
        acc |= b;
    }
    return acc == 0u;
}

template <size_t N>
CborError read_str(CborReader& r, FixedString<N>& out, size_t min_len) noexcept {
    std::string_view sv{};
    if (auto e = r.read_text(sv); e != CborError::Ok) return e;
    if (sv.size() < min_len || sv.size() > N) return CborError::InvalidLength;
    if (sv.find('\0') != std::string_view::npos) return CborError::InvalidUtf8;
    return out.assign(sv) ? CborError::Ok : CborError::InvalidLength;
}

template <typename UIntT>
CborError read_u(CborReader& r, UIntT& out,
                 uint64_t max_val = std::numeric_limits<UIntT>::max()) noexcept {
    uint64_t v = 0;
    if (auto e = r.read_uint(v); e != CborError::Ok) return e;
    if (v > max_val) return CborError::OutOfRange;
    out = static_cast<UIntT>(v);
    return CborError::Ok;
}

template <typename IntT>
CborError read_i(CborReader& r, IntT& out) noexcept {
    int64_t v = 0;
    if (auto e = r.read_int(v); e != CborError::Ok) return e;
    if (v < static_cast<int64_t>(std::numeric_limits<IntT>::min()) ||
        v > static_cast<int64_t>(std::numeric_limits<IntT>::max())) {
        return CborError::OutOfRange;
    }
    out = static_cast<IntT>(v);
    return CborError::Ok;
}

CborError decode_wire_node(CborReader& r, WireNode& out, uint8_t depth) noexcept {
    if (depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    SceneKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (key_switch(is_neg, arg)) {
            case 0: {
                uint8_t k = 0;
                if (auto e = read_u<uint8_t>(r, k, 7u); e != CborError::Ok) return e;
                out.kind = static_cast<WireNodeKind>(k);
                break;
            }
            case 1:
                if (auto e = read_i<int16_t>(r, out.parent_idx); e != CborError::Ok) return e;
                if (out.parent_idx < -1 ||
                    out.parent_idx >= static_cast<int16_t>(kMaxNodesPerComposite)) {
                    return CborError::OutOfRange;
                }
                break;
            case 2:
                if (auto e = read_str(r, out.id, 1u); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_str(r, out.text, 0u); e != CborError::Ok) return e;
                break;
            case 4: {
                uint32_t rgb = 0;
                if (auto e = read_u<uint32_t>(r, rgb, kMaxSceneRgb24); e != CborError::Ok) return e;
                out.bg_rgb = rgb;
                break;
            }
            case 5: {
                uint32_t rgb = 0;
                if (auto e = read_u<uint32_t>(r, rgb, kMaxSceneRgb24); e != CborError::Ok) return e;
                out.fg_rgb = rgb;
                break;
            }
            case 6:
                if (auto e = read_u<uint8_t>(r, out.grow, kMaxNodeGrow); e != CborError::Ok) return e;
                break;
            case 7:
                if (auto e = read_u<uint16_t>(r, out.w_px, kMaxNodeWidthPx); e != CborError::Ok) return e;
                break;
            case 8:
                if (auto e = read_u<uint16_t>(r, out.h_px, kMaxNodeHeightPx); e != CborError::Ok) return e;
                break;
            case 9:
                if (auto e = read_u<uint8_t>(r, out.gap_px, kMaxNodeGapPx); e != CborError::Ok) return e;
                break;
            case 10:
                if (auto e = read_u<uint8_t>(r, out.pad_px, kMaxNodePadPx); e != CborError::Ok) return e;
                break;
            case 11: {
                uint8_t fs = 0;
                if (auto e = read_u<uint8_t>(r, fs, 32u); e != CborError::Ok) return e;
                if (!is_valid_node_font_size(fs)) return CborError::OutOfRange;
                out.font_size = fs;
                break;
            }
            case 12:
                if (auto e = r.read_bool(out.vertical); e != CborError::Ok) return e;
                break;
            case 13:
                if (auto e = read_i<int32_t>(r, out.value); e != CborError::Ok) return e;
                break;
            case 14:
                if (auto e = read_i<int32_t>(r, out.min_value); e != CborError::Ok) return e;
                break;
            case 15:
                if (auto e = read_i<int32_t>(r, out.max_value); e != CborError::Ok) return e;
                break;
            case 16: {
                std::span<const uint8_t> raw{};
                if (auto e = r.read_bytes(raw); e != CborError::Ok) return e;
                if (raw.size() != 16u) return CborError::InvalidLength;
                std::array<uint8_t, 16> h{};
                std::memcpy(h.data(), raw.data(), 16u);
                if (is_all_zero_16(h)) {
                    out.img_hash16.reset();
                } else {
                    out.img_hash16 = h;
                }
                break;
            }
            case 17:
                if (auto e = read_u<uint8_t>(r, out.align_main, kMaxNodeAlignMain); e != CborError::Ok) return e;
                break;
            case 18:
                if (auto e = read_u<uint8_t>(r, out.align_cross, kMaxNodeAlignCross); e != CborError::Ok) return e;
                break;
            case 19:
                if (auto e = read_u<uint8_t>(r, out.text_align, kMaxNodeTextAlign); e != CborError::Ok) return e;
                break;
            case 20:
                if (auto e = read_u<uint8_t>(r, out.image_fit, kMaxNodeImageFit); e != CborError::Ok) return e;
                break;
            case 21:
                if (auto e = read_u<uint8_t>(r, out.radius_px, kMaxRadiusPx); e != CborError::Ok) return e;
                break;
            case 22:
                if (auto e = read_u<uint8_t>(r, out.border_px, kMaxBorderPx); e != CborError::Ok) return e;
                break;
            case 23:
                if (auto e = read_u<uint32_t>(r, out.border_rgb, kMaxSceneRgb24); e != CborError::Ok) return e;
                break;
            case 24:
                if (auto e = read_u<uint8_t>(r, out.pad_x_px, kMaxNodePadPx); e != CborError::Ok) return e;
                break;
            case 25:
                if (auto e = read_u<uint8_t>(r, out.pad_y_px, kMaxNodePadPx); e != CborError::Ok) return e;
                break;
            case 26:
                if (auto e = read_u<uint16_t>(r, out.layout_flags); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!seen.has(0u)) return CborError::MissingRequiredField;
    if (!is_valid_node_font_size(out.font_size)) return CborError::OutOfRange;

    const bool has_min = seen.has(14u);
    const bool has_max = seen.has(15u);
    if (has_min && has_max) {
        if (out.min_value > out.max_value) return CborError::OutOfRange;
    } else if (has_min) {
        if (out.min_value > out.max_value) {
            out.max_value = out.min_value;
        }
    } else if (has_max) {
        if (out.max_value < out.min_value) {
            out.min_value = out.max_value;
        }
    }
    return CborError::Ok;
}

CborError validate_composite_tree(const WireTab& tab,
                                  uint16_t node_offset,
                                  uint16_t node_count) noexcept {
    if (node_count == 0u || node_count > kMaxNodesPerComposite) {
        return CborError::InvalidLength;
    }
    if (tab.composite_node_count > kMaxCompositeNodesPerTab ||
        static_cast<size_t>(node_offset) + static_cast<size_t>(node_count) >
            static_cast<size_t>(tab.composite_node_count)) {
        return CborError::OutOfRange;
    }

    std::array<uint8_t, kMaxNodesPerComposite> depths{};
    for (size_t local_idx = 0; local_idx < static_cast<size_t>(node_count); ++local_idx) {
        const WireNode& n = tab.composite_nodes[static_cast<size_t>(node_offset) + local_idx];
        if (static_cast<uint8_t>(n.kind) > 7u) return CborError::OutOfRange;
        if (n.id.view().find('\0') != std::string_view::npos ||
            n.text.view().find('\0') != std::string_view::npos) {
            return CborError::InvalidUtf8;
        }
        if ((n.bg_rgb.has_value() && *n.bg_rgb > kMaxSceneRgb24) ||
            (n.fg_rgb.has_value() && *n.fg_rgb > kMaxSceneRgb24)) {
            return CborError::OutOfRange;
        }
        if (n.grow > kMaxNodeGrow || n.w_px > kMaxNodeWidthPx || n.h_px > kMaxNodeHeightPx ||
            n.gap_px > kMaxNodeGapPx || n.pad_px > kMaxNodePadPx ||
            !is_valid_node_font_size(n.font_size) || n.min_value > n.max_value ||
            n.align_main > kMaxNodeAlignMain || n.align_cross > kMaxNodeAlignCross ||
            n.text_align > kMaxNodeTextAlign || n.image_fit > kMaxNodeImageFit ||
            (n.radius_px != kRadiusDefault && n.radius_px > kMaxRadiusPx) ||
            (n.border_px != kBorderDefault && n.border_px > kMaxBorderPx) ||
            (n.border_rgb != kBorderRgbDefault && n.border_rgb > kMaxSceneRgb24) ||
            (n.pad_x_px != kPadAxisDefault && n.pad_x_px > kMaxNodePadPx) ||
            (n.pad_y_px != kPadAxisDefault && n.pad_y_px > kMaxNodePadPx)) {
            return CborError::OutOfRange;
        }

        if (local_idx == 0u) {
            if (n.parent_idx != -1) return CborError::OutOfRange;
            depths[0] = 0u;
        } else {
            if (n.parent_idx < 0 || static_cast<size_t>(n.parent_idx) >= local_idx) {
                return CborError::OutOfRange;
            }
            const size_t p_local = static_cast<size_t>(n.parent_idx);
            const WireNode& parent =
                tab.composite_nodes[static_cast<size_t>(node_offset) + p_local];
            if (!is_composite_container(parent.kind)) {
                return CborError::OutOfRange;
            }
            const uint8_t d = static_cast<uint8_t>(depths[p_local] + 1u);
            if (d > kMaxCompositeDepth) {
                return CborError::OutOfRange;
            }
            depths[local_idx] = d;
        }
    }
    return CborError::Ok;
}

CborError decode_wire_widget(CborReader& r,
                             WireWidget& out,
                             WireTab& tab,
                             uint8_t depth) noexcept {
    const uint16_t saved_node_count = tab.composite_node_count;
    struct WidgetNodeRollback {
        WireTab& tab;
        WireWidget& out;
        uint16_t saved;
        bool committed = false;
        ~WidgetNodeRollback() noexcept {
            if (!committed) {
                tab.composite_node_count = saved;
                out.node_offset          = 0u;
                out.node_count           = 0u;
            }
        }
    } rollback{tab, out, saved_node_count};

    if (depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    SceneKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (key_switch(is_neg, arg)) {
            case 0:
                if (auto e = read_str(r, out.id, 1u); e != CborError::Ok) return e;
                break;
            case 1: {
                uint8_t k = 0;
                if (auto e = read_u<uint8_t>(r, k, 5u); e != CborError::Ok) return e;
                out.kind = static_cast<WireWidgetKind>(k);
                break;
            }
            case 2:
                if (auto e = read_u<uint8_t>(r, out.col, kMaxColsPerTab); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_u<uint8_t>(r, out.row, kMaxRowsPerTab); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = read_u<uint8_t>(r, out.col_span, kMaxColsPerTab); e != CborError::Ok) return e;
                break;
            case 5:
                if (auto e = read_u<uint8_t>(r, out.row_span, kMaxRowsPerTab); e != CborError::Ok) return e;
                break;
            case 6:
                if (auto e = read_str(r, out.label, 0u); e != CborError::Ok) return e;
                break;
            case 7: {
                out.sublabel.emplace();
                if (auto e = read_str(r, *out.sublabel, 0u); e != CborError::Ok) {
                    out.sublabel.reset();
                    return e;
                }
                break;
            }
            case 8:
                if (auto e = read_u<uint32_t>(r, out.bg_rgb, kMaxSceneRgb24); e != CborError::Ok) return e;
                break;
            case 9:
                if (auto e = read_u<uint32_t>(r, out.fg_rgb, kMaxSceneRgb24); e != CborError::Ok) return e;
                break;
            case 10: {
                int32_t v = 0;
                if (auto e = read_i(r, v); e != CborError::Ok) return e;
                out.initial_value = v;
                break;
            }
            case 11: {
                int32_t v = 0;
                if (auto e = read_i(r, v); e != CborError::Ok) return e;
                out.min_value = v;
                break;
            }
            case 12: {
                int32_t v = 0;
                if (auto e = read_i(r, v); e != CborError::Ok) return e;
                out.max_value = v;
                break;
            }
            case 13: {
                std::span<const uint8_t> raw{};
                if (auto e = r.read_bytes(raw); e != CborError::Ok) return e;
                if (raw.size() != 16u) return CborError::InvalidLength;
                std::array<uint8_t, 16> h{};
                std::memcpy(h.data(), raw.data(), 16u);
                if (is_all_zero_16(h)) {
                    out.img_hash16.reset();
                } else {
                    out.img_hash16 = h;
                }
                break;
            }
            case 14: {
                if (next_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
                size_t arr_len = 0;
                if (auto e = r.read_array_header(arr_len); e != CborError::Ok) return e;
                if (arr_len == 0u || arr_len > kMaxNodesPerComposite) {
                    return CborError::InvalidLength;
                }
                if (static_cast<size_t>(tab.composite_node_count) + arr_len >
                    kMaxCompositeNodesPerTab) {
                    return CborError::InvalidLength;
                }
                const uint16_t start_offset = tab.composite_node_count;
                const uint8_t elem_depth    = static_cast<uint8_t>(next_depth + 1u);
                for (size_t j = 0; j < arr_len; ++j) {
                    WireNode& node_slot =
                        tab.composite_nodes[static_cast<size_t>(start_offset) + j];
                    if (auto e = decode_wire_node(r, node_slot, elem_depth); e != CborError::Ok) {
                        return e;
                    }
                }
                out.node_offset          = start_offset;
                out.node_count           = static_cast<uint16_t>(arr_len);
                tab.composite_node_count = static_cast<uint16_t>(start_offset + arr_len);
                break;
            }
            case 15:
                if (auto e = read_u<uint8_t>(r, out.radius_px, kMaxRadiusPx); e != CborError::Ok) return e;
                break;
            case 16:
                if (auto e = read_u<uint8_t>(r, out.border_px, kMaxBorderPx); e != CborError::Ok) return e;
                break;
            case 17:
                if (auto e = read_u<uint32_t>(r, out.border_rgb, kMaxSceneRgb24); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    // Required wire_widget keys: 0, 1, 2, 3, 4, 5, 6, 8, 9
    constexpr uint64_t kReq = (1ull << 0) | (1ull << 1) | (1ull << 2) | (1ull << 3) |
                              (1ull << 4) | (1ull << 5) | (1ull << 6) | (1ull << 8) | (1ull << 9);
    if ((seen.low_mask & kReq) != kReq) return CborError::MissingRequiredField;
    if (out.col_span == 0u || out.row_span == 0u) return CborError::OutOfRange;
    if (out.min_value.has_value() && out.max_value.has_value() &&
        *out.min_value > *out.max_value) {
        return CborError::OutOfRange;
    }

    if (out.kind == WireWidgetKind::Composite) {
        if (!seen.has(14u)) return CborError::MissingRequiredField;
        if (auto e = validate_composite_tree(tab, out.node_offset, out.node_count);
            e != CborError::Ok) {
            return e;
        }
    } else if (seen.has(14u)) {
        return CborError::OutOfRange;
    }

    rollback.committed = true;
    return CborError::Ok;
}

CborError decode_wire_tab(CborReader& r, WireTab& out, uint8_t depth) noexcept {
    if (depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    SceneKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (key_switch(is_neg, arg)) {
            case 0:
                if (auto e = read_str(r, out.id, 1u); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_str(r, out.title, 1u); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_u<uint8_t>(r, out.cols, kMaxColsPerTab); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_u<uint8_t>(r, out.rows, kMaxRowsPerTab); e != CborError::Ok) return e;
                break;
            case 4: {
                if (next_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
                size_t arr_len = 0;
                if (auto e = r.read_array_header(arr_len); e != CborError::Ok) return e;
                if (arr_len > kMaxWidgetsPerTab) return CborError::InvalidLength;
                const uint8_t elem_depth = static_cast<uint8_t>(next_depth + 1u);
                for (size_t j = 0; j < arr_len; ++j) {
                    if (out.widgets.len >= kMaxWidgetsPerTab) return CborError::InvalidLength;
                    WireWidget& slot = out.widgets.items[out.widgets.len];
                    if (auto e = decode_wire_widget(r, slot, out, elem_depth); e != CborError::Ok) {
                        return e;
                    }
                    ++out.widgets.len;
                }
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if ((seen.low_mask & 0x1Fu) != 0x1Fu) return CborError::MissingRequiredField;
    if (out.cols == 0u || out.rows == 0u) return CborError::OutOfRange;

    // Validate every widget fits within tab grid bounds
    for (size_t i = 0; i < out.widgets.size(); ++i) {
        const WireWidget& w = out.widgets[i];
        if (static_cast<uint16_t>(w.col) + static_cast<uint16_t>(w.col_span) >
                static_cast<uint16_t>(out.cols) ||
            static_cast<uint16_t>(w.row) + static_cast<uint16_t>(w.row_span) >
                static_cast<uint16_t>(out.rows)) {
            return CborError::OutOfRange;
        }
    }
    return CborError::Ok;
}

CborError validate_unique_ids(const WireSceneDocument& doc) noexcept {
    // O(N^2) over small bounded counts with zero heap allocation.
    for (size_t i = 0; i < doc.tabs.size(); ++i) {
        for (size_t j = i + 1u; j < doc.tabs.size(); ++j) {
            if (doc.tabs[i].id.view() == doc.tabs[j].id.view()) {
                return CborError::DuplicateKey;
            }
        }
    }

    auto has_id_in_tab = [](const WireTab& tab,
                            std::string_view needle,
                            size_t widget_start,
                            size_t node_start) noexcept -> bool {
        for (size_t wi = widget_start; wi < tab.widgets.size(); ++wi) {
            if (needle == tab.widgets[wi].id.view()) return true;
        }
        const size_t nc = tab.composite_node_count <= kMaxCompositeNodesPerTab
                              ? static_cast<size_t>(tab.composite_node_count)
                              : kMaxCompositeNodesPerTab;
        for (size_t ni = node_start; ni < nc; ++ni) {
            if (!tab.composite_nodes[ni].id.empty() &&
                needle == tab.composite_nodes[ni].id.view()) {
                return true;
            }
        }
        return false;
    };

    for (size_t ti = 0; ti < doc.tabs.size(); ++ti) {
        const auto& tab_a = doc.tabs[ti];
        for (size_t wi = 0; wi < tab_a.widgets.size(); ++wi) {
            const std::string_view id_a = tab_a.widgets[wi].id.view();
            if (has_id_in_tab(tab_a, id_a, wi + 1u, 0u)) return CborError::DuplicateKey;
            for (size_t tj = ti + 1u; tj < doc.tabs.size(); ++tj) {
                if (has_id_in_tab(doc.tabs[tj], id_a, 0u, 0u)) return CborError::DuplicateKey;
            }
        }
        const size_t nc_a = tab_a.composite_node_count <= kMaxCompositeNodesPerTab
                                ? static_cast<size_t>(tab_a.composite_node_count)
                                : kMaxCompositeNodesPerTab;
        for (size_t ni = 0; ni < nc_a; ++ni) {
            if (tab_a.composite_nodes[ni].id.empty()) continue;
            const std::string_view id_a = tab_a.composite_nodes[ni].id.view();
            if (has_id_in_tab(tab_a, id_a, tab_a.widgets.size(), ni + 1u)) {
                return CborError::DuplicateKey;
            }
            for (size_t tj = ti + 1u; tj < doc.tabs.size(); ++tj) {
                if (has_id_in_tab(doc.tabs[tj], id_a, 0u, 0u)) return CborError::DuplicateKey;
            }
        }
    }
    return CborError::Ok;
}

CborError encode_wire_node(CborWriter& w, const WireNode& n) noexcept {
    if (static_cast<uint8_t>(n.kind) > 7u) return CborError::OutOfRange;
    if (n.id.view().find('\0') != std::string_view::npos ||
        n.text.view().find('\0') != std::string_view::npos) {
        return CborError::InvalidUtf8;
    }
    if ((n.bg_rgb.has_value() && *n.bg_rgb > kMaxSceneRgb24) ||
        (n.fg_rgb.has_value() && *n.fg_rgb > kMaxSceneRgb24)) {
        return CborError::OutOfRange;
    }
    if (n.grow > kMaxNodeGrow || n.w_px > kMaxNodeWidthPx || n.h_px > kMaxNodeHeightPx ||
        n.gap_px > kMaxNodeGapPx || n.pad_px > kMaxNodePadPx ||
        !is_valid_node_font_size(n.font_size) || n.min_value > n.max_value ||
        n.align_main > kMaxNodeAlignMain || n.align_cross > kMaxNodeAlignCross ||
        n.text_align > kMaxNodeTextAlign || n.image_fit > kMaxNodeImageFit ||
        (n.radius_px != kRadiusDefault && n.radius_px > kMaxRadiusPx) ||
        (n.border_px != kBorderDefault && n.border_px > kMaxBorderPx) ||
        (n.border_rgb != kBorderRgbDefault && n.border_rgb > kMaxSceneRgb24) ||
        (n.pad_x_px != kPadAxisDefault && n.pad_x_px > kMaxNodePadPx) ||
        (n.pad_y_px != kPadAxisDefault && n.pad_y_px > kMaxNodePadPx)) {
        return CborError::OutOfRange;
    }

    const bool has_parent       = (n.parent_idx >= 0);
    const bool has_id           = !n.id.empty();
    const bool has_text         = !n.text.empty();
    const bool has_bg           = n.bg_rgb.has_value();
    const bool has_fg           = n.fg_rgb.has_value();
    const bool has_grow         = (n.grow > 0u);
    const bool has_w            = (n.w_px > 0u);
    const bool has_h            = (n.h_px > 0u);
    const bool has_gap          = (n.gap_px > 0u);
    const bool has_pad          = (n.pad_px > 0u);
    const bool has_font         = (n.font_size > 0u);
    const bool has_vert         = n.vertical;
    const bool is_ranged        = (n.kind == WireNodeKind::Slider || n.kind == WireNodeKind::Bar);
    const bool has_val          = is_ranged || (n.value != 0);
    const bool has_min          = is_ranged || (n.min_value != 0);
    const bool has_max          = is_ranged || (n.max_value != 1000);
    const bool has_img          = n.img_hash16.has_value() && !is_all_zero_16(*n.img_hash16);
    const bool has_align_main   = (n.align_main != 0u);
    const bool has_align_cross  = (n.align_cross != 0u);
    const bool has_text_align   = (n.text_align != 0u);
    const bool has_image_fit    = (n.image_fit != 0u);
    const bool has_radius       = (n.radius_px != kRadiusDefault);
    const bool has_border_px    = (n.border_px != kBorderDefault);
    const bool has_border_rgb   = (n.border_rgb != kBorderRgbDefault);
    const bool has_pad_x        = (n.pad_x_px != kPadAxisDefault);
    const bool has_pad_y        = (n.pad_y_px != kPadAxisDefault);
    const bool has_layout_flags = (n.layout_flags != 0u);

    const size_t map_len = 1u +
                           (has_parent ? 1u : 0u) + (has_id ? 1u : 0u) +
                           (has_text ? 1u : 0u) + (has_bg ? 1u : 0u) +
                           (has_fg ? 1u : 0u) + (has_grow ? 1u : 0u) +
                           (has_w ? 1u : 0u) + (has_h ? 1u : 0u) +
                           (has_gap ? 1u : 0u) + (has_pad ? 1u : 0u) +
                           (has_font ? 1u : 0u) + (has_vert ? 1u : 0u) +
                           (has_val ? 1u : 0u) + (has_min ? 1u : 0u) +
                           (has_max ? 1u : 0u) + (has_img ? 1u : 0u) +
                           (has_align_main ? 1u : 0u) + (has_align_cross ? 1u : 0u) +
                           (has_text_align ? 1u : 0u) + (has_image_fit ? 1u : 0u) +
                           (has_radius ? 1u : 0u) + (has_border_px ? 1u : 0u) +
                           (has_border_rgb ? 1u : 0u) + (has_pad_x ? 1u : 0u) +
                           (has_pad_y ? 1u : 0u) + (has_layout_flags ? 1u : 0u);

    if (auto e = w.write_map_header(map_len); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(n.kind)); e != CborError::Ok) return e;
    if (has_parent) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_int(n.parent_idx); e != CborError::Ok) return e;
    }
    if (has_id) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(n.id.view()); e != CborError::Ok) return e;
    }
    if (has_text) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_text(n.text.view()); e != CborError::Ok) return e;
    }
    if (has_bg) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*n.bg_rgb); e != CborError::Ok) return e;
    }
    if (has_fg) {
        if (auto e = w.write_uint(5); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*n.fg_rgb); e != CborError::Ok) return e;
    }
    if (has_grow) {
        if (auto e = w.write_uint(6); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.grow); e != CborError::Ok) return e;
    }
    if (has_w) {
        if (auto e = w.write_uint(7); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.w_px); e != CborError::Ok) return e;
    }
    if (has_h) {
        if (auto e = w.write_uint(8); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.h_px); e != CborError::Ok) return e;
    }
    if (has_gap) {
        if (auto e = w.write_uint(9); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.gap_px); e != CborError::Ok) return e;
    }
    if (has_pad) {
        if (auto e = w.write_uint(10); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.pad_px); e != CborError::Ok) return e;
    }
    if (has_font) {
        if (auto e = w.write_uint(11); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.font_size); e != CborError::Ok) return e;
    }
    if (has_vert) {
        if (auto e = w.write_uint(12); e != CborError::Ok) return e;
        if (auto e = w.write_bool(n.vertical); e != CborError::Ok) return e;
    }
    if (has_val) {
        if (auto e = w.write_uint(13); e != CborError::Ok) return e;
        if (auto e = w.write_int(n.value); e != CborError::Ok) return e;
    }
    if (has_min) {
        if (auto e = w.write_uint(14); e != CborError::Ok) return e;
        if (auto e = w.write_int(n.min_value); e != CborError::Ok) return e;
    }
    if (has_max) {
        if (auto e = w.write_uint(15); e != CborError::Ok) return e;
        if (auto e = w.write_int(n.max_value); e != CborError::Ok) return e;
    }
    if (has_img) {
        if (auto e = w.write_uint(16); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*n.img_hash16); e != CborError::Ok) return e;
    }
    if (has_align_main) {
        if (auto e = w.write_uint(17); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.align_main); e != CborError::Ok) return e;
    }
    if (has_align_cross) {
        if (auto e = w.write_uint(18); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.align_cross); e != CborError::Ok) return e;
    }
    if (has_text_align) {
        if (auto e = w.write_uint(19); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.text_align); e != CborError::Ok) return e;
    }
    if (has_image_fit) {
        if (auto e = w.write_uint(20); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.image_fit); e != CborError::Ok) return e;
    }
    if (has_radius) {
        if (auto e = w.write_uint(21); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.radius_px); e != CborError::Ok) return e;
    }
    if (has_border_px) {
        if (auto e = w.write_uint(22); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.border_px); e != CborError::Ok) return e;
    }
    if (has_border_rgb) {
        if (auto e = w.write_uint(23); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.border_rgb); e != CborError::Ok) return e;
    }
    if (has_pad_x) {
        if (auto e = w.write_uint(24); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.pad_x_px); e != CborError::Ok) return e;
    }
    if (has_pad_y) {
        if (auto e = w.write_uint(25); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.pad_y_px); e != CborError::Ok) return e;
    }
    if (has_layout_flags) {
        if (auto e = w.write_uint(26); e != CborError::Ok) return e;
        if (auto e = w.write_uint(n.layout_flags); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_wire_widget(CborWriter& w, const WireWidget& v, const WireTab& tab) noexcept {
    if (v.id.empty()) return CborError::InvalidLength;
    if (static_cast<uint8_t>(v.kind) > 5u) return CborError::OutOfRange;
    if (v.col_span == 0u || v.row_span == 0u) return CborError::OutOfRange;
    if (v.bg_rgb > kMaxSceneRgb24 || v.fg_rgb > kMaxSceneRgb24) return CborError::OutOfRange;
    if (v.min_value.has_value() && v.max_value.has_value() && *v.min_value > *v.max_value) {
        return CborError::OutOfRange;
    }
    if ((v.radius_px != kRadiusDefault && v.radius_px > kMaxRadiusPx) ||
        (v.border_px != kBorderDefault && v.border_px > kMaxBorderPx) ||
        (v.border_rgb != kBorderRgbDefault && v.border_rgb > kMaxSceneRgb24)) {
        return CborError::OutOfRange;
    }

    const bool is_composite = (v.kind == WireWidgetKind::Composite);
    if (is_composite) {
        if (auto e = validate_composite_tree(tab, v.node_offset, v.node_count);
            e != CborError::Ok) {
            return e;
        }
    } else if (v.node_count != 0u) {
        return CborError::OutOfRange;
    }

    const bool has_radius     = (v.radius_px != kRadiusDefault);
    const bool has_border_px  = (v.border_px != kBorderDefault);
    const bool has_border_rgb = (v.border_rgb != kBorderRgbDefault);

    const size_t n = 9u +
                     (v.sublabel.has_value() ? 1u : 0u) +
                     (v.initial_value.has_value() ? 1u : 0u) +
                     (v.min_value.has_value() ? 1u : 0u) +
                     (v.max_value.has_value() ? 1u : 0u) +
                     (v.img_hash16.has_value() ? 1u : 0u) +
                     (is_composite ? 1u : 0u) +
                     (has_radius ? 1u : 0u) +
                     (has_border_px ? 1u : 0u) +
                     (has_border_rgb ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.kind)); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.col); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.row); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.col_span); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.row_span); e != CborError::Ok) return e;
    if (auto e = w.write_uint(6); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.label.view()); e != CborError::Ok) return e;
    if (v.sublabel.has_value()) {
        if (auto e = w.write_uint(7); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.sublabel->view()); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(8); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.bg_rgb); e != CborError::Ok) return e;
    if (auto e = w.write_uint(9); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.fg_rgb); e != CborError::Ok) return e;
    if (v.initial_value.has_value()) {
        if (auto e = w.write_uint(10); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.initial_value); e != CborError::Ok) return e;
    }
    if (v.min_value.has_value()) {
        if (auto e = w.write_uint(11); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.min_value); e != CborError::Ok) return e;
    }
    if (v.max_value.has_value()) {
        if (auto e = w.write_uint(12); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.max_value); e != CborError::Ok) return e;
    }
    if (v.img_hash16.has_value()) {
        if (auto e = w.write_uint(13); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*v.img_hash16); e != CborError::Ok) return e;
    }
    if (is_composite) {
        if (auto e = w.write_uint(14); e != CborError::Ok) return e;
        if (auto e = w.write_array_header(v.node_count); e != CborError::Ok) return e;
        for (size_t j = 0; j < static_cast<size_t>(v.node_count); ++j) {
            const WireNode& node =
                tab.composite_nodes[static_cast<size_t>(v.node_offset) + j];
            if (auto e = encode_wire_node(w, node); e != CborError::Ok) return e;
        }
    }
    if (has_radius) {
        if (auto e = w.write_uint(15); e != CborError::Ok) return e;
        if (auto e = w.write_uint(v.radius_px); e != CborError::Ok) return e;
    }
    if (has_border_px) {
        if (auto e = w.write_uint(16); e != CborError::Ok) return e;
        if (auto e = w.write_uint(v.border_px); e != CborError::Ok) return e;
    }
    if (has_border_rgb) {
        if (auto e = w.write_uint(17); e != CborError::Ok) return e;
        if (auto e = w.write_uint(v.border_rgb); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

}  // namespace

// ============================================================================
// WireSceneDocument
// ============================================================================

WireWidget* WireSceneDocument::find_widget(std::string_view widget_id) noexcept {
    for (size_t t = 0; t < tabs.size(); ++t) {
        for (size_t w = 0; w < tabs[t].widgets.size(); ++w) {
            if (tabs[t].widgets[w].id.view() == widget_id) {
                return &tabs[t].widgets[w];
            }
        }
    }
    return nullptr;
}

const WireWidget* WireSceneDocument::find_widget(std::string_view widget_id) const noexcept {
    for (size_t t = 0; t < tabs.size(); ++t) {
        for (size_t w = 0; w < tabs[t].widgets.size(); ++w) {
            if (tabs[t].widgets[w].id.view() == widget_id) {
                return &tabs[t].widgets[w];
            }
        }
    }
    return nullptr;
}

WireNode* WireSceneDocument::find_composite_node(std::string_view node_id) noexcept {
    if (node_id.empty()) return nullptr;
    for (size_t t = 0; t < tabs.size(); ++t) {
        WireTab& tab   = tabs[t];
        const size_t n = tab.composite_node_count <= kMaxCompositeNodesPerTab
                             ? static_cast<size_t>(tab.composite_node_count)
                             : kMaxCompositeNodesPerTab;
        for (size_t i = 0; i < n; ++i) {
            if (!tab.composite_nodes[i].id.empty() &&
                tab.composite_nodes[i].id.view() == node_id) {
                return &tab.composite_nodes[i];
            }
        }
    }
    return nullptr;
}

const WireNode* WireSceneDocument::find_composite_node(std::string_view node_id) const noexcept {
    if (node_id.empty()) return nullptr;
    for (size_t t = 0; t < tabs.size(); ++t) {
        const WireTab& tab = tabs[t];
        const size_t n     = tab.composite_node_count <= kMaxCompositeNodesPerTab
                                 ? static_cast<size_t>(tab.composite_node_count)
                                 : kMaxCompositeNodesPerTab;
        for (size_t i = 0; i < n; ++i) {
            if (!tab.composite_nodes[i].id.empty() &&
                tab.composite_nodes[i].id.view() == node_id) {
                return &tab.composite_nodes[i];
            }
        }
    }
    return nullptr;
}

std::optional<uint8_t> WireSceneDocument::find_tab_index(std::string_view tab_id) const noexcept {
    for (size_t t = 0; t < tabs.size(); ++t) {
        if (tabs[t].id.view() == tab_id) {
            return static_cast<uint8_t>(t);
        }
    }
    return std::nullopt;
}

CborError decode_wire_scene_document(std::span<const uint8_t> cbor,
                                     WireSceneDocument& out) noexcept {
    out.reset();
    struct DocRollback {
        WireSceneDocument& doc;
        bool committed = false;
        ~DocRollback() noexcept {
            if (!committed) {
                doc.reset();
            }
        }
    } rollback{out};

    if (cbor.empty()) return CborError::UnexpectedEof;
    CborReader r(cbor, kMaxSceneBytes);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    SceneKeyTracker seen{};

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (key_switch(is_neg, arg)) {
            case 0:
                if (auto e = read_u(r, out.schema_version); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = r.read_uint(out.revision); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_u(r, out.screen_w); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_u(r, out.screen_h); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = read_u(r, out.long_press_ms); e != CborError::Ok) return e;
                break;
            case 5: {
                size_t tab_count = 0;
                if (auto e = r.read_array_header(tab_count); e != CborError::Ok) return e;
                if (tab_count == 0u || tab_count > kMaxTabsPerScene) {
                    return CborError::InvalidLength;
                }
                for (size_t t = 0; t < tab_count; ++t) {
                    WireTab& tab = out.tabs.items[out.tabs.len];
                    if (auto e = decode_wire_tab(r, tab, 2u); e != CborError::Ok) return e;
                    ++out.tabs.len;
                }
                break;
            }
            case 6: {
                uint8_t idx = 0;
                if (auto e = read_u<uint8_t>(r, idx, static_cast<uint8_t>(kMaxTabsPerScene - 1u));
                    e != CborError::Ok) {
                    return e;
                }
                out.active_tab_index = idx;
                break;
            }
            default:
                if (auto e = r.skip_value(1u); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x3Fu) != 0x3Fu) return CborError::MissingRequiredField;
    if (out.schema_version != kWireSceneSchemaVersion) return CborError::OutOfRange;
    if (out.revision == 0u || out.screen_w == 0u || out.screen_h == 0u) {
        return CborError::OutOfRange;
    }
    if (out.tabs.empty()) return CborError::InvalidLength;
    if (out.active_tab_index.has_value() && *out.active_tab_index >= out.tabs.size()) {
        return CborError::OutOfRange;
    }
    if (auto e = validate_unique_ids(out); e != CborError::Ok) {
        return e;
    }
    rollback.committed = true;
    return CborError::Ok;
}

CborError encode_wire_scene_document(const WireSceneDocument& doc,
                                     std::span<uint8_t> out_buf,
                                     size_t& out_len) noexcept {
    out_len = 0;
    if (doc.schema_version != kWireSceneSchemaVersion || doc.revision == 0u ||
        doc.screen_w == 0u || doc.screen_h == 0u) {
        return CborError::OutOfRange;
    }
    if (doc.tabs.empty() || doc.tabs.size() > kMaxTabsPerScene) {
        return CborError::InvalidLength;
    }
    if (doc.active_tab_index.has_value() && *doc.active_tab_index >= doc.tabs.size()) {
        return CborError::OutOfRange;
    }
    if (auto e = validate_unique_ids(doc); e != CborError::Ok) return e;

    CborWriter w(out_buf, kMaxSceneBytes);
    const size_t map_fields = doc.active_tab_index.has_value() ? 7u : 6u;
    if (auto e = w.write_map_header(map_fields); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(doc.schema_version); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(doc.revision); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(doc.screen_w); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(doc.screen_h); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_uint(doc.long_press_ms); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    if (auto e = w.write_array_header(doc.tabs.size()); e != CborError::Ok) return e;

    for (size_t t = 0; t < doc.tabs.size(); ++t) {
        const WireTab& tab = doc.tabs[t];
        if (tab.id.empty() || tab.title.empty()) return CborError::InvalidLength;
        if (tab.cols == 0u || tab.cols > kMaxColsPerTab ||
            tab.rows == 0u || tab.rows > kMaxRowsPerTab) {
            return CborError::OutOfRange;
        }
        if (tab.widgets.size() > kMaxWidgetsPerTab) {
            return CborError::InvalidLength;
        }
        if (auto e = w.write_map_header(5); e != CborError::Ok) return e;
        if (auto e = w.write_uint(0); e != CborError::Ok) return e;
        if (auto e = w.write_text(tab.id.view()); e != CborError::Ok) return e;
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_text(tab.title.view()); e != CborError::Ok) return e;
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_uint(tab.cols); e != CborError::Ok) return e;
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_uint(tab.rows); e != CborError::Ok) return e;
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_array_header(tab.widgets.size()); e != CborError::Ok) return e;
        for (size_t i = 0; i < tab.widgets.size(); ++i) {
            const WireWidget& wid = tab.widgets[i];
            if (static_cast<uint16_t>(wid.col) + static_cast<uint16_t>(wid.col_span) >
                    static_cast<uint16_t>(tab.cols) ||
                static_cast<uint16_t>(wid.row) + static_cast<uint16_t>(wid.row_span) >
                    static_cast<uint16_t>(tab.rows)) {
                return CborError::OutOfRange;
            }
            if (auto e = encode_wire_widget(w, wid, tab); e != CborError::Ok) return e;
        }
    }

    if (doc.active_tab_index.has_value()) {
        if (auto e = w.write_uint(6); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*doc.active_tab_index); e != CborError::Ok) return e;
    }

    out_len = w.size();
    return CborError::Ok;
}

// ============================================================================
// TransactionalSceneReceiver
// ============================================================================

const char* scene_result_str(SceneResult r) noexcept {
    switch (r) {
        case SceneResult::Ok:                 return "ok";
        case SceneResult::InvalidState:       return "invalid_state";
        case SceneResult::RevMismatch:        return "rev_mismatch";
        case SceneResult::TooLarge:           return "too_large";
        case SceneResult::InvalidOffset:      return "invalid_offset";
        case SceneResult::IncompleteTransfer: return "incomplete_transfer";
        case SceneResult::DigestMismatch:     return "digest_mismatch";
        case SceneResult::DecodeFailed:       return "decode_failed";
        case SceneResult::StaleRevision:      return "stale_revision";
        default:                              return "unknown";
    }
}

TransactionalSceneReceiver::TransactionalSceneReceiver(
    WireSceneDocument& slot_a,
    WireSceneDocument& slot_b,
    std::span<uint8_t> staging_buf) noexcept
    : slots_{&slot_a, &slot_b}, staging_buf_(staging_buf) {}

void TransactionalSceneReceiver::abort_staging() noexcept {
    in_progress_  = false;
    staging_rev_  = 0;
    expected_len_ = 0;
    received_len_ = 0;
    expected_sha256_.fill(0u);
}

SceneResult TransactionalSceneReceiver::on_scene_begin(const SceneBegin& begin) noexcept {
    if (begin.rev == 0u || begin.total_len == 0u) {
        return SceneResult::InvalidState;
    }
    if (begin.total_len > staging_buf_.size() || begin.total_len > kMaxSceneBytes) {
        abort_staging();
        return SceneResult::TooLarge;
    }

    in_progress_     = true;
    staging_rev_     = begin.rev;
    expected_len_    = begin.total_len;
    received_len_    = 0u;
    expected_sha256_ = begin.sha256;
    return SceneResult::Ok;
}

SceneResult TransactionalSceneReceiver::on_scene_chunk(const SceneChunk& chunk) noexcept {
    if (!in_progress_) {
        return SceneResult::InvalidState;
    }
    if (chunk.rev != staging_rev_) {
        return SceneResult::RevMismatch;
    }
    if (chunk.offset != received_len_) {
        return SceneResult::InvalidOffset;
    }
    if (chunk.data.empty() || chunk.data.size() > static_cast<size_t>(expected_len_ - received_len_)) {
        return SceneResult::TooLarge;
    }

    std::memcpy(staging_buf_.data() + received_len_, chunk.data.data.data(), chunk.data.size());
    received_len_ += static_cast<uint32_t>(chunk.data.size());
    return SceneResult::Ok;
}

SceneResult TransactionalSceneReceiver::on_scene_commit(const SceneCommit& commit) noexcept {
    if (!in_progress_) {
        return SceneResult::InvalidState;
    }
    if (commit.rev != staging_rev_) {
        return SceneResult::RevMismatch;
    }
    if (received_len_ != expected_len_) {
        abort_staging();
        return SceneResult::IncompleteTransfer;
    }

    const std::span<const uint8_t> staged(staging_buf_.data(), expected_len_);
    const auto actual_sha = sha256(staged);
    if (!ct_eq_32(actual_sha, expected_sha256_)) {
        abort_staging();
        return SceneResult::DigestMismatch;
    }

    // Decode & validate into the INACTIVE candidate slot so active scene is never corrupted.
    const uint8_t candidate_idx = static_cast<uint8_t>(1u - active_idx_);
    WireSceneDocument& candidate = *slots_[candidate_idx];
    if (decode_wire_scene_document(staged, candidate) != CborError::Ok) {
        abort_staging();
        return SceneResult::DecodeFailed;
    }
    if (candidate.revision != staging_rev_) {
        abort_staging();
        return SceneResult::RevMismatch;
    }

    // Atomic commit swap!
    active_idx_    = candidate_idx;
    has_active_    = true;
    active_sha256_ = expected_sha256_;
    abort_staging();
    return SceneResult::Ok;
}

SceneResult TransactionalSceneReceiver::apply_widget_patch(
    const WidgetPatch& patch,
    size_t* out_applied,
    std::optional<uint8_t>* out_switched_tab) noexcept {
    if (out_applied != nullptr) {
        *out_applied = 0;
    }
    if (out_switched_tab != nullptr) {
        out_switched_tab->reset();
    }
    if (!has_active_ || patch.base_rev != slots_[active_idx_]->revision) {
        return SceneResult::StaleRevision;
    }

    WireSceneDocument& doc = *slots_[active_idx_];
    size_t applied = 0;

    for (size_t i = 0; i < patch.deltas.size(); ++i) {
        const WidgetDelta& d = patch.deltas[i];
        if (WireWidget* target = doc.find_widget(d.widget_id.view()); target != nullptr) {
            if (d.label.has_value())          target->label          = *d.label;
            if (d.sublabel.has_value())       target->sublabel       = *d.sublabel;
            if (d.bg_rgb.has_value())         target->bg_rgb         = *d.bg_rgb;
            if (d.fg_rgb.has_value())         target->fg_rgb         = *d.fg_rgb;
            if (d.value.has_value())          target->initial_value  = *d.value;
            if (d.sparkline_push.has_value()) target->sparkline_last = *d.sparkline_push;
            if (d.img_hash16.has_value()) {
                if (is_all_zero_16(*d.img_hash16)) {
                    target->img_hash16.reset();
                } else {
                    target->img_hash16 = *d.img_hash16;
                }
            }
            if (d.active.has_value())         target->active         = *d.active;
            if (d.visible.has_value())        target->visible        = *d.visible;
            if (d.enabled.has_value())        target->enabled        = *d.enabled;
            ++applied;
        } else if (WireNode* node = doc.find_composite_node(d.widget_id.view());
                   node != nullptr) {
            if (d.label.has_value())          node->text             = *d.label;
            if (d.bg_rgb.has_value())         node->bg_rgb           = *d.bg_rgb;
            if (d.fg_rgb.has_value())         node->fg_rgb           = *d.fg_rgb;
            if (d.value.has_value())          node->value            = *d.value;
            if (d.img_hash16.has_value()) {
                if (is_all_zero_16(*d.img_hash16)) {
                    node->img_hash16.reset();
                } else {
                    node->img_hash16 = *d.img_hash16;
                }
            }
            if (d.active.has_value())         node->active           = *d.active;
            if (d.visible.has_value())        node->visible          = *d.visible;
            if (d.enabled.has_value())        node->enabled          = *d.enabled;
            ++applied;
        }
    }

    if (patch.active_tab_id.has_value()) {
        if (const auto tab_idx = doc.find_tab_index(patch.active_tab_id->view());
            tab_idx.has_value()) {
            doc.active_tab_index = *tab_idx;
            if (out_switched_tab != nullptr) {
                *out_switched_tab = *tab_idx;
            }
        }
    }

    if (out_applied != nullptr) {
        *out_applied = applied;
    }
    return SceneResult::Ok;
}

}  // namespace openplaten
