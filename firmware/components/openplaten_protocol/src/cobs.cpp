#include "openplaten/cobs.hpp"
#include "openplaten/auth.hpp"
#include "openplaten/crc16.hpp"

namespace openplaten {

namespace {

// Streaming COBS encoder helper over one or more contiguous input chunks.
class CobsStreamEncoder {
public:
    explicit CobsStreamEncoder(std::span<uint8_t> out) noexcept : out_(out) {
        if (!out_.empty()) {
            code_idx_  = 0;
            write_idx_ = 1;
            code_      = 1;
            ok_        = true;
        }
    }

    bool push(std::span<const uint8_t> chunk) noexcept {
        if (!ok_) {
            return false;
        }
        for (uint8_t byte : chunk) {
            if (need_new_block_) {
                if (write_idx_ >= out_.size()) {
                    ok_ = false;
                    return false;
                }
                code_idx_       = write_idx_++;
                code_           = 1;
                need_new_block_ = false;
            }
            if (byte == 0u) {
                out_[code_idx_] = code_;
                if (write_idx_ >= out_.size()) {
                    ok_ = false;
                    return false;
                }
                code_idx_ = write_idx_++;
                code_     = 1;
            } else {
                if (write_idx_ >= out_.size()) {
                    ok_ = false;
                    return false;
                }
                out_[write_idx_++] = byte;
                ++code_;
                if (code_ == 0xFFu) {
                    out_[code_idx_] = code_;
                    need_new_block_ = true;
                    code_           = 1;
                }
            }
        }
        return true;
    }

    [[nodiscard]] std::optional<size_t> finish() noexcept {
        if (!ok_) {
            return std::nullopt;
        }
        if (!need_new_block_) {
            out_[code_idx_] = code_;
        }
        return write_idx_;
    }

private:
    std::span<uint8_t> out_;
    size_t code_idx_     = 0;
    size_t write_idx_    = 0;
    uint8_t code_        = 1;
    bool need_new_block_ = false;
    bool ok_             = false;
};

}  // namespace

std::optional<size_t> cobs_encode(std::span<const uint8_t> input,
                                  std::span<uint8_t> output) noexcept {
    if (output.empty()) {
        return std::nullopt;
    }
    if (input.empty()) {
        output[0] = 0x01u;
        return 1u;
    }
    CobsStreamEncoder enc(output);
    if (!enc.push(input)) {
        return std::nullopt;
    }
    return enc.finish();
}

std::optional<size_t> cobs_decode(std::span<const uint8_t> input,
                                  std::span<uint8_t> output) noexcept {
    if (input.empty()) {
        return std::nullopt;
    }

    size_t read_idx  = 0;
    size_t write_idx = 0;

    while (read_idx < input.size()) {
        const uint8_t code = input[read_idx++];
        if (code == 0u) {
            return std::nullopt;  // Unexpected delimiter inside COBS body
        }

        const size_t copy_len = static_cast<size_t>(code) - 1u;
        if (copy_len > input.size() - read_idx) {
            return std::nullopt;  // Truncated block (overflow-safe)
        }
        if (copy_len > output.size() - write_idx) {
            return std::nullopt;  // Output buffer overflow (overflow-safe)
        }

        for (size_t i = 0; i < copy_len; ++i) {
            const uint8_t b = input[read_idx++];
            if (b == 0u) {
                return std::nullopt;  // Embedded zero is illegal in COBS
            }
            output[write_idx++] = b;
        }

        // A code < 0xFF implies a trailing 0x00 unless we reached end of input.
        if (code < 0xFFu && read_idx < input.size()) {
            if (write_idx >= output.size()) {
                return std::nullopt;
            }
            output[write_idx++] = 0u;
        }
    }

    return write_idx;
}

std::optional<size_t> usb_frame_encode(std::span<const uint8_t> cbor_payload,
                                       std::span<uint8_t> wire_out) noexcept {
    if (cbor_payload.empty() || cbor_payload.size() > kMaxCborPayload) {
        return std::nullopt;
    }
    if (wire_out.size() < 2u) {
        return std::nullopt;
    }

    const uint16_t crc = crc16_ibm3740(cbor_payload);
    std::array<uint8_t, kCrc16WireSize> crc_le{};
    crc16_write_le(crc_le.data(), crc);

    // Reserve 1 byte for trailing 0x00 delimiter and enforce kMaxWireUsbFrame cap.
    const size_t max_body = (wire_out.size() < kMaxWireUsbFrame)
                                ? (wire_out.size() - 1u)
                                : (kMaxWireUsbFrame - 1u);

    CobsStreamEncoder enc(wire_out.subspan(0, max_body));
    if (!enc.push(cbor_payload) || !enc.push(crc_le)) {
        return std::nullopt;
    }
    const auto encoded_len = enc.finish();
    if (!encoded_len.has_value()) {
        return std::nullopt;
    }
    if (*encoded_len + 1u > kMaxWireUsbFrame || *encoded_len + 1u > wire_out.size()) {
        return std::nullopt;
    }

    wire_out[*encoded_len] = 0x00u;
    return *encoded_len + 1u;
}

std::optional<size_t> usb_frame_decode(std::span<const uint8_t> wire_no_delim,
                                       std::span<uint8_t> cbor_out,
                                       std::span<uint8_t> scratch) noexcept {
    if (wire_no_delim.empty() || wire_no_delim.size() >= kMaxWireUsbFrame) {
        return std::nullopt;
    }
    if (scratch.size() < kMaxUnencodedUsb) {
        return std::nullopt;
    }

    const std::span<uint8_t> decode_buf = scratch.subspan(0, kMaxUnencodedUsb);
    const auto decoded_len = cobs_decode(wire_no_delim, decode_buf);
    if (!decoded_len.has_value()) {
        return std::nullopt;
    }
    if (*decoded_len <= kCrc16WireSize || *decoded_len > kMaxUnencodedUsb) {
        return std::nullopt;
    }

    const size_t payload_len = *decoded_len - kCrc16WireSize;
    if (payload_len > cbor_out.size()) {
        return std::nullopt;
    }

    const uint16_t expected_crc = crc16_read_le(decode_buf.data() + payload_len);
    const uint16_t actual_crc =
        crc16_ibm3740(std::span<const uint8_t>(decode_buf.data(), payload_len));
    if (actual_crc != expected_crc) {
        return std::nullopt;
    }

    for (size_t i = 0; i < payload_len; ++i) {
        cbor_out[i] = decode_buf[i];
    }
    return payload_len;
}

void UsbFrameDecoder::reset(bool clear_stats) noexcept {
    rx_len_     = 0;
    overflowed_ = false;
    if (clear_stats) {
        stats_ = UsbDecoderStats{};
    }
}

void UsbFrameDecoder::secure_zero_buffers() noexcept {
    secure_zero(rx_buf_.data(), rx_buf_.size());
    secure_zero(decode_buf_.data(), decode_buf_.size());
}

UsbDecodeEvent UsbFrameDecoder::feed_byte(uint8_t byte,
                                          std::span<const uint8_t>& out_payload) noexcept {
    out_payload = {};

    if (byte == 0x00u) {
        if (overflowed_) {
            overflowed_ = false;
            rx_len_     = 0;
            ++stats_.oversize_errors;
            return UsbDecodeEvent::OversizeError;
        }
        if (rx_len_ == 0u) {
            ++stats_.empty_delims;
            return UsbDecodeEvent::EmptyDelimiter;
        }

        const std::span<const uint8_t> encoded(rx_buf_.data(), rx_len_);
        rx_len_ = 0;

        const auto decoded_len = cobs_decode(encoded, decode_buf_);
        if (!decoded_len.has_value() || *decoded_len <= kCrc16WireSize ||
            *decoded_len > kMaxUnencodedUsb) {
            ++stats_.cobs_errors;
            return UsbDecodeEvent::CobsError;
        }

        const size_t payload_len = *decoded_len - kCrc16WireSize;
        const std::span<const uint8_t> payload(decode_buf_.data(), payload_len);
        const uint16_t expected_crc = crc16_read_le(decode_buf_.data() + payload_len);
        const uint16_t actual_crc   = crc16_ibm3740(payload);

        if (actual_crc != expected_crc) {
            ++stats_.crc_errors;
            return UsbDecodeEvent::CrcError;
        }

        ++stats_.frames_ok;
        out_payload = payload;
        return UsbDecodeEvent::FrameReady;
    }

    if (!overflowed_) {
        if (rx_len_ < kMaxEncodedBody) {
            rx_buf_[rx_len_++] = byte;
        } else {
            overflowed_ = true;
        }
    }
    return UsbDecodeEvent::NeedMoreData;
}

}  // namespace openplaten
