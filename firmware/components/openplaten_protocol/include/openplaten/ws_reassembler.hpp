#pragma once

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <span>

#include "openplaten/cobs.hpp"

namespace openplaten {

/// RFC 6455 WebSocket opcode values (low 4 bits of op_code).
inline constexpr uint8_t kWsOpcodeCont   = 0x00u;
inline constexpr uint8_t kWsOpcodeText   = 0x01u;
inline constexpr uint8_t kWsOpcodeBinary = 0x02u;
inline constexpr uint8_t kWsOpcodeClose  = 0x08u;
inline constexpr uint8_t kWsOpcodePing   = 0x09u;
inline constexpr uint8_t kWsOpcodePong   = 0x0Au;

enum class WsReassembleEvent : uint8_t {
    NeedMoreData = 0,
    MessageReady,
    IgnoredControlOrText,
    DroppedError,
};

/// Zero-allocation, bounded RFC 6455 binary WebSocket message reassembler.
///
/// Correctly handles BOTH:
///   1. Single large binary frames delivered across multiple `esp_websocket_client`
///      `WEBSOCKET_EVENT_DATA` buffer chunks (`payload_offset` advancing toward `payload_len`), AND
///   2. Multi-frame RFC 6455 fragmentation (`BINARY(fin=false)` followed by one or more
///      `CONT(fin=false)` frames and a terminating `CONT(fin=true)` frame),
/// while ignoring interleaved control frames (PING/PONG/CLOSE) without disturbing
/// in-progress binary reassembly and enforcing a hard `max_msg_bytes` ceiling.
class WsBinaryReassembler {
public:
    explicit WsBinaryReassembler(std::span<uint8_t> staging_buf) noexcept
        : buf_(staging_buf) {}

    void reset() noexcept {
        msg_active_   = false;
        overflow_     = false;
        msg_len_      = 0;
        frame_offset_ = 0;
    }

    /// Feed a single `WEBSOCKET_EVENT_DATA` chunk.
    /// When `WsReassembleEvent::MessageReady` is returned, `out_message` points to the
    /// complete reassembled binary payload inside `staging_buf` (valid until next `feed_chunk`).
    [[nodiscard]] WsReassembleEvent feed_chunk(uint8_t raw_opcode,
                                               bool fin,
                                               size_t payload_offset,
                                               size_t payload_len,
                                               std::span<const uint8_t> chunk,
                                               std::span<const uint8_t>& out_message) noexcept {
        out_message = {};
        const uint8_t opcode = static_cast<uint8_t>(raw_opcode & 0x0Fu);

        // Interleaved RFC 6455 control frames must never corrupt an in-progress binary message.
        if (opcode == kWsOpcodePing || opcode == kWsOpcodePong || opcode == kWsOpcodeClose) {
            return WsReassembleEvent::IgnoredControlOrText;
        }
        // Text frames are not used by the canonical CBOR wire protocol.
        if (opcode == kWsOpcodeText) {
            reset();
            return WsReassembleEvent::IgnoredControlOrText;
        }
        if (opcode != kWsOpcodeBinary && opcode != kWsOpcodeCont) {
            return WsReassembleEvent::IgnoredControlOrText;
        }

        // Reject malformed frame metadata immediately.
        if (payload_offset > payload_len || chunk.size() > (payload_len - payload_offset)) {
            overflow_ = true;
            if (fin && payload_offset + chunk.size() >= payload_len) {
                reset();
            }
            return WsReassembleEvent::DroppedError;
        }

        const bool frame_complete = (payload_offset + chunk.size() == payload_len);

        if (opcode == kWsOpcodeBinary && payload_offset == 0u) {
            // Start of a new RFC 6455 binary message.
            msg_active_   = true;
            overflow_     = false;
            msg_len_      = 0u;
            frame_offset_ = 0u;
        } else if (opcode == kWsOpcodeCont && payload_offset == 0u) {
            // Start of a continuation frame within an existing fragmented binary message.
            if (!msg_active_) {
                if (fin && frame_complete) {
                    reset();
                }
                return WsReassembleEvent::DroppedError;
            }
            frame_offset_ = 0u;
        } else {
            // Subsequent buffer chunk of the current frame (payload_offset > 0).
            if (!msg_active_) {
                if (fin && frame_complete) {
                    reset();
                }
                return WsReassembleEvent::DroppedError;
            }
        }

        if (overflow_) {
            if (fin && frame_complete) {
                reset();
            }
            return WsReassembleEvent::DroppedError;
        }

        // Validate per-frame offset continuity and cumulative message capacity.
        const size_t remaining_in_frame = payload_len - payload_offset;
        if (payload_offset != frame_offset_ ||
            remaining_in_frame > (buf_.size() - msg_len_) ||
            chunk.size() > (buf_.size() - msg_len_)) {
            overflow_ = true;
            if (fin && frame_complete) {
                reset();
            }
            return WsReassembleEvent::DroppedError;
        }

        if (!chunk.empty()) {
            std::memcpy(buf_.data() + msg_len_, chunk.data(), chunk.size());
            msg_len_ += chunk.size();
            frame_offset_ += chunk.size();
        }

        if (fin && frame_complete) {
            const size_t final_len = msg_len_;
            reset();
            if (final_len == 0u) {
                return WsReassembleEvent::DroppedError;
            }
            out_message = std::span<const uint8_t>(buf_.data(), final_len);
            return WsReassembleEvent::MessageReady;
        }

        return WsReassembleEvent::NeedMoreData;
    }

    [[nodiscard]] bool is_message_active() const noexcept { return msg_active_; }
    [[nodiscard]] size_t buffered_bytes() const noexcept { return msg_len_; }

private:
    std::span<uint8_t> buf_{};
    bool msg_active_     = false;
    bool overflow_       = false;
    size_t msg_len_      = 0;
    size_t frame_offset_ = 0;
};

}  // namespace openplaten
