#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>
#include <string_view>

namespace openplaten {

inline constexpr size_t kSha256DigestSize = 32u;
inline constexpr size_t kSha256BlockSize  = 64u;
inline constexpr size_t kMinPskLen        = 16u;

/// Canonical domain separators matching protocol/schema.cddl 1:1
inline constexpr std::string_view kDomainHubTranscript    = "openplaten-v1-hub-transcript";
inline constexpr std::string_view kDomainDeviceTranscript = "openplaten-v1-device-transcript";
inline constexpr std::string_view kDomainHubAuth          = "openplaten-v1-hub-auth";
inline constexpr std::string_view kDomainDeviceAuth       = "openplaten-v1-device-auth";

/// Volatile zeroization to prevent dead-store elimination on sensitive key/MAC material.
void secure_zero(void* ptr, size_t len) noexcept;

/// Constant-time 32-byte equality comparison.
[[nodiscard]] bool ct_eq_32(const std::array<uint8_t, 32>& a,
                            const std::array<uint8_t, 32>& b) noexcept;

/// Constant-time check whether a 32-byte nonce/digest is all-zero.
[[nodiscard]] bool is_all_zero_32(const std::array<uint8_t, 32>& bytes) noexcept;

/// Zero-allocation, zero-exception RFC 6234 SHA-256 hasher.
class Sha256 {
public:
    Sha256() noexcept;
    ~Sha256() noexcept;

    void reset() noexcept;
    void update(std::span<const uint8_t> data) noexcept;
    void update_str(std::string_view s) noexcept;
    void update_u32_le(uint32_t v) noexcept;
    void update_u64_le(uint64_t v) noexcept;
    void finalize(std::array<uint8_t, kSha256DigestSize>& out_digest) noexcept;

private:
    void transform(const uint8_t block[kSha256BlockSize]) noexcept;

    uint32_t state_[8]{};
    uint64_t bit_len_ = 0;
    uint8_t buf_[kSha256BlockSize]{};
    size_t buf_len_ = 0;
};

/// One-shot RFC 6234 SHA-256.
[[nodiscard]] std::array<uint8_t, kSha256DigestSize> sha256(
    std::span<const uint8_t> data) noexcept;

/// Zero-allocation, zero-exception RFC 2104 HMAC-SHA256.
class HmacSha256 {
public:
    HmacSha256() noexcept = default;
    ~HmacSha256() noexcept;

    void init(std::span<const uint8_t> key) noexcept;
    void update(std::span<const uint8_t> data) noexcept;
    void update_str(std::string_view s) noexcept;
    void update_u32_le(uint32_t v) noexcept;
    void update_u64_le(uint64_t v) noexcept;
    void finalize(std::array<uint8_t, kSha256DigestSize>& out_mac) noexcept;

private:
    Sha256 inner_{};
    uint8_t o_key_pad_[kSha256BlockSize]{};
};

/// One-shot RFC 2104 HMAC-SHA256.
[[nodiscard]] std::array<uint8_t, kSha256DigestSize> hmac_sha256(
    std::span<const uint8_t> key,
    std::span<const uint8_t> msg) noexcept;

/// Canonical 2-round mutual challenge-response transcript matching protocol/schema.cddl:
///   u32_le(domain.len) || domain ||
///   u32_le(protocol_version) ||
///   u32_le(device_id.len) || device_id ||
///   u32_le(hub_id.len) || hub_id ||
///   u64_le(boot_id) ||
///   u64_le(session_id) ||
///   u32_le(device_caps) ||
///   u32_le(negotiated_caps) ||
///   device_nonce[32] ||
///   hub_nonce[32]
struct HandshakeTranscript {
    uint32_t protocol_version = 1u;
    std::string_view device_id{};
    std::string_view hub_id{};
    uint64_t boot_id = 0;
    uint64_t session_id = 0;
    uint32_t device_caps = 0;
    uint32_t negotiated_caps = 0;
    std::array<uint8_t, 32> device_nonce{};
    std::array<uint8_t, 32> hub_nonce{};
};

/// Compute 32-byte transcript HMAC-SHA256.
/// Returns false if PSK < kMinPskLen, any required string is empty, or either nonce is all-zero.
[[nodiscard]] bool compute_transcript_mac(std::span<const uint8_t> psk,
                                          std::string_view domain,
                                          const HandshakeTranscript& transcript,
                                          std::array<uint8_t, 32>& out_mac) noexcept;

/// Verify 32-byte transcript HMAC-SHA256 in constant time (zeroizes temporary MAC).
[[nodiscard]] bool verify_transcript_mac(std::span<const uint8_t> psk,
                                         std::string_view domain,
                                         const HandshakeTranscript& transcript,
                                         const std::array<uint8_t, 32>& expected_mac) noexcept;

/// Legacy single-nonce auth MAC helper matching golden.json `auth_vector`:
///   HMAC-SHA256(psk, u32_le(domain.len) || domain || nonce[32] || u32_le(peer_id.len) || peer_id)
[[nodiscard]] bool compute_auth_mac(std::span<const uint8_t> psk,
                                    std::string_view domain,
                                    const std::array<uint8_t, 32>& nonce,
                                    std::string_view peer_id,
                                    std::array<uint8_t, 32>& out_mac) noexcept;

[[nodiscard]] bool verify_auth_mac(std::span<const uint8_t> psk,
                                   std::string_view domain,
                                   const std::array<uint8_t, 32>& nonce,
                                   std::string_view peer_id,
                                   const std::array<uint8_t, 32>& expected_mac) noexcept;

}  // namespace openplaten
