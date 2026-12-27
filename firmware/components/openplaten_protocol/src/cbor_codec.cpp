#include "openplaten/cbor_codec.hpp"
#include "openplaten/auth.hpp"

#include <limits>

namespace openplaten {

namespace {

constexpr uint8_t kMajorUint   = 0u;
constexpr uint8_t kMajorNint   = 1u;
constexpr uint8_t kMajorBytes  = 2u;
constexpr uint8_t kMajorText   = 3u;
constexpr uint8_t kMajorArray  = 4u;
constexpr uint8_t kMajorMap    = 5u;
constexpr uint8_t kMajorTag    = 6u;
constexpr uint8_t kMajorSimple = 7u;

constexpr uint32_t kMaxRgb24 = 0x00FFFFFFu;

/// Strict RFC 3629 UTF-8 validation (zero allocation).
/// Rejects overlong sequences, UTF-16 surrogates (U+D800..U+DFFF), codepoints > U+10FFFF,
/// truncated multibyte sequences, and stray continuation bytes.
[[nodiscard]] bool is_valid_utf8(std::span<const uint8_t> bytes) noexcept {
    size_t i = 0;
    const size_t n = bytes.size();
    while (i < n) {
        const uint8_t b0 = bytes[i];
        if (b0 <= 0x7Fu) {
            ++i;
            continue;
        }
        if (b0 >= 0xC2u && b0 <= 0xDFu) {
            if (n - i < 2u) return false;
            const uint8_t b1 = bytes[i + 1u];
            if ((b1 & 0xC0u) != 0x80u) return false;
            i += 2u;
            continue;
        }
        if (b0 >= 0xE0u && b0 <= 0xEFu) {
            if (n - i < 3u) return false;
            const uint8_t b1 = bytes[i + 1u];
            const uint8_t b2 = bytes[i + 2u];
            if ((b1 & 0xC0u) != 0x80u || (b2 & 0xC0u) != 0x80u) return false;
            if (b0 == 0xE0u && b1 < 0xA0u) return false;  // Overlong 3-byte
            if (b0 == 0xEDu && b1 >= 0xA0u) return false; // UTF-16 surrogate U+D800..U+DFFF
            i += 3u;
            continue;
        }
        if (b0 >= 0xF0u && b0 <= 0xF4u) {
            if (n - i < 4u) return false;
            const uint8_t b1 = bytes[i + 1u];
            const uint8_t b2 = bytes[i + 2u];
            const uint8_t b3 = bytes[i + 3u];
            if ((b1 & 0xC0u) != 0x80u || (b2 & 0xC0u) != 0x80u || (b3 & 0xC0u) != 0x80u) {
                return false;
            }
            if (b0 == 0xF0u && b1 < 0x90u) return false;  // Overlong 4-byte
            if (b0 == 0xF4u && b1 > 0x8Fu) return false;  // > U+10FFFF
            i += 4u;
            continue;
        }
        return false;
    }
    return true;
}

/// Full-range RFC 8949 integer map key (supports major 0 up to UINT64_MAX and major 1 down to -2^64).
struct CborIntKey {
    bool is_neg  = false;
    uint64_t arg = 0;

    [[nodiscard]] bool operator==(const CborIntKey& rhs) const noexcept {
        return is_neg == rhs.is_neg && arg == rhs.arg;
    }
};

/// Zero-allocation duplicate integer-key detector for CBOR maps.
/// Uses an O(1) 64-bit bitmask for non-negative keys 0..63 plus a bounded table for any other key.
struct MapKeyTracker {
    uint64_t low_mask = 0;
    std::array<CborIntKey, 32> extra{};
    size_t extra_len = 0;

    [[nodiscard]] CborError mark(bool is_neg, uint64_t arg) noexcept {
        if (!is_neg && arg < 64u) {
            const uint64_t bit = uint64_t{1} << arg;
            if ((low_mask & bit) != 0u) {
                return CborError::DuplicateKey;
            }
            low_mask |= bit;
            return CborError::Ok;
        }
        const CborIntKey key{is_neg, arg};
        for (size_t i = 0; i < extra_len; ++i) {
            if (extra[i] == key) {
                return CborError::DuplicateKey;
            }
        }
        if (extra_len >= extra.size()) {
            return CborError::TooManyUnknownKeys;
        }
        extra[extra_len++] = key;
        return CborError::Ok;
    }

    [[nodiscard]] bool has(uint8_t key) const noexcept {
        return key < 64u && ((low_mask & (uint64_t{1} << key)) != 0u);
    }
};

/// Convert a (is_neg, arg) pair into a compact switch key for known non-negative schema keys,
/// or -1 for any unknown negative or >= 64 key.
[[nodiscard]] inline int schema_key(bool is_neg, uint64_t arg) noexcept {
    if (is_neg || arg >= 64u) {
        return -1;
    }
    return static_cast<int>(arg);
}

template <size_t N>
CborError read_fixed_string(CborReader& r, FixedString<N>& out, size_t min_len = 1) noexcept {
    std::string_view sv{};
    if (auto e = r.read_text(sv); e != CborError::Ok) return e;
    if (sv.size() < min_len || sv.size() > N) return CborError::InvalidLength;
    if (!out.assign(sv)) return CborError::InvalidLength;
    return CborError::Ok;
}

[[nodiscard]] bool has_nul_byte(std::string_view sv) noexcept {
    return sv.find('\0') != std::string_view::npos;
}

template <size_t N>
CborError read_fixed_string_no_nul(CborReader& r, FixedString<N>& out, size_t min_len = 1) noexcept {
    std::string_view sv{};
    if (auto e = r.read_text(sv); e != CborError::Ok) return e;
    if (sv.size() < min_len || sv.size() > N) return CborError::InvalidLength;
    if (has_nul_byte(sv)) return CborError::OutOfRange;
    if (!out.assign(sv)) return CborError::InvalidLength;
    return CborError::Ok;
}

template <size_t N>
CborError read_exact_bytes(CborReader& r, std::array<uint8_t, N>& out) noexcept {
    std::span<const uint8_t> sp{};
    if (auto e = r.read_bytes(sp); e != CborError::Ok) return e;
    if (sp.size() != N) return CborError::InvalidLength;
    std::memcpy(out.data(), sp.data(), N);
    return CborError::Ok;
}

template <size_t N>
CborError read_fixed_bytes(CborReader& r, FixedBytes<N>& out, size_t min_len = 1) noexcept {
    std::span<const uint8_t> sp{};
    if (auto e = r.read_bytes(sp); e != CborError::Ok) return e;
    if (sp.size() < min_len || sp.size() > N) return CborError::InvalidLength;
    if (!out.assign(sp)) return CborError::InvalidLength;
    return CborError::Ok;
}

template <typename UIntT>
CborError read_bounded_uint(CborReader& r, UIntT& out,
                            uint64_t max_val = std::numeric_limits<UIntT>::max()) noexcept {
    uint64_t v = 0;
    if (auto e = r.read_uint(v); e != CborError::Ok) return e;
    if (v > max_val) return CborError::OutOfRange;
    out = static_cast<UIntT>(v);
    return CborError::Ok;
}

template <typename IntT>
CborError read_bounded_int(CborReader& r, IntT& out) noexcept {
    int64_t v = 0;
    if (auto e = r.read_int(v); e != CborError::Ok) return e;
    if (v < static_cast<int64_t>(std::numeric_limits<IntT>::min()) ||
        v > static_cast<int64_t>(std::numeric_limits<IntT>::max())) {
        return CborError::OutOfRange;
    }
    out = static_cast<IntT>(v);
    return CborError::Ok;
}

CborError decode_power_telemetry_reader(CborReader& r, PowerTelemetry& out, uint8_t depth) noexcept {
    if (depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = PowerTelemetry{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0: {
                bool b = false;
                if (auto e = r.read_bool(b); e != CborError::Ok) return e;
                out.battery_present = b;
                break;
            }
            case 1: {
                bool b = false;
                if (auto e = r.read_bool(b); e != CborError::Ok) return e;
                out.external_power = b;
                break;
            }
            case 2: {
                bool b = false;
                if (auto e = r.read_bool(b); e != CborError::Ok) return e;
                out.charging = b;
                break;
            }
            case 3:
                if (auto e = r.read_bool(out.usb_bus_active); e != CborError::Ok) return e;
                break;
            case 4: {
                uint16_t v = 0;
                if (auto e = read_bounded_uint(r, v); e != CborError::Ok) return e;
                out.voltage_mv = v;
                break;
            }
            case 5: {
                int32_t v = 0;
                if (auto e = read_bounded_int(r, v); e != CborError::Ok) return e;
                out.current_ma = v;
                break;
            }
            case 6: {
                uint8_t soc = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, soc, 100u); e != CborError::Ok) return e;
                out.state_of_charge = soc;
                break;
            }
            case 7: {
                uint8_t ms = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, ms, 2u); e != CborError::Ok) return e;
                out.measurement_source = static_cast<MeasurementSource>(ms);
                break;
            }
            case 8:
                if (auto e = read_bounded_uint(r, out.sample_age_ms); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!seen.has(3) || !seen.has(7) || !seen.has(8)) {
        return CborError::MissingRequiredField;
    }
    return CborError::Ok;
}

CborError decode_widget_delta_reader(CborReader& r, WidgetDelta& out, uint8_t depth) noexcept {
    if (depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_fixed_string(r, out.widget_id, 1); e != CborError::Ok) return e;
                break;
            case 1: {
                out.label.emplace();
                if (auto e = read_fixed_string(r, *out.label, 0); e != CborError::Ok) {
                    out.label.reset();
                    return e;
                }
                break;
            }
            case 2: {
                out.sublabel.emplace();
                if (auto e = read_fixed_string(r, *out.sublabel, 0); e != CborError::Ok) {
                    out.sublabel.reset();
                    return e;
                }
                break;
            }
            case 3: {
                uint32_t v = 0;
                if (auto e = read_bounded_uint<uint32_t>(r, v, kMaxRgb24); e != CborError::Ok) {
                    return e;
                }
                out.bg_rgb = v;
                break;
            }
            case 4: {
                uint32_t v = 0;
                if (auto e = read_bounded_uint<uint32_t>(r, v, kMaxRgb24); e != CborError::Ok) {
                    return e;
                }
                out.fg_rgb = v;
                break;
            }
            case 5: {
                int32_t v = 0;
                if (auto e = read_bounded_int(r, v); e != CborError::Ok) return e;
                out.value = v;
                break;
            }
            case 6: {
                int32_t v = 0;
                if (auto e = read_bounded_int(r, v); e != CborError::Ok) return e;
                out.sparkline_push = v;
                break;
            }
            case 7: {
                std::array<uint8_t, 16> h{};
                if (auto e = read_exact_bytes(r, h); e != CborError::Ok) return e;
                out.img_hash16 = h;
                break;
            }
            case 8: {
                bool b = false;
                if (auto e = r.read_bool(b); e != CborError::Ok) return e;
                out.active = b;
                break;
            }
            case 9: {
                bool b = false;
                if (auto e = r.read_bool(b); e != CborError::Ok) return e;
                out.visible = b;
                break;
            }
            case 10: {
                bool b = false;
                if (auto e = r.read_bool(b); e != CborError::Ok) return e;
                out.enabled = b;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!seen.has(0)) {
        return CborError::MissingRequiredField;
    }
    return CborError::Ok;
}

CborError decode_overlay_item_reader(CborReader& r, OverlayItem& out, uint8_t depth) noexcept {
    if (depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_fixed_string(r, out.id, 1); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_fixed_string(r, out.label, 1); e != CborError::Ok) return e;
                break;
            case 2: {
                out.sublabel.emplace();
                if (auto e = read_fixed_string(r, *out.sublabel, 0); e != CborError::Ok) {
                    out.sublabel.reset();
                    return e;
                }
                break;
            }
            case 3: {
                out.badge.emplace();
                if (auto e = read_fixed_string(r, *out.badge, 1); e != CborError::Ok) {
                    out.badge.reset();
                    return e;
                }
                break;
            }
            case 4: {
                uint32_t v = 0;
                if (auto e = read_bounded_uint<uint32_t>(r, v, kMaxRgb24); e != CborError::Ok) {
                    return e;
                }
                out.accent_rgb = v;
                break;
            }
            case 5: {
                if (auto e = r.read_bool(out.disabled); e != CborError::Ok) return e;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if ((seen.low_mask & 0x03u) != 0x03u) {
        return CborError::MissingRequiredField;
    }
    return CborError::Ok;
}

}  // namespace

// ============================================================================
// CborWriter
// ============================================================================

CborError CborWriter::write_byte(uint8_t b) noexcept {
    if (err_ != CborError::Ok) return err_;
    if (pos_ >= buf_.size()) {
        err_ = CborError::BufferTooSmall;
        return err_;
    }
    buf_[pos_++] = b;
    return CborError::Ok;
}

CborError CborWriter::write_type_and_arg(uint8_t major, uint64_t arg) noexcept {
    if (err_ != CborError::Ok) return err_;
    const uint8_t prefix = static_cast<uint8_t>(major << 5u);
    const size_t avail   = buf_.size() - pos_;

    if (arg <= 23u) {
        return write_byte(static_cast<uint8_t>(prefix | static_cast<uint8_t>(arg)));
    }
    if (arg <= 0xFFu) {
        if (avail < 2u) return err_ = CborError::BufferTooSmall;
        buf_[pos_++] = static_cast<uint8_t>(prefix | 24u);
        buf_[pos_++] = static_cast<uint8_t>(arg);
        return CborError::Ok;
    }
    if (arg <= 0xFFFFu) {
        if (avail < 3u) return err_ = CborError::BufferTooSmall;
        buf_[pos_++] = static_cast<uint8_t>(prefix | 25u);
        buf_[pos_++] = static_cast<uint8_t>((arg >> 8u) & 0xFFu);
        buf_[pos_++] = static_cast<uint8_t>(arg & 0xFFu);
        return CborError::Ok;
    }
    if (arg <= 0xFFFFFFFFu) {
        if (avail < 5u) return err_ = CborError::BufferTooSmall;
        buf_[pos_++] = static_cast<uint8_t>(prefix | 26u);
        buf_[pos_++] = static_cast<uint8_t>((arg >> 24u) & 0xFFu);
        buf_[pos_++] = static_cast<uint8_t>((arg >> 16u) & 0xFFu);
        buf_[pos_++] = static_cast<uint8_t>((arg >> 8u) & 0xFFu);
        buf_[pos_++] = static_cast<uint8_t>(arg & 0xFFu);
        return CborError::Ok;
    }
    if (avail < 9u) return err_ = CborError::BufferTooSmall;
    buf_[pos_++] = static_cast<uint8_t>(prefix | 27u);
    for (int shift = 56; shift >= 0; shift -= 8) {
        buf_[pos_++] = static_cast<uint8_t>((arg >> static_cast<unsigned>(shift)) & 0xFFu);
    }
    return CborError::Ok;
}

CborError CborWriter::write_uint(uint64_t value) noexcept {
    return write_type_and_arg(kMajorUint, value);
}

CborError CborWriter::write_int(int64_t value) noexcept {
    if (value >= 0) {
        return write_type_and_arg(kMajorUint, static_cast<uint64_t>(value));
    }
    // RFC 8949 major type 1 encodes -1 - arg; avoid signed overflow on INT64_MIN.
    const uint64_t arg = static_cast<uint64_t>(-(value + 1));
    return write_type_and_arg(kMajorNint, arg);
}

CborError CborWriter::write_bool(bool value) noexcept {
    return write_byte(value ? 0xF5u : 0xF4u);
}

CborError CborWriter::write_bytes(std::span<const uint8_t> bytes) noexcept {
    if (auto e = write_type_and_arg(kMajorBytes, bytes.size()); e != CborError::Ok) return e;
    return write_raw(bytes);
}

CborError CborWriter::write_text(std::string_view text) noexcept {
    if (!is_valid_utf8(std::span<const uint8_t>(
            reinterpret_cast<const uint8_t*>(text.data()), text.size()))) {
        return err_ = CborError::InvalidUtf8;
    }
    if (auto e = write_type_and_arg(kMajorText, text.size()); e != CborError::Ok) return e;
    if (text.empty()) return CborError::Ok;
    if (text.size() > buf_.size() - pos_) return err_ = CborError::BufferTooSmall;
    std::memcpy(buf_.data() + pos_, text.data(), text.size());
    pos_ += text.size();
    return CborError::Ok;
}

CborError CborWriter::write_array_header(size_t count) noexcept {
    return write_type_and_arg(kMajorArray, count);
}

CborError CborWriter::write_map_header(size_t count) noexcept {
    return write_type_and_arg(kMajorMap, count);
}

CborError CborWriter::write_raw(std::span<const uint8_t> raw) noexcept {
    if (err_ != CborError::Ok) return err_;
    if (raw.empty()) return CborError::Ok;
    if (raw.size() > buf_.size() - pos_) return err_ = CborError::BufferTooSmall;
    std::memcpy(buf_.data() + pos_, raw.data(), raw.size());
    pos_ += raw.size();
    return CborError::Ok;
}

// ============================================================================
// CborReader
// ============================================================================

CborError CborReader::peek_byte(uint8_t& out) noexcept {
    if (err_ != CborError::Ok) return err_;
    if (pos_ >= buf_.size()) return err_ = CborError::UnexpectedEof;
    out = buf_[pos_];
    return CborError::Ok;
}

CborError CborReader::read_byte(uint8_t& out) noexcept {
    if (err_ != CborError::Ok) return err_;
    if (pos_ >= buf_.size()) return err_ = CborError::UnexpectedEof;
    out = buf_[pos_++];
    return CborError::Ok;
}

CborError CborReader::read_head(uint8_t& out_major, uint64_t& out_arg) noexcept {
    uint8_t initial = 0;
    if (auto e = read_byte(initial); e != CborError::Ok) return e;

    out_major        = static_cast<uint8_t>(initial >> 5u);
    const uint8_t ai = static_cast<uint8_t>(initial & 0x1Fu);

    if (ai <= 23u) {
        out_arg = ai;
        return CborError::Ok;
    }
    if (ai == 24u) {
        uint8_t b = 0;
        if (auto e = read_byte(b); e != CborError::Ok) return e;
        out_arg = b;
        return CborError::Ok;
    }
    if (ai == 25u) {
        if (remaining() < 2u) return err_ = CborError::UnexpectedEof;
        out_arg = (static_cast<uint64_t>(buf_[pos_]) << 8u) |
                  static_cast<uint64_t>(buf_[pos_ + 1u]);
        pos_ += 2u;
        return CborError::Ok;
    }
    if (ai == 26u) {
        if (remaining() < 4u) return err_ = CborError::UnexpectedEof;
        out_arg = (static_cast<uint64_t>(buf_[pos_]) << 24u) |
                  (static_cast<uint64_t>(buf_[pos_ + 1u]) << 16u) |
                  (static_cast<uint64_t>(buf_[pos_ + 2u]) << 8u) |
                  static_cast<uint64_t>(buf_[pos_ + 3u]);
        pos_ += 4u;
        return CborError::Ok;
    }
    if (ai == 27u) {
        if (remaining() < 8u) return err_ = CborError::UnexpectedEof;
        uint64_t val = 0;
        for (size_t i = 0; i < 8u; ++i) {
            val = (val << 8u) | static_cast<uint64_t>(buf_[pos_ + i]);
        }
        pos_ += 8u;
        out_arg = val;
        return CborError::Ok;
    }
    if (ai == 31u) {
        return err_ = CborError::IndefiniteLengthUnsupported;
    }
    return err_ = CborError::InvalidType;
}

CborError CborReader::read_uint(uint64_t& out) noexcept {
    uint8_t major = 0;
    uint64_t arg  = 0;
    if (auto e = read_head(major, arg); e != CborError::Ok) return e;
    if (major != kMajorUint) return err_ = CborError::InvalidType;
    out = arg;
    return CborError::Ok;
}

CborError CborReader::read_int(int64_t& out) noexcept {
    uint8_t major = 0;
    uint64_t arg  = 0;
    if (auto e = read_head(major, arg); e != CborError::Ok) return e;
    if (major == kMajorUint) {
        if (arg > static_cast<uint64_t>(std::numeric_limits<int64_t>::max())) {
            return err_ = CborError::OutOfRange;
        }
        out = static_cast<int64_t>(arg);
        return CborError::Ok;
    }
    if (major == kMajorNint) {
        if (arg > static_cast<uint64_t>(std::numeric_limits<int64_t>::max())) {
            return err_ = CborError::OutOfRange;
        }
        out = -1 - static_cast<int64_t>(arg);
        return CborError::Ok;
    }
    return err_ = CborError::InvalidType;
}

CborError CborReader::read_bool(bool& out) noexcept {
    uint8_t b = 0;
    if (auto e = read_byte(b); e != CborError::Ok) return e;
    if (b == 0xF4u) {
        out = false;
        return CborError::Ok;
    }
    if (b == 0xF5u) {
        out = true;
        return CborError::Ok;
    }
    return err_ = CborError::InvalidType;
}

CborError CborReader::read_bytes(std::span<const uint8_t>& out) noexcept {
    uint8_t major = 0;
    uint64_t len  = 0;
    if (auto e = read_head(major, len); e != CborError::Ok) return e;
    if (major != kMajorBytes) return err_ = CborError::InvalidType;
    if (len > remaining()) return err_ = CborError::UnexpectedEof;
    out = std::span<const uint8_t>(buf_.data() + pos_, static_cast<size_t>(len));
    pos_ += static_cast<size_t>(len);
    return CborError::Ok;
}

CborError CborReader::read_text(std::string_view& out) noexcept {
    uint8_t major = 0;
    uint64_t len  = 0;
    if (auto e = read_head(major, len); e != CborError::Ok) return e;
    if (major != kMajorText) return err_ = CborError::InvalidType;
    if (len > remaining()) return err_ = CborError::UnexpectedEof;
    const std::span<const uint8_t> raw(buf_.data() + pos_, static_cast<size_t>(len));
    if (!is_valid_utf8(raw)) {
        return err_ = CborError::InvalidUtf8;
    }
    out = std::string_view(reinterpret_cast<const char*>(raw.data()), raw.size());
    pos_ += raw.size();
    return CborError::Ok;
}

CborError CborReader::read_array_header(size_t& out_count) noexcept {
    uint8_t major  = 0;
    uint64_t count = 0;
    if (auto e = read_head(major, count); e != CborError::Ok) return e;
    if (major != kMajorArray) return err_ = CborError::InvalidType;
    if (count > remaining()) return err_ = CborError::UnexpectedEof;
    out_count = static_cast<size_t>(count);
    return CborError::Ok;
}

CborError CborReader::read_map_header(size_t& out_count) noexcept {
    uint8_t major  = 0;
    uint64_t count = 0;
    if (auto e = read_head(major, count); e != CborError::Ok) return e;
    if (major != kMajorMap) return err_ = CborError::InvalidType;
    if (count > remaining() / 2u) return err_ = CborError::UnexpectedEof;
    out_count = static_cast<size_t>(count);
    return CborError::Ok;
}

CborError CborReader::read_map_key_int(bool& out_is_neg, uint64_t& out_arg) noexcept {
    uint8_t major = 0;
    uint64_t arg  = 0;
    if (auto e = read_head(major, arg); e != CborError::Ok) return e;
    if (major == kMajorUint) {
        out_is_neg = false;
        out_arg    = arg;
        return CborError::Ok;
    }
    if (major == kMajorNint) {
        out_is_neg = true;
        out_arg    = arg;
        return CborError::Ok;
    }
    return err_ = CborError::InvalidType;
}

/// Iterative bounded CBOR value skipper (zero recursion, constant ~700 B stack).
/// Enforces MAX_NESTING_DEPTH, strict UTF-8, canonical simple values (>= 32 for 0xF8),
/// full 64-bit integer key duplicate detection (including > INT64_MAX and < INT64_MIN).
CborError CborReader::skip_value(uint8_t current_depth) noexcept {
    if (err_ != CborError::Ok) return err_;
    if (current_depth > kMaxNestingDepth) {
        return err_ = CborError::MaxDepthExceeded;
    }

    enum class FrameKind : uint8_t { Array, Map, Tag };
    struct SkipFrame {
        FrameKind kind         = FrameKind::Array;
        bool expecting_map_key = false;
        uint64_t remaining     = 0;
        uint64_t low_key_mask  = 0;
    };
    struct HighKeyEntry {
        uint8_t frame_idx = 0;
        bool is_neg       = false;
        uint64_t arg      = 0;
    };

    std::array<SkipFrame, kMaxNestingDepth> frames{};
    std::array<HighKeyEntry, 32> high_keys{};
    size_t sp             = 0;
    size_t high_key_count = 0;
    size_t top_items      = 1;

    while (true) {
        // Pop any completed frames and reclaim their high-key entries.
        while (sp > 0u && frames[sp - 1u].remaining == 0u) {
            const uint8_t popped = static_cast<uint8_t>(sp - 1u);
            size_t write_idx = 0;
            for (size_t i = 0; i < high_key_count; ++i) {
                if (high_keys[i].frame_idx != popped) {
                    high_keys[write_idx++] = high_keys[i];
                }
            }
            high_key_count = write_idx;
            --sp;
        }

        if (sp == 0u) {
            if (top_items == 0u) {
                return CborError::Ok;
            }
            --top_items;
        } else {
            SkipFrame& top = frames[sp - 1u];
            if (top.kind == FrameKind::Map) {
                if (top.expecting_map_key) {
                    top.expecting_map_key = false;

                    uint8_t key_head = 0;
                    if (auto e = peek_byte(key_head); e != CborError::Ok) return e;
                    const uint8_t key_major = static_cast<uint8_t>(key_head >> 5u);
                    if (key_major == kMajorUint || key_major == kMajorNint) {
                        bool is_neg  = false;
                        uint64_t arg = 0;
                        if (auto e = read_map_key_int(is_neg, arg); e != CborError::Ok) return e;

                        if (!is_neg && arg < 64u) {
                            const uint64_t bit = uint64_t{1} << arg;
                            if ((top.low_key_mask & bit) != 0u) {
                                return err_ = CborError::DuplicateKey;
                            }
                            top.low_key_mask |= bit;
                        } else {
                            const uint8_t fidx = static_cast<uint8_t>(sp - 1u);
                            for (size_t i = 0; i < high_key_count; ++i) {
                                if (high_keys[i].frame_idx == fidx &&
                                    high_keys[i].is_neg == is_neg &&
                                    high_keys[i].arg == arg) {
                                    return err_ = CborError::DuplicateKey;
                                }
                            }
                            if (high_key_count >= high_keys.size()) {
                                return err_ = CborError::TooManyUnknownKeys;
                            }
                            high_keys[high_key_count++] = HighKeyEntry{fidx, is_neg, arg};
                        }
                        continue;  // Key consumed; next iteration consumes value
                    }
                    // Non-integer map key: fall through to skip the key item itself.
                } else {
                    --top.remaining;
                    top.expecting_map_key = true;
                }
            } else {
                --top.remaining;
            }
        }

        const uint8_t active_depth = static_cast<uint8_t>(current_depth + sp);
        if (active_depth > kMaxNestingDepth) {
            return err_ = CborError::MaxDepthExceeded;
        }

        uint8_t initial = 0;
        if (auto e = peek_byte(initial); e != CborError::Ok) return e;
        const uint8_t major = static_cast<uint8_t>(initial >> 5u);
        const uint8_t ai    = static_cast<uint8_t>(initial & 0x1Fu);

        if (major == kMajorSimple) {
            if (ai <= 23u) {
                ++pos_;
            } else if (ai == 24u) {
                if (remaining() < 2u) return err_ = CborError::UnexpectedEof;
                const uint8_t simple_val = buf_[pos_ + 1u];
                // RFC 8949 Section 3.3: 1-byte simple value MUST be >= 32 (0x20..0xFF).
                if (simple_val < 32u) {
                    return err_ = CborError::InvalidType;
                }
                pos_ += 2u;
            } else if (ai == 25u) {  // float16
                if (remaining() < 3u) return err_ = CborError::UnexpectedEof;
                pos_ += 3u;
            } else if (ai == 26u) {  // float32
                if (remaining() < 5u) return err_ = CborError::UnexpectedEof;
                pos_ += 5u;
            } else if (ai == 27u) {  // float64
                if (remaining() < 9u) return err_ = CborError::UnexpectedEof;
                pos_ += 9u;
            } else if (ai == 31u) {
                return err_ = CborError::IndefiniteLengthUnsupported;
            } else {
                return err_ = CborError::InvalidType;
            }
            continue;
        }

        uint8_t head_major = 0;
        uint64_t arg       = 0;
        if (auto e = read_head(head_major, arg); e != CborError::Ok) return e;

        switch (head_major) {
            case kMajorUint:
            case kMajorNint:
                break;
            case kMajorBytes:
                if (arg > remaining()) return err_ = CborError::UnexpectedEof;
                pos_ += static_cast<size_t>(arg);
                break;
            case kMajorText: {
                if (arg > remaining()) return err_ = CborError::UnexpectedEof;
                const std::span<const uint8_t> raw(buf_.data() + pos_, static_cast<size_t>(arg));
                if (!is_valid_utf8(raw)) {
                    return err_ = CborError::InvalidUtf8;
                }
                pos_ += raw.size();
                break;
            }
            case kMajorArray:
                if (active_depth >= kMaxNestingDepth) {
                    return err_ = CborError::MaxDepthExceeded;
                }
                if (arg > remaining()) return err_ = CborError::UnexpectedEof;
                if (arg > 0u) {
                    frames[sp++] = SkipFrame{FrameKind::Array, false, arg, 0u};
                }
                break;
            case kMajorMap:
                if (active_depth >= kMaxNestingDepth) {
                    return err_ = CborError::MaxDepthExceeded;
                }
                if (arg > remaining() / 2u) return err_ = CborError::UnexpectedEof;
                if (arg > 0u) {
                    frames[sp++] = SkipFrame{FrameKind::Map, true, arg, 0u};
                }
                break;
            case kMajorTag:
                if (active_depth >= kMaxNestingDepth) {
                    return err_ = CborError::MaxDepthExceeded;
                }
                frames[sp++] = SkipFrame{FrameKind::Tag, false, 1u, 0u};
                break;
            default:
                return err_ = CborError::InvalidType;
        }
    }
}

CborError CborReader::capture_value(uint8_t current_depth,
                                    std::span<const uint8_t>& out_raw) noexcept {
    const size_t start = pos_;
    if (auto e = skip_value(current_depth); e != CborError::Ok) return e;
    out_raw = std::span<const uint8_t>(buf_.data() + start, pos_ - start);
    return CborError::Ok;
}

// ============================================================================
// Envelope Decode
// ============================================================================

CborError decode_envelope(std::span<const uint8_t> cbor, EnvelopeView& out) noexcept {
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = EnvelopeView{};
    MapKeyTracker seen{};

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.header.seq); e != CborError::Ok) return e;
                break;
            case 1: {
                uint64_t ack = 0;
                if (auto e = r.read_uint(ack); e != CborError::Ok) return e;
                out.header.ack = ack;
                break;
            }
            case 2:
                if (auto e = read_bounded_uint(r, out.header.msg_type); e != CborError::Ok) {
                    return e;
                }
                break;
            case 3:
                if (auto e = r.capture_value(1u, out.payload_cbor); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(1u); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if (!seen.has(0) || !seen.has(2) || !seen.has(3)) {
        return CborError::MissingRequiredField;
    }
    return CborError::Ok;
}

// ============================================================================
// Payload Encoders (with Semantic Validation Parity)
// ============================================================================

CborError encode_payload(CborWriter& w, const Hello& v) noexcept {
    if (v.protocol_version == 0u) return CborError::OutOfRange;
    if (v.device_id.empty() || v.fw_version.empty()) return CborError::InvalidLength;
    if (!v.auth_nonce.has_value()) return CborError::MissingRequiredField;
    if (is_all_zero_32(*v.auth_nonce)) return CborError::OutOfRange;
    const size_t n = 9u + (v.scene_hash.has_value() ? 1u : 0u) +
                     (v.auth_mac.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.protocol_version); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.device_id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.boot_id); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.fw_version.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.capabilities); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.screen_w); e != CborError::Ok) return e;
    if (auto e = w.write_uint(6); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.screen_h); e != CborError::Ok) return e;
    if (auto e = w.write_uint(7); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.scene_revision); e != CborError::Ok) return e;
    if (v.scene_hash.has_value()) {
        if (auto e = w.write_uint(8); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*v.scene_hash); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(9); e != CborError::Ok) return e;
    if (auto e = w.write_bytes(*v.auth_nonce); e != CborError::Ok) return e;
    if (v.auth_mac.has_value()) {
        if (auto e = w.write_uint(10); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*v.auth_mac); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const AuthChallenge& v) noexcept {
    if (v.protocol_version == 0u) return CborError::OutOfRange;
    if (v.hub_id.empty()) return CborError::InvalidLength;
    if (is_all_zero_32(v.hub_nonce)) return CborError::OutOfRange;
    if (auto e = w.write_map_header(6); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.protocol_version); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.hub_id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.session_id); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.negotiated_caps); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_bytes(v.hub_nonce); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    return w.write_bytes(v.hub_mac);
}

CborError encode_payload(CborWriter& w, const AuthResponse& v) noexcept {
    if (auto e = w.write_map_header(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.session_id); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    return w.write_bytes(v.device_mac);
}

CborError encode_payload(CborWriter& w, const HelloAck& v) noexcept {
    if (v.protocol_version == 0u) return CborError::OutOfRange;
    if (v.posix_tz.has_value() && v.posix_tz->empty()) return CborError::InvalidLength;
    if (v.reject_reason.has_value() && v.reject_reason->empty()) return CborError::InvalidLength;
    const size_t n = 7u + (v.posix_tz.has_value() ? 1u : 0u) +
                     (v.auth_mac.has_value() ? 1u : 0u) +
                     (v.reject_reason.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.protocol_version); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.session_id); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.negotiated_caps); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.authenticated); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.initial_control_credits); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.initial_bulk_credits); e != CborError::Ok) return e;
    if (auto e = w.write_uint(6); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.utc_epoch_secs); e != CborError::Ok) return e;
    if (v.posix_tz.has_value()) {
        if (auto e = w.write_uint(7); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.posix_tz->view()); e != CborError::Ok) return e;
    }
    if (v.auth_mac.has_value()) {
        if (auto e = w.write_uint(8); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*v.auth_mac); e != CborError::Ok) return e;
    }
    if (v.reject_reason.has_value()) {
        if (auto e = w.write_uint(9); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.reject_reason->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const PingPong& v) noexcept {
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_uint(v.ts_ms);
}

CborError encode_payload(CborWriter& w, const CreditGrant& v) noexcept {
    if (v.lane > 1u) return CborError::OutOfRange;
    if (auto e = w.write_map_header(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.lane); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    return w.write_uint(v.credits);
}

CborError encode_payload(CborWriter& w, const Superseded& v) noexcept {
    if (v.reason.has_value() && v.reason->empty()) return CborError::InvalidLength;
    const size_t n = 1u + (v.reason.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.new_session_id); e != CborError::Ok) return e;
    if (v.reason.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.reason->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const PowerTelemetry& v) noexcept {
    if (v.state_of_charge.has_value() && *v.state_of_charge > 100u) {
        return CborError::OutOfRange;
    }
    if (static_cast<uint8_t>(v.measurement_source) > 2u) {
        return CborError::OutOfRange;
    }
    const size_t n = 3u +
                     (v.battery_present.has_value() ? 1u : 0u) +
                     (v.external_power.has_value() ? 1u : 0u) +
                     (v.charging.has_value() ? 1u : 0u) +
                     (v.voltage_mv.has_value() ? 1u : 0u) +
                     (v.current_ma.has_value() ? 1u : 0u) +
                     (v.state_of_charge.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (v.battery_present.has_value()) {
        if (auto e = w.write_uint(0); e != CborError::Ok) return e;
        if (auto e = w.write_bool(*v.battery_present); e != CborError::Ok) return e;
    }
    if (v.external_power.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_bool(*v.external_power); e != CborError::Ok) return e;
    }
    if (v.charging.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_bool(*v.charging); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.usb_bus_active); e != CborError::Ok) return e;
    if (v.voltage_mv.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.voltage_mv); e != CborError::Ok) return e;
    }
    if (v.current_ma.has_value()) {
        if (auto e = w.write_uint(5); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.current_ma); e != CborError::Ok) return e;
    }
    if (v.state_of_charge.has_value()) {
        if (auto e = w.write_uint(6); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.state_of_charge); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(7); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.measurement_source)); e != CborError::Ok) {
        return e;
    }
    if (auto e = w.write_uint(8); e != CborError::Ok) return e;
    return w.write_uint(v.sample_age_ms);
}

CborError encode_payload(CborWriter& w, const Telemetry& v) noexcept {
    if (static_cast<uint8_t>(v.active_transport) > 2u ||
        static_cast<uint8_t>(v.display_state) > 3u) {
        return CborError::OutOfRange;
    }
    const size_t n = 8u + (v.wifi_rssi_dbm.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = encode_payload(w, v.power); e != CborError::Ok) return e;
    if (v.wifi_rssi_dbm.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.wifi_rssi_dbm); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.free_internal_sram_bytes); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.largest_dma_block_bytes); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.free_psram_bytes); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.active_transport)); e != CborError::Ok) {
        return e;
    }
    if (auto e = w.write_uint(6); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.display_state)); e != CborError::Ok) {
        return e;
    }
    if (auto e = w.write_uint(7); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.rgb_underrun_count); e != CborError::Ok) return e;
    if (auto e = w.write_uint(8); e != CborError::Ok) return e;
    return w.write_uint(v.uptime_ms);
}

CborError encode_payload(CborWriter& w, const ProtoError& v) noexcept {
    if (v.message.has_value() && v.message->empty()) return CborError::InvalidLength;
    const size_t n = 1u + (v.ref_seq.has_value() ? 1u : 0u) +
                     (v.message.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.code); e != CborError::Ok) return e;
    if (v.ref_seq.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.ref_seq); e != CborError::Ok) return e;
    }
    if (v.message.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.message->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const InputEvent& v) noexcept {
    if (v.widget_id.empty()) return CborError::InvalidLength;
    if (static_cast<uint8_t>(v.kind) > 7u) return CborError::OutOfRange;
    const size_t n = 4u + (v.value.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.event_id); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.scene_revision); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.widget_id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.kind)); e != CborError::Ok) return e;
    if (v.value.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.value); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const ReleaseAll& v) noexcept {
    if (static_cast<uint8_t>(v.reason) > 3u) return CborError::OutOfRange;
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_uint(static_cast<uint8_t>(v.reason));
}

CborError encode_payload(CborWriter& w, const SceneBegin& v) noexcept {
    if (v.rev == 0u || v.total_len == 0u) return CborError::OutOfRange;
    if (auto e = w.write_map_header(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.rev); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.total_len); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    return w.write_bytes(v.sha256);
}

CborError encode_payload(CborWriter& w, const SceneChunk& v) noexcept {
    if (v.rev == 0u) return CborError::OutOfRange;
    if (v.data.empty()) return CborError::InvalidLength;
    if (auto e = w.write_map_header(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.rev); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.offset); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    return w.write_bytes(v.data.span());
}

CborError encode_payload(CborWriter& w, const SceneCommit& v) noexcept {
    if (v.rev == 0u) return CborError::OutOfRange;
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_uint(v.rev);
}

CborError encode_payload(CborWriter& w, const SceneApplied& v) noexcept {
    if (v.err.has_value() && v.err->empty()) return CborError::InvalidLength;
    const size_t n = 2u + (v.err.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.rev); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.ok); e != CborError::Ok) return e;
    if (v.err.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.err->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const ResyncRequired& v) noexcept {
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_uint(v.cur_rev);
}

CborError encode_payload(CborWriter& w, const WidgetDelta& v) noexcept {
    if (v.widget_id.empty()) return CborError::InvalidLength;
    if (v.bg_rgb.has_value() && *v.bg_rgb > kMaxRgb24) return CborError::OutOfRange;
    if (v.fg_rgb.has_value() && *v.fg_rgb > kMaxRgb24) return CborError::OutOfRange;
    const size_t n = 1u +
                     (v.label.has_value() ? 1u : 0u) +
                     (v.sublabel.has_value() ? 1u : 0u) +
                     (v.bg_rgb.has_value() ? 1u : 0u) +
                     (v.fg_rgb.has_value() ? 1u : 0u) +
                     (v.value.has_value() ? 1u : 0u) +
                     (v.sparkline_push.has_value() ? 1u : 0u) +
                     (v.img_hash16.has_value() ? 1u : 0u) +
                     (v.active.has_value() ? 1u : 0u) +
                     (v.visible.has_value() ? 1u : 0u) +
                     (v.enabled.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.widget_id.view()); e != CborError::Ok) return e;
    if (v.label.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.label->view()); e != CborError::Ok) return e;
    }
    if (v.sublabel.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.sublabel->view()); e != CborError::Ok) return e;
    }
    if (v.bg_rgb.has_value()) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.bg_rgb); e != CborError::Ok) return e;
    }
    if (v.fg_rgb.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.fg_rgb); e != CborError::Ok) return e;
    }
    if (v.value.has_value()) {
        if (auto e = w.write_uint(5); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.value); e != CborError::Ok) return e;
    }
    if (v.sparkline_push.has_value()) {
        if (auto e = w.write_uint(6); e != CborError::Ok) return e;
        if (auto e = w.write_int(*v.sparkline_push); e != CborError::Ok) return e;
    }
    if (v.img_hash16.has_value()) {
        if (auto e = w.write_uint(7); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*v.img_hash16); e != CborError::Ok) return e;
    }
    if (v.active.has_value()) {
        if (auto e = w.write_uint(8); e != CborError::Ok) return e;
        if (auto e = w.write_bool(*v.active); e != CborError::Ok) return e;
    }
    if (v.visible.has_value()) {
        if (auto e = w.write_uint(9); e != CborError::Ok) return e;
        if (auto e = w.write_bool(*v.visible); e != CborError::Ok) return e;
    }
    if (v.enabled.has_value()) {
        if (auto e = w.write_uint(10); e != CborError::Ok) return e;
        if (auto e = w.write_bool(*v.enabled); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const WidgetPatch& v) noexcept {
    if (v.deltas.size() > kMaxPatchesPerFrame) return CborError::InvalidLength;
    if (v.active_tab_id.has_value() && v.active_tab_id->empty()) {
        return CborError::InvalidLength;
    }
    const size_t n = 3u + (v.active_tab_id.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.base_rev); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.patch_seq); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_array_header(v.deltas.size()); e != CborError::Ok) return e;
    for (size_t i = 0; i < v.deltas.size(); ++i) {
        if (auto e = encode_payload(w, v.deltas[i]); e != CborError::Ok) return e;
    }
    if (v.active_tab_id.has_value()) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.active_tab_id->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const OverlayItem& v) noexcept {
    if (v.id.empty() || v.label.empty()) return CborError::InvalidLength;
    if (v.badge.has_value() && v.badge->empty()) return CborError::InvalidLength;
    if (v.accent_rgb.has_value() && *v.accent_rgb > kMaxRgb24) return CborError::OutOfRange;
    const size_t n = 2u +
                     (v.sublabel.has_value() ? 1u : 0u) +
                     (v.badge.has_value() ? 1u : 0u) +
                     (v.accent_rgb.has_value() ? 1u : 0u) +
                     (v.disabled ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.label.view()); e != CborError::Ok) return e;
    if (v.sublabel.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.sublabel->view()); e != CborError::Ok) return e;
    }
    if (v.badge.has_value()) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.badge->view()); e != CborError::Ok) return e;
    }
    if (v.accent_rgb.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.accent_rgb); e != CborError::Ok) return e;
    }
    if (v.disabled) {
        if (auto e = w.write_uint(5); e != CborError::Ok) return e;
        if (auto e = w.write_bool(v.disabled); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const OverlayShow& v) noexcept {
    if (v.overlay_id.empty() || v.title.empty()) return CborError::InvalidLength;
    if (v.item_count == 0u || v.item_count > kMaxOverlayItems) return CborError::InvalidLength;
    if (v.timeout_ms.has_value() && *v.timeout_ms > kMaxOverlayTimeoutMs) {
        return CborError::OutOfRange;
    }
    const size_t n = 3u +
                     (v.subtitle.has_value() ? 1u : 0u) +
                     (v.timeout_ms.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.overlay_id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.title.view()); e != CborError::Ok) return e;
    if (v.subtitle.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.subtitle->view()); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_array_header(v.item_count); e != CborError::Ok) return e;
    for (size_t i = 0; i < v.item_count; ++i) {
        if (auto e = encode_payload(w, v.items[i]); e != CborError::Ok) return e;
    }
    if (v.timeout_ms.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*v.timeout_ms); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const OverlayDismiss& v) noexcept {
    if (v.overlay_id.has_value() && v.overlay_id->empty()) return CborError::InvalidLength;
    const size_t n = v.overlay_id.has_value() ? 1u : 0u;
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (v.overlay_id.has_value()) {
        if (auto e = w.write_uint(0); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.overlay_id->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const OverlaySelect& v) noexcept {
    if (v.overlay_id.empty() || v.item_id.empty()) return CborError::InvalidLength;
    if (v.index >= kMaxOverlayItems) return CborError::OutOfRange;
    if (auto e = w.write_map_header(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.overlay_id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.item_id.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    return w.write_uint(v.index);
}

CborError encode_payload(CborWriter& w, const Toast& v) noexcept {
    if (v.message.empty()) return CborError::InvalidLength;
    if (auto e = w.write_map_header(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_text(v.message.view()); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    return w.write_uint(v.duration_ms);
}

CborError encode_payload(CborWriter& w, const AssetPutStart& v) noexcept {
    if (static_cast<uint8_t>(v.fmt) > 3u || static_cast<uint8_t>(v.target) > 1u) {
        return CborError::OutOfRange;
    }
    if (v.width == 0u || v.height == 0u || v.total_len == 0u) return CborError::OutOfRange;
    if (std::memcmp(v.hash16.data(), v.sha256_full.data(), 16u) != 0) {
        return CborError::OutOfRange;
    }
    if (auto e = w.write_map_header(7); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_bytes(v.hash16); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.fmt)); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.width); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.height); e != CborError::Ok) return e;
    if (auto e = w.write_uint(4); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.total_len); e != CborError::Ok) return e;
    if (auto e = w.write_uint(5); e != CborError::Ok) return e;
    if (auto e = w.write_uint(static_cast<uint8_t>(v.target)); e != CborError::Ok) return e;
    if (auto e = w.write_uint(6); e != CborError::Ok) return e;
    return w.write_bytes(v.sha256_full);
}

CborError encode_payload(CborWriter& w, const AssetPutChunk& v) noexcept {
    if (v.data.empty()) return CborError::InvalidLength;
    if (auto e = w.write_map_header(3); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_bytes(v.hash16); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.offset); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    return w.write_bytes(v.data.span());
}

CborError encode_payload(CborWriter& w, const AssetPutCommit& v) noexcept {
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_bytes(v.hash16);
}

CborError encode_payload(CborWriter& w, const AssetAck& v) noexcept {
    if (v.err.has_value() && v.err->empty()) return CborError::InvalidLength;
    const size_t n = 3u + (v.err.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_bytes(v.hash16); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(v.next_offset); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.ok); e != CborError::Ok) return e;
    if (v.err.has_value()) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.err->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const EnterBootloader& v) noexcept {
    if (v.confirm_magic != kBootloaderMagic) return CborError::OutOfRange;
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_uint(v.confirm_magic);
}

CborError encode_payload(CborWriter& w, const Reboot& v) noexcept {
    if (auto e = w.write_map_header(1); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    return w.write_uint(v.delay_ms);
}

ProvisionNet::~ProvisionNet() noexcept {
    reset();
}

void ProvisionNet::reset() noexcept {
    if (wifi_pass.has_value()) {
        secure_zero(wifi_pass->data.data(), wifi_pass->data.size());
        wifi_pass->len = 0;
        wifi_pass.reset();
    }
    secure_zero(psk.data(), psk.size());
    has_psk = false;
    psk_len = 0;
    wifi_ssid.reset();
    hub_wss_url.reset();
    hub_cert_pem.reset();
    hub_cert_sha256.reset();
}

CborError encode_payload(CborWriter& w, const ProvisionNet& v) noexcept {
    size_t n = 0;
    if (v.wifi_ssid.has_value()) {
        const auto sv = v.wifi_ssid->view();
        if (sv.empty() || sv.size() > 32u) return CborError::InvalidLength;
        if (has_nul_byte(sv)) return CborError::OutOfRange;
        ++n;
    }
    if (v.wifi_pass.has_value()) {
        const auto sv = v.wifi_pass->view();
        if (sv.size() > 64u) return CborError::InvalidLength;
        if (has_nul_byte(sv)) return CborError::OutOfRange;
        ++n;
    }
    if (v.hub_wss_url.has_value()) {
        const auto sv = v.hub_wss_url->view();
        if (sv.empty() || sv.size() > 192u) return CborError::InvalidLength;
        if (has_nul_byte(sv)) return CborError::OutOfRange;
        ++n;
    }
    if (v.hub_cert_pem.has_value()) {
        const auto sv = v.hub_cert_pem->view();
        if (sv.empty() || sv.size() > 2048u) return CborError::InvalidLength;
        if (has_nul_byte(sv)) return CborError::OutOfRange;
        ++n;
    }
    if (v.hub_cert_sha256.has_value()) {
        ++n;
    }
    if (v.has_psk) {
        if (v.psk_len < kMinPskLen || v.psk_len > v.psk.size()) return CborError::InvalidLength;
        ++n;
    }

    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (v.wifi_ssid.has_value()) {
        if (auto e = w.write_uint(0); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.wifi_ssid->view()); e != CborError::Ok) return e;
    }
    if (v.wifi_pass.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.wifi_pass->view()); e != CborError::Ok) return e;
    }
    if (v.hub_wss_url.has_value()) {
        if (auto e = w.write_uint(2); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.hub_wss_url->view()); e != CborError::Ok) return e;
    }
    if (v.hub_cert_pem.has_value()) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.hub_cert_pem->view()); e != CborError::Ok) return e;
    }
    if (v.hub_cert_sha256.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(*v.hub_cert_sha256); e != CborError::Ok) return e;
    }
    if (v.has_psk) {
        if (auto e = w.write_uint(5); e != CborError::Ok) return e;
        if (auto e = w.write_bytes(v.psk_span()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

CborError encode_payload(CborWriter& w, const ProvisionNetAck& v) noexcept {
    if (v.err.has_value() && (v.err->empty() || v.err->size() > kMaxLabelLen)) {
        return CborError::InvalidLength;
    }
    if (v.wifi_ip.has_value() && (v.wifi_ip->empty() || v.wifi_ip->size() > 45u)) {
        return CborError::InvalidLength;
    }
    const size_t n = 3u + (v.err.has_value() ? 1u : 0u) + (v.wifi_ip.has_value() ? 1u : 0u);
    if (auto e = w.write_map_header(n); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.ok); e != CborError::Ok) return e;
    if (auto e = w.write_uint(1); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.wifi_configured); e != CborError::Ok) return e;
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_bool(v.wss_configured); e != CborError::Ok) return e;
    if (v.err.has_value()) {
        if (auto e = w.write_uint(3); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.err->view()); e != CborError::Ok) return e;
    }
    if (v.wifi_ip.has_value()) {
        if (auto e = w.write_uint(4); e != CborError::Ok) return e;
        if (auto e = w.write_text(v.wifi_ip->view()); e != CborError::Ok) return e;
    }
    return CborError::Ok;
}

// ============================================================================
// Payload Decoders (with Semantic Validation Parity)
// ============================================================================

CborError decode_payload(std::span<const uint8_t> cbor, Hello& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = Hello{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_bounded_uint(r, out.protocol_version); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_fixed_string(r, out.device_id, 1); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = r.read_uint(out.boot_id); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_fixed_string(r, out.fw_version, 1); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = r.read_uint(out.capabilities); e != CborError::Ok) return e;
                break;
            case 5:
                if (auto e = read_bounded_uint(r, out.screen_w); e != CborError::Ok) return e;
                break;
            case 6:
                if (auto e = read_bounded_uint(r, out.screen_h); e != CborError::Ok) return e;
                break;
            case 7:
                if (auto e = r.read_uint(out.scene_revision); e != CborError::Ok) return e;
                break;
            case 8: {
                std::array<uint8_t, 32> h{};
                if (auto e = read_exact_bytes(r, h); e != CborError::Ok) return e;
                out.scene_hash = h;
                break;
            }
            case 9: {
                std::array<uint8_t, 32> n{};
                if (auto e = read_exact_bytes(r, n); e != CborError::Ok) return e;
                out.auth_nonce = n;
                break;
            }
            case 10: {
                std::array<uint8_t, 32> m{};
                if (auto e = read_exact_bytes(r, m); e != CborError::Ok) return e;
                out.auth_mac = m;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    constexpr uint64_t kHelloReq = 0xFFu | (1ull << 9u);
    if ((seen.low_mask & kHelloReq) != kHelloReq) return CborError::MissingRequiredField;
    if (out.protocol_version == 0u) return CborError::OutOfRange;
    if (!out.auth_nonce.has_value() || is_all_zero_32(*out.auth_nonce)) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, AuthChallenge& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = AuthChallenge{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_bounded_uint(r, out.protocol_version); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_fixed_string(r, out.hub_id, 1); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = r.read_uint(out.session_id); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = r.read_uint(out.negotiated_caps); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = read_exact_bytes(r, out.hub_nonce); e != CborError::Ok) return e;
                break;
            case 5:
                if (auto e = read_exact_bytes(r, out.hub_mac); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x3Fu) != 0x3Fu) return CborError::MissingRequiredField;
    if (out.protocol_version == 0u || is_all_zero_32(out.hub_nonce)) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, AuthResponse& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = AuthResponse{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.session_id); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_exact_bytes(r, out.device_mac); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return ((seen.low_mask & 0x03u) == 0x03u) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, HelloAck& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = HelloAck{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_bounded_uint(r, out.protocol_version); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = r.read_uint(out.session_id); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = r.read_uint(out.negotiated_caps); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = r.read_bool(out.authenticated); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = read_bounded_uint(r, out.initial_control_credits); e != CborError::Ok) return e;
                break;
            case 5:
                if (auto e = read_bounded_uint(r, out.initial_bulk_credits); e != CborError::Ok) return e;
                break;
            case 6:
                if (auto e = r.read_uint(out.utc_epoch_secs); e != CborError::Ok) return e;
                break;
            case 7: {
                FixedString<kMaxPosixTzLen> tz{};
                if (auto e = read_fixed_string(r, tz, 1); e != CborError::Ok) return e;
                out.posix_tz = tz;
                break;
            }
            case 8: {
                std::array<uint8_t, 32> mac{};
                if (auto e = read_exact_bytes(r, mac); e != CborError::Ok) return e;
                out.auth_mac = mac;
                break;
            }
            case 9: {
                FixedString<kMaxLabelLen> rr{};
                if (auto e = read_fixed_string(r, rr, 1); e != CborError::Ok) return e;
                out.reject_reason = rr;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x7Fu) != 0x7Fu) return CborError::MissingRequiredField;
    if (out.protocol_version == 0u) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, PingPong& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = PingPong{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            if (auto e = r.read_uint(out.ts_ms); e != CborError::Ok) return e;
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, CreditGrant& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = CreditGrant{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_bounded_uint<uint8_t>(r, out.lane, 1u); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_bounded_uint(r, out.credits); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return (seen.has(0) && seen.has(1)) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, Superseded& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = Superseded{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.new_session_id); e != CborError::Ok) return e;
                break;
            case 1: {
                FixedString<kMaxLabelLen> s{};
                if (auto e = read_fixed_string(r, s, 1); e != CborError::Ok) return e;
                out.reason = s;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, PowerTelemetry& out, uint8_t initial_depth) noexcept {
    CborReader r(cbor);
    if (!r.ok()) return r.error();
    if (auto e = decode_power_telemetry_reader(r, out, initial_depth); e != CborError::Ok) return e;
    return r.eof() ? CborError::Ok : CborError::TrailingBytes;
}

CborError decode_payload(std::span<const uint8_t> cbor, Telemetry& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = Telemetry{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = decode_power_telemetry_reader(r, out.power, next_depth);
                    e != CborError::Ok) {
                    return e;
                }
                break;
            case 1: {
                int32_t rssi = 0;
                if (auto e = read_bounded_int(r, rssi); e != CborError::Ok) return e;
                out.wifi_rssi_dbm = rssi;
                break;
            }
            case 2:
                if (auto e = read_bounded_uint(r, out.free_internal_sram_bytes); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_bounded_uint(r, out.largest_dma_block_bytes); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = read_bounded_uint(r, out.free_psram_bytes); e != CborError::Ok) return e;
                break;
            case 5: {
                uint8_t t = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, t, 2u); e != CborError::Ok) return e;
                out.active_transport = static_cast<ActiveTransportCode>(t);
                break;
            }
            case 6: {
                uint8_t d = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, d, 3u); e != CborError::Ok) return e;
                out.display_state = static_cast<DisplayStateCode>(d);
                break;
            }
            case 7:
                if (auto e = read_bounded_uint(r, out.rgb_underrun_count); e != CborError::Ok) return e;
                break;
            case 8:
                if (auto e = r.read_uint(out.uptime_ms); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    constexpr uint64_t kReq = (1ull << 0) | (1ull << 2) | (1ull << 3) | (1ull << 4) |
                              (1ull << 5) | (1ull << 6) | (1ull << 7) | (1ull << 8);
    if ((seen.low_mask & kReq) != kReq) return CborError::MissingRequiredField;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, ProtoError& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = ProtoError{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_bounded_uint(r, out.code); e != CborError::Ok) return e;
                break;
            case 1: {
                uint64_t ref = 0;
                if (auto e = r.read_uint(ref); e != CborError::Ok) return e;
                out.ref_seq = ref;
                break;
            }
            case 2: {
                FixedString<kMaxLabelLen> s{};
                if (auto e = read_fixed_string(r, s, 1); e != CborError::Ok) return e;
                out.message = s;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, InputEvent& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = InputEvent{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;

        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.event_id); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = r.read_uint(out.scene_revision); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_fixed_string(r, out.widget_id, 1); e != CborError::Ok) return e;
                break;
            case 3: {
                uint8_t k = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, k, 7u); e != CborError::Ok) return e;
                out.kind = static_cast<InputKind>(k);
                break;
            }
            case 4: {
                int32_t v = 0;
                if (auto e = read_bounded_int(r, v); e != CborError::Ok) return e;
                out.value = v;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x0Fu) != 0x0Fu) return CborError::MissingRequiredField;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, ReleaseAll& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = ReleaseAll{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            uint8_t reason = 0;
            if (auto e = read_bounded_uint<uint8_t>(r, reason, 3u); e != CborError::Ok) return e;
            out.reason = static_cast<ReleaseAllReason>(reason);
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, SceneBegin& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = SceneBegin{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.rev); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_bounded_uint(r, out.total_len); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_exact_bytes(r, out.sha256); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x07u) != 0x07u) return CborError::MissingRequiredField;
    if (out.rev == 0u || out.total_len == 0u) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, SceneChunk& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.rev); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_bounded_uint(r, out.offset); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_fixed_bytes(r, out.data, 1); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x07u) != 0x07u) return CborError::MissingRequiredField;
    if (out.rev == 0u) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, SceneCommit& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = SceneCommit{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            if (auto e = r.read_uint(out.rev); e != CborError::Ok) return e;
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if (!seen.has(0)) return CborError::MissingRequiredField;
    if (out.rev == 0u) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, SceneApplied& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = SceneApplied{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.rev); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = r.read_bool(out.ok); e != CborError::Ok) return e;
                break;
            case 2: {
                FixedString<kMaxLabelLen> s{};
                if (auto e = read_fixed_string(r, s, 1); e != CborError::Ok) return e;
                out.err = s;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return (seen.has(0) && seen.has(1)) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, ResyncRequired& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = ResyncRequired{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            if (auto e = r.read_uint(out.cur_rev); e != CborError::Ok) return e;
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, WidgetDelta& out, uint8_t initial_depth) noexcept {
    CborReader r(cbor);
    if (!r.ok()) return r.error();
    if (auto e = decode_widget_delta_reader(r, out, initial_depth); e != CborError::Ok) return e;
    return r.eof() ? CborError::Ok : CborError::TrailingBytes;
}

CborError decode_payload(std::span<const uint8_t> cbor, WidgetPatch& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_uint(out.base_rev); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = r.read_uint(out.patch_seq); e != CborError::Ok) return e;
                break;
            case 2: {
                if (next_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
                size_t arr_len = 0;
                if (auto e = r.read_array_header(arr_len); e != CborError::Ok) return e;
                if (arr_len > kMaxPatchesPerFrame) return CborError::InvalidLength;
                const uint8_t elem_depth = static_cast<uint8_t>(next_depth + 1u);
                for (size_t j = 0; j < arr_len; ++j) {
                    if (out.deltas.len >= kMaxPatchesPerFrame) return CborError::InvalidLength;
                    // Decode directly into target slot (zero WidgetDelta stack temporary!)
                    WidgetDelta& slot = out.deltas.items[out.deltas.len];
                    if (auto e = decode_widget_delta_reader(r, slot, elem_depth); e != CborError::Ok) {
                        return e;
                    }
                    ++out.deltas.len;
                }
                break;
            }
            case 3: {
                out.active_tab_id.emplace();
                if (auto e = read_fixed_string(r, *out.active_tab_id, 1); e != CborError::Ok) {
                    out.active_tab_id.reset();
                    return e;
                }
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return ((seen.low_mask & 0x07u) == 0x07u) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, OverlayItem& out, uint8_t initial_depth) noexcept {
    CborReader r(cbor);
    if (!r.ok()) return r.error();
    if (auto e = decode_overlay_item_reader(r, out, initial_depth); e != CborError::Ok) return e;
    return r.eof() ? CborError::Ok : CborError::TrailingBytes;
}

CborError decode_payload(std::span<const uint8_t> cbor, OverlayShow& out, uint8_t initial_depth) noexcept {
    out.reset();
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    auto fail = [&](CborError e) noexcept -> CborError {
        out.reset();
        return e;
    };

    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return fail(e);
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return fail(e);
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_fixed_string(r, out.overlay_id, 1); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            case 1:
                if (auto e = read_fixed_string(r, out.title, 1); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            case 2: {
                out.subtitle.emplace();
                if (auto e = read_fixed_string(r, *out.subtitle, 0); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            }
            case 3: {
                if (next_depth >= kMaxNestingDepth) return fail(CborError::MaxDepthExceeded);
                size_t arr_len = 0;
                if (auto e = r.read_array_header(arr_len); e != CborError::Ok) return fail(e);
                if (arr_len == 0u || arr_len > kMaxOverlayItems) {
                    return fail(CborError::InvalidLength);
                }
                const uint8_t elem_depth = static_cast<uint8_t>(next_depth + 1u);
                for (size_t j = 0; j < arr_len; ++j) {
                    // Decode directly into target slot (zero OverlayItem stack temporary!)
                    if (auto e = decode_overlay_item_reader(r, out.items[j], elem_depth);
                        e != CborError::Ok) {
                        return fail(e);
                    }
                    ++out.item_count;
                }
                break;
            }
            case 4: {
                uint32_t t = 0;
                if (auto e = read_bounded_uint<uint32_t>(r, t, kMaxOverlayTimeoutMs);
                    e != CborError::Ok) {
                    return fail(e);
                }
                out.timeout_ms = t;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return fail(e);
                break;
        }
    }

    if (!r.eof()) return fail(CborError::TrailingBytes);
    constexpr uint64_t kReq = (1ull << 0) | (1ull << 1) | (1ull << 3);
    if ((seen.low_mask & kReq) != kReq) return fail(CborError::MissingRequiredField);
    if (out.item_count == 0u || out.item_count > kMaxOverlayItems) {
        return fail(CborError::InvalidLength);
    }
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, OverlayDismiss& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = OverlayDismiss{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            out.overlay_id.emplace();
            if (auto e = read_fixed_string(r, *out.overlay_id, 1); e != CborError::Ok) {
                out.overlay_id.reset();
                return e;
            }
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    return r.eof() ? CborError::Ok : CborError::TrailingBytes;
}

CborError decode_payload(std::span<const uint8_t> cbor, OverlaySelect& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = OverlaySelect{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_fixed_string(r, out.overlay_id, 1); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_fixed_string(r, out.item_id, 1); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_bounded_uint<uint16_t>(
                        r, out.index, static_cast<uint64_t>(kMaxOverlayItems - 1u));
                    e != CborError::Ok) {
                    return e;
                }
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return ((seen.low_mask & 0x07u) == 0x07u) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, Toast& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = Toast{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_fixed_string(r, out.message, 1); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_bounded_uint(r, out.duration_ms); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return (seen.has(0) && seen.has(1)) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, AssetPutStart& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = AssetPutStart{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_exact_bytes(r, out.hash16); e != CborError::Ok) return e;
                break;
            case 1: {
                uint8_t f = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, f, 3u); e != CborError::Ok) return e;
                out.fmt = static_cast<AssetFormat>(f);
                break;
            }
            case 2:
                if (auto e = read_bounded_uint(r, out.width); e != CborError::Ok) return e;
                break;
            case 3:
                if (auto e = read_bounded_uint(r, out.height); e != CborError::Ok) return e;
                break;
            case 4:
                if (auto e = read_bounded_uint(r, out.total_len); e != CborError::Ok) return e;
                break;
            case 5: {
                uint8_t t = 0;
                if (auto e = read_bounded_uint<uint8_t>(r, t, 1u); e != CborError::Ok) return e;
                out.target = static_cast<AssetTarget>(t);
                break;
            }
            case 6:
                if (auto e = read_exact_bytes(r, out.sha256_full); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if ((seen.low_mask & 0x7Fu) != 0x7Fu) return CborError::MissingRequiredField;
    if (out.width == 0u || out.height == 0u || out.total_len == 0u) return CborError::OutOfRange;
    if (std::memcmp(out.hash16.data(), out.sha256_full.data(), 16u) != 0) {
        return CborError::OutOfRange;
    }
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, AssetPutChunk& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out.reset();
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_exact_bytes(r, out.hash16); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_bounded_uint(r, out.offset); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = read_fixed_bytes(r, out.data, 1); e != CborError::Ok) return e;
                break;
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return ((seen.low_mask & 0x07u) == 0x07u) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, AssetPutCommit& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = AssetPutCommit{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            if (auto e = read_exact_bytes(r, out.hash16); e != CborError::Ok) return e;
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, AssetAck& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = AssetAck{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = read_exact_bytes(r, out.hash16); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = read_bounded_uint(r, out.next_offset); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = r.read_bool(out.ok); e != CborError::Ok) return e;
                break;
            case 3: {
                FixedString<kMaxLabelLen> s{};
                if (auto e = read_fixed_string(r, s, 1); e != CborError::Ok) return e;
                out.err = s;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return ((seen.low_mask & 0x07u) == 0x07u) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, EnterBootloader& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = EnterBootloader{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            if (auto e = read_bounded_uint(r, out.confirm_magic); e != CborError::Ok) return e;
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    if (!seen.has(0)) return CborError::MissingRequiredField;
    if (out.confirm_magic != kBootloaderMagic) return CborError::OutOfRange;
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, Reboot& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = Reboot{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        if (schema_key(is_neg, arg) == 0) {
            if (auto e = read_bounded_uint(r, out.delay_ms); e != CborError::Ok) return e;
        } else {
            if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return seen.has(0) ? CborError::Ok : CborError::MissingRequiredField;
}

CborError decode_payload(std::span<const uint8_t> cbor, ProvisionNet& out, uint8_t initial_depth) noexcept {
    out.reset();
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    auto fail = [&](CborError e) noexcept -> CborError {
        out.reset();
        return e;
    };

    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return fail(e);
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return fail(e);
        switch (schema_key(is_neg, arg)) {
            case 0: {
                out.wifi_ssid.emplace();
                if (auto e = read_fixed_string_no_nul(r, *out.wifi_ssid, 1); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            }
            case 1: {
                out.wifi_pass.emplace();
                if (auto e = read_fixed_string_no_nul(r, *out.wifi_pass, 0); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            }
            case 2: {
                out.hub_wss_url.emplace();
                if (auto e = read_fixed_string_no_nul(r, *out.hub_wss_url, 1); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            }
            case 3: {
                out.hub_cert_pem.emplace();
                if (auto e = read_fixed_string_no_nul(r, *out.hub_cert_pem, 1); e != CborError::Ok) {
                    return fail(e);
                }
                break;
            }
            case 4: {
                std::array<uint8_t, 32> fp{};
                if (auto e = read_exact_bytes(r, fp); e != CborError::Ok) return fail(e);
                out.hub_cert_sha256 = fp;
                break;
            }
            case 5: {
                std::span<const uint8_t> sp{};
                if (auto e = r.read_bytes(sp); e != CborError::Ok) return fail(e);
                if (sp.size() < kMinPskLen || sp.size() > out.psk.size()) {
                    return fail(CborError::InvalidLength);
                }
                std::memcpy(out.psk.data(), sp.data(), sp.size());
                out.psk_len = sp.size();
                out.has_psk = true;
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return fail(e);
                break;
        }
    }

    if (!r.eof()) return fail(CborError::TrailingBytes);
    return CborError::Ok;
}

CborError decode_payload(std::span<const uint8_t> cbor, ProvisionNetAck& out, uint8_t initial_depth) noexcept {
    if (initial_depth >= kMaxNestingDepth) return CborError::MaxDepthExceeded;
    CborReader r(cbor);
    if (!r.ok()) return r.error();

    size_t count = 0;
    if (auto e = r.read_map_header(count); e != CborError::Ok) return e;

    out = ProvisionNetAck{};
    MapKeyTracker seen{};
    const uint8_t next_depth = static_cast<uint8_t>(initial_depth + 1u);

    for (size_t i = 0; i < count; ++i) {
        bool is_neg  = false;
        uint64_t arg = 0;
        if (auto e = r.read_map_key_int(is_neg, arg); e != CborError::Ok) return e;
        if (auto e = seen.mark(is_neg, arg); e != CborError::Ok) return e;
        switch (schema_key(is_neg, arg)) {
            case 0:
                if (auto e = r.read_bool(out.ok); e != CborError::Ok) return e;
                break;
            case 1:
                if (auto e = r.read_bool(out.wifi_configured); e != CborError::Ok) return e;
                break;
            case 2:
                if (auto e = r.read_bool(out.wss_configured); e != CborError::Ok) return e;
                break;
            case 3: {
                out.err.emplace();
                if (auto e = read_fixed_string(r, *out.err, 1); e != CborError::Ok) {
                    out.err.reset();
                    return e;
                }
                break;
            }
            case 4: {
                out.wifi_ip.emplace();
                if (auto e = read_fixed_string(r, *out.wifi_ip, 1); e != CborError::Ok) {
                    out.wifi_ip.reset();
                    return e;
                }
                break;
            }
            default:
                if (auto e = r.skip_value(next_depth); e != CborError::Ok) return e;
                break;
        }
    }

    if (!r.eof()) return CborError::TrailingBytes;
    return ((seen.low_mask & 0x07u) == 0x07u) ? CborError::Ok : CborError::MissingRequiredField;
}

}  // namespace openplaten
