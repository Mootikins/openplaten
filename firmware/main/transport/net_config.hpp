#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>
#include <string_view>

#include "esp_err.h"

#include "openplaten/cbor_codec.hpp"

namespace openplaten::transport {

inline constexpr size_t kMaxWifiSsidLen   = 32u;
inline constexpr size_t kMaxWifiPassLen   = 64u;
inline constexpr size_t kMaxHubWssUrlLen  = 192u;
inline constexpr size_t kMaxHubCertPemLen = 2048u;
inline constexpr size_t kMaxPskLen        = 64u;

/// Fixed-capacity NUL-terminated string buffer for ESP-IDF C APIs (e.g. cert_pem, URI).
template <size_t Capacity>
struct CStringBuf {
    std::array<char, Capacity + 1u> data{};
    size_t len = 0;

    void clear() noexcept {
        data[0] = '\0';
        len     = 0;
    }

    [[nodiscard]] bool empty() const noexcept { return len == 0u; }
    [[nodiscard]] size_t size() const noexcept { return len; }
    [[nodiscard]] const char* c_str() const noexcept { return data.data(); }
    [[nodiscard]] std::string_view view() const noexcept {
        return std::string_view(data.data(), len);
    }

    bool assign(std::string_view sv) noexcept {
        if (sv.size() > Capacity) {
            return false;
        }
        if (!sv.empty()) {
            std::memcpy(data.data(), sv.data(), sv.size());
        }
        len       = sv.size();
        data[len] = '\0';
        return true;
    }
};

/// Persistent network & pairing configuration loaded from NVS (`platen_net` / `platen_auth`).
///
/// WARNING: sizeof(NetConfig) is ~2.5 KiB due to the 2 KiB pinned PEM certificate buffer.
/// Store in static/BSS or PSRAM — NEVER stack-allocate on small FreeRTOS tasks.
struct NetConfig {
    CStringBuf<kMaxWifiSsidLen> wifi_ssid{};
    CStringBuf<kMaxWifiPassLen> wifi_pass{};
    CStringBuf<kMaxHubWssUrlLen> hub_wss_url{};
    CStringBuf<kMaxHubCertPemLen> hub_cert_pem{};
    bool has_cert_sha256 = false;
    std::array<uint8_t, 32> hub_cert_sha256{};
    std::array<uint8_t, kMaxPskLen> psk{};
    size_t psk_len = 0;

    void clear_sensitive() noexcept;

    [[nodiscard]] bool has_wifi_credentials() const noexcept { return !wifi_ssid.empty(); }
    [[nodiscard]] bool has_pinned_cert_pem() const noexcept { return !hub_cert_pem.empty(); }
    [[nodiscard]] bool has_hub_wss_config() const noexcept;
    [[nodiscard]] std::span<const uint8_t> psk_span() const noexcept {
        return std::span<const uint8_t>(psk.data(), psk_len);
    }
};

/// Strictly validate that a Hub WebSocket URL uses `wss://` with a non-empty host.
/// Unconditionally rejects plaintext `ws://`, `http://`, `https://`, `#`, `@`, whitespace, or control chars.
[[nodiscard]] bool is_valid_wss_url(std::string_view url) noexcept;

/// Strictly validate that `pem` contains EXACTLY ONE PEM-encoded X.509 certificate
/// (no second `-----BEGIN`, no non-whitespace prefix/suffix, valid Base64 DER body).
[[nodiscard]] bool is_single_cert_pem(std::string_view pem) noexcept;

/// Verify that a single PEM-encoded X.509 certificate's decoded DER payload matches
/// `expected_sha256` in constant time (zero heap allocations).
[[nodiscard]] bool pem_cert_matches_sha256(std::string_view pem,
                                           const std::array<uint8_t, 32>& expected_sha256) noexcept;

/// Load Wi-Fi credentials, Hub `wss://` URL, pinned cert/fingerprint, and PSK from NVS
/// (`platen_net` / `platen_auth`), falling back to non-empty Kconfig dev defaults only when unset in NVS.
void load_net_config(NetConfig& out) noexcept;

/// Persist Wi-Fi STA credentials to NVS (`platen_net`).
/// Call ONLY during explicit Improv provisioning — NEVER on periodic runtime ticks!
[[nodiscard]] esp_err_t save_wifi_credentials(std::string_view ssid,
                                              std::string_view pass) noexcept;

/// Persist Hub `wss://` URL and pinned TLS certificate PEM (and optional SHA-256 fingerprint)
/// to NVS (`platen_net`). Rejects non-`wss://` URLs unconditionally.
[[nodiscard]] esp_err_t save_hub_wss_config(
    std::string_view wss_url,
    std::string_view cert_pem,
    const std::array<uint8_t, 32>* cert_sha256 = nullptr) noexcept;

/// Persist device pairing PSK (>= 16 bytes) to NVS (`platen_auth`).
[[nodiscard]] esp_err_t save_psk(std::span<const uint8_t> psk) noexcept;

}  // namespace openplaten::transport
