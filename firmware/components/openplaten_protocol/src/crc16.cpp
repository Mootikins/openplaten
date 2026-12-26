#include "openplaten/crc16.hpp"

#include <array>

namespace openplaten {
namespace {

constexpr std::array<uint16_t, 256> make_crc16_table() noexcept {
    std::array<uint16_t, 256> table{};
    for (uint32_t i = 0; i < 256u; ++i) {
        uint16_t crc = static_cast<uint16_t>(i << 8u);
        for (int bit = 0; bit < 8; ++bit) {
            if ((crc & 0x8000u) != 0u) {
                crc = static_cast<uint16_t>((crc << 1u) ^ kCrc16Poly);
            } else {
                crc = static_cast<uint16_t>(crc << 1u);
            }
        }
        table[i] = crc;
    }
    return table;
}

inline constexpr std::array<uint16_t, 256> kCrc16Table = make_crc16_table();

}  // namespace

uint16_t crc16_ibm3740(std::span<const uint8_t> data, uint16_t init) noexcept {
    uint16_t crc = init;
    for (uint8_t byte : data) {
        const uint8_t idx = static_cast<uint8_t>((crc >> 8u) ^ byte);
        crc = static_cast<uint16_t>((crc << 8u) ^ kCrc16Table[idx]);
    }
    return crc;
}

}  // namespace openplaten
