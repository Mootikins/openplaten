#pragma once

#include <cstddef>
#include <cstdint>
#include <span>

namespace openplaten {

/// CRC-16/IBM-3740 (also known as CCITT-FALSE):
///   poly   = 0x1021
///   init   = 0xFFFF
///   refin  = false
///   refout = false
///   xorout = 0x0000
///   check("123456789") == 0x29B1
inline constexpr uint16_t kCrc16Poly = 0x1021u;
inline constexpr uint16_t kCrc16Init = 0xFFFFu;

/// Compute (or continue) CRC-16/IBM-3740 over a byte span.
[[nodiscard]] uint16_t crc16_ibm3740(std::span<const uint8_t> data,
                                     uint16_t init = kCrc16Init) noexcept;

/// Encode a 16-bit CRC as 2 little-endian wire bytes.
inline constexpr void crc16_write_le(uint8_t* dst, uint16_t crc) noexcept {
    dst[0] = static_cast<uint8_t>(crc & 0xFFu);
    dst[1] = static_cast<uint8_t>((crc >> 8u) & 0xFFu);
}

/// Decode a 16-bit CRC from 2 little-endian wire bytes.
[[nodiscard]] inline constexpr uint16_t crc16_read_le(const uint8_t* src) noexcept {
    return static_cast<uint16_t>(static_cast<uint16_t>(src[0]) |
                                 (static_cast<uint16_t>(src[1]) << 8u));
}

}  // namespace openplaten
