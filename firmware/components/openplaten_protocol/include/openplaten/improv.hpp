#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>
#include <string_view>

#include "openplaten/cbor_codec.hpp"

namespace openplaten {

// ============================================================================
// Standard Improv Wi-Fi Serial v1 Framing & Codec
// Spec: https://www.improv-wifi.com/serial/
//
// Wire layout (total <= 256 bytes):
//   [0..5]       Magic header: "IMPROV" (0x49 0x4D 0x50 0x52 0x4F 0x56)
//   [6]          Version:      0x01
//   [7]          Type:         0x01 CurrentState | 0x02 ErrorState |
//                              0x03 RpcCommand   | 0x04 RpcResult
//   [8]          Length (L):   0..246 (payload byte count)
//   [9..9+L-1]   Payload:      L bytes
//   [9+L]        Checksum:     sum(bytes[0 .. 9+L-1]) & 0xFF
// ============================================================================

inline constexpr std::array<uint8_t, 6> kImprovMagic = {
    'I', 'M', 'P', 'R', 'O', 'V',
};
inline constexpr uint8_t kImprovVersion          = 0x01u;
inline constexpr size_t  kImprovHeaderSize       = 9u;
inline constexpr size_t  kImprovChecksumSize     = 1u;
inline constexpr size_t  kImprovMaxPacketBytes   = 256u;
inline constexpr size_t  kImprovMaxPayloadBytes  = kImprovMaxPacketBytes - kImprovHeaderSize - kImprovChecksumSize;  // 246
inline constexpr size_t  kImprovMaxSsidLen       = 32u;
inline constexpr size_t  kImprovMaxPasswordLen   = 64u;
inline constexpr size_t  kImprovMaxResultStrings = 4u;
inline constexpr size_t  kImprovMaxResultStrLen  = 64u;

enum class ImprovPacketType : uint8_t {
    CurrentState = 0x01u,
    ErrorState   = 0x02u,
    RpcCommand   = 0x03u,
    RpcResult    = 0x04u,
};

enum class ImprovState : uint8_t {
    Stopped               = 0x00u,
    AwaitingAuthorization = 0x01u,
    Ready                 = 0x02u,
    Provisioning          = 0x03u,
    Provisioned           = 0x04u,
};

enum class ImprovError : uint8_t {
    NoError           = 0x00u,
    InvalidRpcPacket  = 0x01u,
    UnknownRpcCommand = 0x02u,
    UnableToConnect   = 0x03u,
    NotAuthorized     = 0x04u,
    UnknownError      = 0xFFu,
};

enum class ImprovRpcCommand : uint8_t {
    SendWifiSettings    = 0x01u,
    RequestCurrentState = 0x02u,
    RequestDeviceInfo   = 0x03u,
    RequestScan         = 0x04u,
};

enum class ImprovStatus : uint8_t {
    Ok = 0,
    InvalidMagic,
    UnsupportedVersion,
    InvalidType,
    LengthTooLarge,
    Truncated,
    TrailingBytes,
    ChecksumMismatch,
    InvalidPayload,
    UnknownCommand,
    BufferTooSmall,
};

struct ImprovWifiSettings {
    FixedString<kImprovMaxSsidLen> ssid{};
    FixedString<kImprovMaxPasswordLen> password{};

    void clear_sensitive() noexcept;
};

struct ImprovPacket {
    ImprovPacketType type       = ImprovPacketType::CurrentState;
    ImprovState state           = ImprovState::Ready;
    ImprovError error           = ImprovError::NoError;
    ImprovRpcCommand command    = ImprovRpcCommand::RequestCurrentState;
    ImprovWifiSettings wifi{};
    FixedVec<FixedString<kImprovMaxResultStrLen>, kImprovMaxResultStrings> result_strings{};

    ImprovPacket() noexcept                               = default;
    ImprovPacket(const ImprovPacket&) noexcept            = default;
    ImprovPacket& operator=(const ImprovPacket&) noexcept = default;
    ~ImprovPacket() noexcept { reset(); }

    void reset() noexcept;
};

/// Compute Improv Wi-Fi Serial 1-byte additive checksum over `bytes` (mod 256).
[[nodiscard]] uint8_t improv_checksum(std::span<const uint8_t> bytes) noexcept;

/// Parse and strictly validate a complete Improv Wi-Fi Serial v1 packet.
[[nodiscard]] ImprovStatus parse_improv_packet(std::span<const uint8_t> frame,
                                               ImprovPacket& out) noexcept;

/// Encode a `CurrentState` (`0x01`) packet.
[[nodiscard]] ImprovStatus encode_improv_current_state(ImprovState state,
                                                       std::span<uint8_t> out_buf,
                                                       size_t& out_len) noexcept;

/// Encode an `ErrorState` (`0x02`) packet.
[[nodiscard]] ImprovStatus encode_improv_error_state(ImprovError err,
                                                     std::span<uint8_t> out_buf,
                                                     size_t& out_len) noexcept;

/// Encode an `RpcCommand` (`0x03`) `SendWifiSettings` (`0x01`) packet.
[[nodiscard]] ImprovStatus encode_improv_rpc_send_wifi(std::string_view ssid,
                                                       std::string_view password,
                                                       std::span<uint8_t> out_buf,
                                                       size_t& out_len) noexcept;

/// Encode a zero-argument `RpcCommand` (`RequestCurrentState` / `RequestDeviceInfo` / `RequestScan`).
[[nodiscard]] ImprovStatus encode_improv_rpc_command(ImprovRpcCommand cmd,
                                                     std::span<uint8_t> out_buf,
                                                     size_t& out_len) noexcept;

/// Encode an `RpcResult` (`0x04`) packet containing 0..4 length-prefixed strings.
[[nodiscard]] ImprovStatus encode_improv_rpc_result(ImprovRpcCommand cmd,
                                                    std::span<const std::string_view> strings,
                                                    std::span<uint8_t> out_buf,
                                                    size_t& out_len) noexcept;

enum class ImprovDecodeEvent : uint8_t {
    NeedMoreData = 0,
    PacketReady,
    HeaderError,
    ChecksumError,
    PayloadError,
};

struct ImprovDecoderStats {
    uint32_t packets_ok      = 0;
    uint32_t header_errors   = 0;
    uint32_t checksum_errors = 0;
    uint32_t payload_errors  = 0;
};

/// Zero-allocation streaming Improv Wi-Fi Serial v1 decoder.
/// Scans for the 6-byte "IMPROV" magic header, tolerates leading noise/newlines,
/// enforces the 256-byte hard frame ceiling, and zeroizes credential bytes on reset.
class ImprovStreamDecoder {
public:
    ImprovStreamDecoder() noexcept = default;
    ~ImprovStreamDecoder() noexcept;

    void reset() noexcept;

    /// Feed a single byte. When `ImprovDecodeEvent::PacketReady` is returned,
    /// `out_packet` is populated with the validated packet.
    [[nodiscard]] ImprovDecodeEvent feed_byte(uint8_t byte, ImprovPacket& out_packet) noexcept;

    /// Feed a byte slice, invoking `on_packet(const ImprovPacket&)` for each valid packet.
    template <typename Fn>
    size_t feed(std::span<const uint8_t> bytes, Fn&& on_packet) noexcept {
        size_t count = 0;
        ImprovPacket pkt{};
        for (uint8_t b : bytes) {
            if (feed_byte(b, pkt) == ImprovDecodeEvent::PacketReady) {
                ++count;
                on_packet(pkt);
                pkt.reset();
            }
        }
        return count;
    }

    /// True once the full 6-byte "IMPROV" magic header has been matched and the
    /// remainder of the packet is actively being received.
    [[nodiscard]] bool in_frame() const noexcept { return pos_ >= kImprovMagic.size(); }

    [[nodiscard]] const ImprovDecoderStats& stats() const noexcept { return stats_; }

private:
    std::array<uint8_t, kImprovMaxPacketBytes> buf_{};
    size_t pos_           = 0;
    size_t expected_len_  = 0;
    ImprovDecoderStats stats_{};
};

}  // namespace openplaten
