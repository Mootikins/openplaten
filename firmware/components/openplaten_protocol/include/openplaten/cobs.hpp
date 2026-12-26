#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <span>

namespace openplaten {

/// Strict wire bounds matching protocol/schema.cddl
inline constexpr size_t kMaxCborPayload   = 4096u;
inline constexpr size_t kCrc16WireSize    = 2u;
inline constexpr size_t kMaxUnencodedUsb  = kMaxCborPayload + kCrc16WireSize;  // 4098
inline constexpr size_t kMaxWireUsbFrame  = 4120u;  // including trailing 0x00 delimiter

/// Maximum COBS-encoded size (excluding trailing 0x00) for an input of `n` bytes.
[[nodiscard]] inline constexpr size_t cobs_max_encoded_size(size_t input_len) noexcept {
    return input_len + (input_len / 254u) + 1u;
}

/// Raw COBS encode (does NOT append trailing 0x00 delimiter).
/// Returns encoded length on success, or std::nullopt if `output` is too small.
[[nodiscard]] std::optional<size_t> cobs_encode(std::span<const uint8_t> input,
                                                std::span<uint8_t> output) noexcept;

/// Raw COBS decode (input MUST NOT contain 0x00).
/// Returns decoded length on success, or std::nullopt on malformed COBS or insufficient output.
[[nodiscard]] std::optional<size_t> cobs_decode(std::span<const uint8_t> input,
                                                std::span<uint8_t> output) noexcept;

/// Encode a canonical CBOR payload into a complete USB wire frame:
///   COBS(cbor_payload || crc16_le(cbor_payload)) || 0x00
/// Enforces 1 <= cbor_payload.size() <= kMaxCborPayload and total wire length <= kMaxWireUsbFrame.
/// Zero heap allocations.
[[nodiscard]] std::optional<size_t> usb_frame_encode(std::span<const uint8_t> cbor_payload,
                                                     std::span<uint8_t> wire_out) noexcept;

/// Decode a single USB frame (WITHOUT the trailing 0x00 delimiter), verifying COBS integrity
/// and CRC-16/IBM-3740. Uses caller-provided `scratch` (>= kMaxUnencodedUsb) to guarantee
/// zero stack/heap bloat on FreeRTOS tasks. Returns decoded CBOR payload length on success.
[[nodiscard]] std::optional<size_t> usb_frame_decode(std::span<const uint8_t> wire_no_delim,
                                                     std::span<uint8_t> cbor_out,
                                                     std::span<uint8_t> scratch) noexcept;

enum class UsbDecodeEvent : uint8_t {
    NeedMoreData = 0,
    FrameReady,
    EmptyDelimiter,
    CobsError,
    CrcError,
    OversizeError,
};

struct UsbDecoderStats {
    uint32_t frames_ok       = 0;
    uint32_t empty_delims    = 0;
    uint32_t cobs_errors     = 0;
    uint32_t crc_errors      = 0;
    uint32_t oversize_errors = 0;
};

/// Streaming, zero-allocation USB frame decoder.
/// Tolerates boot logs, panic text, or random noise between 0x00 delimiters and
/// automatically resynchronizes on the next valid COBS+CRC16 frame.
class UsbFrameDecoder {
public:
    UsbFrameDecoder() noexcept = default;

    /// Reset internal accumulation state (preserves stats unless `clear_stats` is true).
    void reset(bool clear_stats = false) noexcept;

    /// Securely zeroize `rx_buf_` and `decode_buf_` via `openplaten::secure_zero` without
    /// disturbing `rx_len_`, `overflowed_`, or `stats_` (call right after handling a
    /// sensitive frame such as `ProvisionNet` once `out_payload` is no longer needed).
    void secure_zero_buffers() noexcept;

    /// Feed a single byte from the USB stream.
    /// When returning UsbDecodeEvent::FrameReady, `out_payload` points into internal
    /// static storage valid until the next `feed_byte` / `feed` / `reset` call.
    [[nodiscard]] UsbDecodeEvent feed_byte(uint8_t byte,
                                           std::span<const uint8_t>& out_payload) noexcept;

    /// Feed a chunk of bytes, invoking `on_frame(std::span<const uint8_t>)` for every
    /// valid CBOR payload decoded. Returns the number of valid frames emitted.
    template <typename Fn>
    size_t feed(std::span<const uint8_t> bytes, Fn&& on_frame) noexcept {
        size_t count = 0;
        for (uint8_t b : bytes) {
            std::span<const uint8_t> payload{};
            if (feed_byte(b, payload) == UsbDecodeEvent::FrameReady) {
                on_frame(payload);
                ++count;
            }
        }
        return count;
    }

    [[nodiscard]] const UsbDecoderStats& stats() const noexcept { return stats_; }

private:
    // Max non-zero bytes before trailing 0x00 delimiter is kMaxWireUsbFrame - 1.
    static constexpr size_t kMaxEncodedBody = kMaxWireUsbFrame - 1u;

    std::array<uint8_t, kMaxEncodedBody> rx_buf_{};
    std::array<uint8_t, kMaxUnencodedUsb> decode_buf_{};
    size_t rx_len_     = 0;
    bool overflowed_   = false;
    UsbDecoderStats stats_{};
};

}  // namespace openplaten
