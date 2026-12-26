#include "openplaten/auth.hpp"

#include <cstring>

namespace openplaten {

namespace {

inline constexpr uint32_t kSha256K[64] = {
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u,
    0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
    0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
    0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u,
    0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
    0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u,
    0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u,
    0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
    0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u,
};

[[nodiscard]] inline constexpr uint32_t rotr32(uint32_t x, uint32_t n) noexcept {
    return (x >> n) | (x << (32u - n));
}

}  // namespace

void secure_zero(void* ptr, size_t len) noexcept {
    volatile uint8_t* p = static_cast<volatile uint8_t*>(ptr);
    for (size_t i = 0; i < len; ++i) {
        p[i] = 0u;
    }
}

bool ct_eq_32(const std::array<uint8_t, 32>& a,
              const std::array<uint8_t, 32>& b) noexcept {
    uint8_t diff = 0u;
    for (size_t i = 0; i < 32u; ++i) {
        diff = static_cast<uint8_t>(diff | static_cast<uint8_t>(a[i] ^ b[i]));
    }
    return diff == 0u;
}

bool is_all_zero_32(const std::array<uint8_t, 32>& bytes) noexcept {
    uint8_t acc = 0u;
    for (uint8_t b : bytes) {
        acc = static_cast<uint8_t>(acc | b);
    }
    return acc == 0u;
}

// ============================================================================
// RFC 6234 SHA-256
// ============================================================================

Sha256::Sha256() noexcept {
    reset();
}

Sha256::~Sha256() noexcept {
    secure_zero(state_, sizeof(state_));
    secure_zero(buf_, sizeof(buf_));
    bit_len_ = 0u;
    buf_len_ = 0u;
}

void Sha256::reset() noexcept {
    state_[0] = 0x6a09e667u;
    state_[1] = 0xbb67ae85u;
    state_[2] = 0x3c6ef372u;
    state_[3] = 0xa54ff53au;
    state_[4] = 0x510e527fu;
    state_[5] = 0x9b05688cu;
    state_[6] = 0x1f83d9abu;
    state_[7] = 0x5be0cd19u;
    bit_len_  = 0u;
    buf_len_  = 0u;
}

void Sha256::transform(const uint8_t block[kSha256BlockSize]) noexcept {
    uint32_t w[64]{};
    for (size_t i = 0; i < 16u; ++i) {
        w[i] = (static_cast<uint32_t>(block[i * 4u]) << 24u) |
               (static_cast<uint32_t>(block[i * 4u + 1u]) << 16u) |
               (static_cast<uint32_t>(block[i * 4u + 2u]) << 8u) |
               static_cast<uint32_t>(block[i * 4u + 3u]);
    }
    for (size_t i = 16u; i < 64u; ++i) {
        const uint32_t s0 = rotr32(w[i - 15u], 7u) ^ rotr32(w[i - 15u], 18u) ^ (w[i - 15u] >> 3u);
        const uint32_t s1 = rotr32(w[i - 2u], 17u) ^ rotr32(w[i - 2u], 19u) ^ (w[i - 2u] >> 10u);
        w[i] = w[i - 16u] + s0 + w[i - 7u] + s1;
    }

    uint32_t a = state_[0];
    uint32_t b = state_[1];
    uint32_t c = state_[2];
    uint32_t d = state_[3];
    uint32_t e = state_[4];
    uint32_t f = state_[5];
    uint32_t g = state_[6];
    uint32_t h = state_[7];

    for (size_t i = 0; i < 64u; ++i) {
        const uint32_t S1    = rotr32(e, 6u) ^ rotr32(e, 11u) ^ rotr32(e, 25u);
        const uint32_t ch    = (e & f) ^ ((~e) & g);
        const uint32_t temp1 = h + S1 + ch + kSha256K[i] + w[i];
        const uint32_t S0    = rotr32(a, 2u) ^ rotr32(a, 13u) ^ rotr32(a, 22u);
        const uint32_t maj   = (a & b) ^ (a & c) ^ (b & c);
        const uint32_t temp2 = S0 + maj;

        h = g;
        g = f;
        f = e;
        e = d + temp1;
        d = c;
        c = b;
        b = a;
        a = temp1 + temp2;
    }

    state_[0] += a;
    state_[1] += b;
    state_[2] += c;
    state_[3] += d;
    state_[4] += e;
    state_[5] += f;
    state_[6] += g;
    state_[7] += h;

    secure_zero(w, sizeof(w));
}

void Sha256::update(std::span<const uint8_t> data) noexcept {
    size_t idx = 0;
    while (idx < data.size()) {
        const size_t space = kSha256BlockSize - buf_len_;
        const size_t take  = (data.size() - idx < space) ? (data.size() - idx) : space;
        std::memcpy(buf_ + buf_len_, data.data() + idx, take);
        buf_len_ += take;
        idx += take;
        if (buf_len_ == kSha256BlockSize) {
            transform(buf_);
            bit_len_ += 512u;
            buf_len_ = 0u;
        }
    }
}

void Sha256::update_str(std::string_view s) noexcept {
    if (!s.empty()) {
        update(std::span<const uint8_t>(reinterpret_cast<const uint8_t*>(s.data()), s.size()));
    }
}

void Sha256::update_u32_le(uint32_t v) noexcept {
    const uint8_t le[4] = {
        static_cast<uint8_t>(v & 0xFFu),
        static_cast<uint8_t>((v >> 8u) & 0xFFu),
        static_cast<uint8_t>((v >> 16u) & 0xFFu),
        static_cast<uint8_t>((v >> 24u) & 0xFFu),
    };
    update(le);
}

void Sha256::update_u64_le(uint64_t v) noexcept {
    const uint8_t le[8] = {
        static_cast<uint8_t>(v & 0xFFu),
        static_cast<uint8_t>((v >> 8u) & 0xFFu),
        static_cast<uint8_t>((v >> 16u) & 0xFFu),
        static_cast<uint8_t>((v >> 24u) & 0xFFu),
        static_cast<uint8_t>((v >> 32u) & 0xFFu),
        static_cast<uint8_t>((v >> 40u) & 0xFFu),
        static_cast<uint8_t>((v >> 48u) & 0xFFu),
        static_cast<uint8_t>((v >> 56u) & 0xFFu),
    };
    update(le);
}

void Sha256::finalize(std::array<uint8_t, kSha256DigestSize>& out_digest) noexcept {
    const uint64_t total_bits = bit_len_ + static_cast<uint64_t>(buf_len_) * 8u;

    buf_[buf_len_++] = 0x80u;
    if (buf_len_ > 56u) {
        std::memset(buf_ + buf_len_, 0, kSha256BlockSize - buf_len_);
        transform(buf_);
        buf_len_ = 0u;
    }
    std::memset(buf_ + buf_len_, 0, 56u - buf_len_);

    for (size_t i = 0; i < 8u; ++i) {
        buf_[56u + i] = static_cast<uint8_t>((total_bits >> ((7u - i) * 8u)) & 0xFFu);
    }
    transform(buf_);

    for (size_t i = 0; i < 8u; ++i) {
        out_digest[i * 4u]      = static_cast<uint8_t>((state_[i] >> 24u) & 0xFFu);
        out_digest[i * 4u + 1u] = static_cast<uint8_t>((state_[i] >> 16u) & 0xFFu);
        out_digest[i * 4u + 2u] = static_cast<uint8_t>((state_[i] >> 8u) & 0xFFu);
        out_digest[i * 4u + 3u] = static_cast<uint8_t>(state_[i] & 0xFFu);
    }
}

std::array<uint8_t, kSha256DigestSize> sha256(std::span<const uint8_t> data) noexcept {
    Sha256 h{};
    h.update(data);
    std::array<uint8_t, kSha256DigestSize> digest{};
    h.finalize(digest);
    return digest;
}

// ============================================================================
// RFC 2104 HMAC-SHA256
// ============================================================================

HmacSha256::~HmacSha256() noexcept {
    secure_zero(o_key_pad_, sizeof(o_key_pad_));
}

void HmacSha256::init(std::span<const uint8_t> key) noexcept {
    uint8_t key_block[kSha256BlockSize]{};
    if (key.size() > kSha256BlockSize) {
        const auto hashed = sha256(key);
        std::memcpy(key_block, hashed.data(), kSha256DigestSize);
    } else if (!key.empty()) {
        std::memcpy(key_block, key.data(), key.size());
    }

    uint8_t i_key_pad[kSha256BlockSize]{};
    for (size_t i = 0; i < kSha256BlockSize; ++i) {
        i_key_pad[i]  = static_cast<uint8_t>(key_block[i] ^ 0x36u);
        o_key_pad_[i] = static_cast<uint8_t>(key_block[i] ^ 0x5Cu);
    }

    inner_.reset();
    inner_.update(i_key_pad);

    secure_zero(key_block, sizeof(key_block));
    secure_zero(i_key_pad, sizeof(i_key_pad));
}

void HmacSha256::update(std::span<const uint8_t> data) noexcept {
    inner_.update(data);
}

void HmacSha256::update_str(std::string_view s) noexcept {
    inner_.update_str(s);
}

void HmacSha256::update_u32_le(uint32_t v) noexcept {
    inner_.update_u32_le(v);
}

void HmacSha256::update_u64_le(uint64_t v) noexcept {
    inner_.update_u64_le(v);
}

void HmacSha256::finalize(std::array<uint8_t, kSha256DigestSize>& out_mac) noexcept {
    std::array<uint8_t, kSha256DigestSize> inner_digest{};
    inner_.finalize(inner_digest);

    Sha256 outer{};
    outer.update(o_key_pad_);
    outer.update(inner_digest);
    outer.finalize(out_mac);

    secure_zero(inner_digest.data(), inner_digest.size());
}

std::array<uint8_t, kSha256DigestSize> hmac_sha256(std::span<const uint8_t> key,
                                                   std::span<const uint8_t> msg) noexcept {
    HmacSha256 mac{};
    mac.init(key);
    mac.update(msg);
    std::array<uint8_t, kSha256DigestSize> out{};
    mac.finalize(out);
    return out;
}

// ============================================================================
// Handshake Transcript MAC & Auth MAC Helpers
// ============================================================================

bool compute_transcript_mac(std::span<const uint8_t> psk,
                            std::string_view domain,
                            const HandshakeTranscript& t,
                            std::array<uint8_t, 32>& out_mac) noexcept {
    if (psk.size() < kMinPskLen || domain.empty() || t.device_id.empty() || t.hub_id.empty()) {
        return false;
    }
    if (is_all_zero_32(t.device_nonce) || is_all_zero_32(t.hub_nonce)) {
        return false;
    }

    HmacSha256 hmac{};
    hmac.init(psk);
    hmac.update_u32_le(static_cast<uint32_t>(domain.size()));
    hmac.update_str(domain);
    hmac.update_u32_le(t.protocol_version);
    hmac.update_u32_le(static_cast<uint32_t>(t.device_id.size()));
    hmac.update_str(t.device_id);
    hmac.update_u32_le(static_cast<uint32_t>(t.hub_id.size()));
    hmac.update_str(t.hub_id);
    hmac.update_u64_le(t.boot_id);
    hmac.update_u64_le(t.session_id);
    hmac.update_u32_le(t.device_caps);
    hmac.update_u32_le(t.negotiated_caps);
    hmac.update(t.device_nonce);
    hmac.update(t.hub_nonce);
    hmac.finalize(out_mac);
    return true;
}

bool verify_transcript_mac(std::span<const uint8_t> psk,
                           std::string_view domain,
                           const HandshakeTranscript& transcript,
                           const std::array<uint8_t, 32>& expected_mac) noexcept {
    std::array<uint8_t, 32> computed{};
    if (!compute_transcript_mac(psk, domain, transcript, computed)) {
        return false;
    }
    const bool ok = ct_eq_32(computed, expected_mac);
    secure_zero(computed.data(), computed.size());
    return ok;
}

bool compute_auth_mac(std::span<const uint8_t> psk,
                      std::string_view domain,
                      const std::array<uint8_t, 32>& nonce,
                      std::string_view peer_id,
                      std::array<uint8_t, 32>& out_mac) noexcept {
    if (psk.size() < kMinPskLen || domain.empty() || peer_id.empty()) {
        return false;
    }

    HmacSha256 hmac{};
    hmac.init(psk);
    hmac.update_u32_le(static_cast<uint32_t>(domain.size()));
    hmac.update_str(domain);
    hmac.update(nonce);
    hmac.update_u32_le(static_cast<uint32_t>(peer_id.size()));
    hmac.update_str(peer_id);
    hmac.finalize(out_mac);
    return true;
}

bool verify_auth_mac(std::span<const uint8_t> psk,
                     std::string_view domain,
                     const std::array<uint8_t, 32>& nonce,
                     std::string_view peer_id,
                     const std::array<uint8_t, 32>& expected_mac) noexcept {
    std::array<uint8_t, 32> computed{};
    if (!compute_auth_mac(psk, domain, nonce, peer_id, computed)) {
        return false;
    }
    const bool ok = ct_eq_32(computed, expected_mac);
    secure_zero(computed.data(), computed.size());
    return ok;
}

}  // namespace openplaten
