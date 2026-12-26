#include "transport/net_config.hpp"

#include <cstdlib>
#include <cstring>

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "nvs.h"
#include "sdkconfig.h"

#include "openplaten/auth.hpp"

namespace openplaten::transport {

namespace {

constexpr const char* kTag       = "openplaten_netcfg";
constexpr const char* kNsNet     = "platen_net";
constexpr const char* kNsAuth    = "platen_auth";
constexpr const char* kKeySsid   = "wifi_ssid";
constexpr const char* kKeyPass   = "wifi_pass";
constexpr const char* kKeyHubUrl = "hub_url";
constexpr const char* kKeyCert   = "cert_pem";
constexpr const char* kKeyCertFp = "cert_fp";
constexpr const char* kKeyPsk    = "psk";

template <size_t Capacity>
bool read_nvs_str(nvs_handle_t handle, const char* key, CStringBuf<Capacity>& out) noexcept {
    size_t required = 0;
    if (nvs_get_str(handle, key, nullptr, &required) != ESP_OK ||
        required == 0u || required > Capacity + 1u) {
        return false;
    }
    if (nvs_get_str(handle, key, out.data.data(), &required) != ESP_OK) {
        out.clear();
        return false;
    }
    out.len           = (required > 0u) ? (required - 1u) : 0u;
    out.data[out.len] = '\0';
    return out.len > 0u;
}

/// Normalize literal `\n` escape sequences from single-line Kconfig PEM strings into actual newlines.
template <size_t Capacity>
bool assign_unescaped_pem(std::string_view raw, CStringBuf<Capacity>& out) noexcept {
    out.clear();
    size_t dst = 0;
    for (size_t i = 0; i < raw.size(); ++i) {
        char c = raw[i];
        if (c == '\\' && (i + 1u) < raw.size() && raw[i + 1u] == 'n') {
            c = '\n';
            ++i;
        }
        if (dst >= Capacity) {
            out.clear();
            return false;
        }
        out.data[dst++] = c;
    }
    out.len       = dst;
    out.data[dst] = '\0';
    return dst > 0u;
}

[[nodiscard]] int b64_val(char c) noexcept {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return 26 + (c - 'a');
    if (c >= '0' && c <= '9') return 52 + (c - '0');
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

[[nodiscard]] bool is_ascii_ws(char c) noexcept {
    return c == ' ' || c == '\t' || c == '\r' || c == '\n';
}

[[nodiscard]] bool has_nul_byte(std::string_view sv) noexcept {
    for (char c : sv) {
        if (c == '\0') {
            return true;
        }
    }
    return false;
}

/// Parse & hash a strictly single-certificate PEM block.
/// Rejects any non-whitespace prefix/suffix, any second `-----BEGIN` marker,
/// or malformed Base64 body so multi-cert trust-store smuggling is impossible.
[[nodiscard]] bool parse_and_hash_single_cert_pem(std::string_view pem,
                                                  std::array<uint8_t, 32>* out_sha256) noexcept {
    constexpr std::string_view kBegin       = "-----BEGIN CERTIFICATE-----";
    constexpr std::string_view kEnd         = "-----END CERTIFICATE-----";
    constexpr std::string_view kAnyBegin    = "-----BEGIN";

    const size_t begin_pos = pem.find(kBegin);
    if (begin_pos == std::string_view::npos) {
        return false;
    }
    // Only ASCII whitespace allowed before BEGIN marker.
    for (size_t i = 0; i < begin_pos; ++i) {
        if (!is_ascii_ws(pem[i])) {
            return false;
        }
    }

    const size_t body_start = begin_pos + kBegin.size();
    const size_t end_pos    = pem.find(kEnd, body_start);
    if (end_pos == std::string_view::npos || end_pos <= body_start) {
        return false;
    }

    // Reject any second PEM block anywhere after the first BEGIN marker.
    if (pem.find(kAnyBegin, body_start) != std::string_view::npos) {
        return false;
    }

    // Only ASCII whitespace allowed after END marker.
    for (size_t i = end_pos + kEnd.size(); i < pem.size(); ++i) {
        if (!is_ascii_ws(pem[i])) {
            return false;
        }
    }

    const std::string_view body = pem.substr(body_start, end_pos - body_start);
    openplaten::Sha256 hasher{};
    uint32_t accum = 0;
    int bits       = 0;
    size_t decoded = 0;
    int pad_count  = 0;

    for (char c : body) {
        if (is_ascii_ws(c)) {
            continue;
        }
        if (c == '=') {
            if (++pad_count > 2) {
                return false;
            }
            continue;
        }
        if (pad_count > 0) {
            return false;
        }
        const int v = b64_val(c);
        if (v < 0) {
            return false;
        }
        accum = (accum << 6u) | static_cast<uint32_t>(v);
        bits += 6;
        if (bits >= 8) {
            bits -= 8;
            const uint8_t byte = static_cast<uint8_t>((accum >> bits) & 0xFFu);
            if (out_sha256 != nullptr) {
                hasher.update(std::span<const uint8_t>(&byte, 1u));
            }
            ++decoded;
        }
    }

    if (decoded < 64u) {
        return false;
    }
    if (out_sha256 != nullptr) {
        hasher.finalize(*out_sha256);
    }
    return true;
}

}  // namespace

void NetConfig::clear_sensitive() noexcept {
    openplaten::secure_zero(wifi_pass.data.data(), wifi_pass.data.size());
    wifi_pass.len = 0;
    openplaten::secure_zero(psk.data(), psk.size());
    psk_len = 0;
}

bool NetConfig::has_hub_wss_config() const noexcept {
    if (!is_valid_wss_url(hub_wss_url.view())) {
        return false;
    }
    if (hub_cert_pem.empty() || !is_single_cert_pem(hub_cert_pem.view())) {
        return false;  // Mandatory single pinned TLS cert PEM — never allow unverified or multi-cert TLS
    }
    if (has_cert_sha256 && !pem_cert_matches_sha256(hub_cert_pem.view(), hub_cert_sha256)) {
        return false;
    }
    return true;
}

bool is_valid_wss_url(std::string_view url) noexcept {
    constexpr std::string_view kPrefix = "wss://";
    if (url.size() <= kPrefix.size() || url.size() > kMaxHubWssUrlLen) {
        return false;
    }
    if (url.substr(0u, kPrefix.size()) != kPrefix) {
        return false;  // Unconditionally reject ws://, http://, https://, etc.
    }

    const std::string_view rest = url.substr(kPrefix.size());
    if (rest.empty() || rest[0] == '/' || rest[0] == ':' || rest[0] == '?' ||
        rest[0] == '#' || rest[0] == '@') {
        return false;
    }
    for (char c : url) {
        const uint8_t u = static_cast<uint8_t>(c);
        if (u <= 0x20u || u >= 0x7Fu || c == '#' || c == '@') {
            return false;
        }
    }
    return true;
}

bool is_single_cert_pem(std::string_view pem) noexcept {
    return parse_and_hash_single_cert_pem(pem, nullptr);
}

bool pem_cert_matches_sha256(std::string_view pem,
                             const std::array<uint8_t, 32>& expected_sha256) noexcept {
    std::array<uint8_t, 32> actual{};
    if (!parse_and_hash_single_cert_pem(pem, &actual)) {
        return false;
    }
    return openplaten::ct_eq_32(actual, expected_sha256);
}

void load_net_config(NetConfig& out) noexcept {
    out.clear_sensitive();
    out.wifi_ssid.clear();
    out.hub_wss_url.clear();
    out.hub_cert_pem.clear();
    out.has_cert_sha256 = false;
    out.hub_cert_sha256.fill(0u);

    // 1. Load network & pinned Hub TLS config from NVS ("platen_net")
    bool nvs_has_wifi = false;
    nvs_handle_t net_h = 0;
    if (nvs_open(kNsNet, NVS_READONLY, &net_h) == ESP_OK) {
        if (read_nvs_str(net_h, kKeySsid, out.wifi_ssid)) {
            nvs_has_wifi = true;
            (void)read_nvs_str(net_h, kKeyPass, out.wifi_pass);
        }

        CStringBuf<kMaxHubWssUrlLen> url_tmp{};
        if (read_nvs_str(net_h, kKeyHubUrl, url_tmp)) {
            if (is_valid_wss_url(url_tmp.view())) {
                (void)out.hub_wss_url.assign(url_tmp.view());
            } else {
                ESP_LOGE(kTag, "Ignoring non-wss:// Hub URL stored in NVS");
            }
        }

        (void)read_nvs_str(net_h, kKeyCert, out.hub_cert_pem);
        if (!out.hub_cert_pem.empty() && !is_single_cert_pem(out.hub_cert_pem.view())) {
            ESP_LOGE(kTag, "Rejecting malformed or multi-cert PEM stored in NVS");
            out.hub_cert_pem.clear();
        }

        size_t fp_len = out.hub_cert_sha256.size();
        if (nvs_get_blob(net_h, kKeyCertFp, out.hub_cert_sha256.data(), &fp_len) == ESP_OK &&
            fp_len == out.hub_cert_sha256.size() &&
            !openplaten::is_all_zero_32(out.hub_cert_sha256)) {
            out.has_cert_sha256 = true;
        } else {
            out.hub_cert_sha256.fill(0u);
        }

        nvs_close(net_h);
    }

    // 2. Load device pairing PSK from NVS ("platen_auth")
    nvs_handle_t auth_h = 0;
    if (nvs_open(kNsAuth, NVS_READONLY, &auth_h) == ESP_OK) {
        size_t len = out.psk.size();
        if (nvs_get_blob(auth_h, kKeyPsk, out.psk.data(), &len) == ESP_OK &&
            len >= openplaten::kMinPskLen && len <= out.psk.size()) {
            out.psk_len = len;
            ESP_LOGI(kTag, "Loaded %u-byte device PSK from NVS", static_cast<unsigned>(out.psk_len));
        } else {
            openplaten::secure_zero(out.psk.data(), out.psk.size());
            out.psk_len = 0;
        }
        nvs_close(auth_h);
    }

    // 3. Optional Kconfig dev defaults (all empty/disabled by default in production builds!)
    (void)nvs_has_wifi;
#ifdef CONFIG_OPENPLATEN_DEV_WIFI_SSID
    if (!nvs_has_wifi) {
        constexpr std::string_view kDevSsid{CONFIG_OPENPLATEN_DEV_WIFI_SSID};
#ifdef CONFIG_OPENPLATEN_DEV_WIFI_PASS
        constexpr std::string_view kDevPass{CONFIG_OPENPLATEN_DEV_WIFI_PASS};
#else
        constexpr std::string_view kDevPass{};
#endif
        if (!kDevSsid.empty() && out.wifi_ssid.assign(kDevSsid)) {
            (void)out.wifi_pass.assign(kDevPass);
            ESP_LOGW(kTag, "Using Kconfig OPENPLATEN_DEV_WIFI_SSID fallback (dev builds only)");
        }
    }
#endif

#ifdef CONFIG_OPENPLATEN_DEV_HUB_WSS_URL
    if (out.hub_wss_url.empty()) {
        constexpr std::string_view kDevUrl{CONFIG_OPENPLATEN_DEV_HUB_WSS_URL};
        if (!kDevUrl.empty()) {
            if (is_valid_wss_url(kDevUrl) && out.hub_wss_url.assign(kDevUrl)) {
                ESP_LOGW(kTag, "Using Kconfig OPENPLATEN_DEV_HUB_WSS_URL fallback (dev builds only)");
            } else {
                ESP_LOGE(kTag, "Rejecting invalid/non-wss:// CONFIG_OPENPLATEN_DEV_HUB_WSS_URL");
            }
        }
    }
#endif

#ifdef CONFIG_OPENPLATEN_DEV_HUB_CERT_PEM
    if (out.hub_cert_pem.empty()) {
        constexpr std::string_view kDevCert{CONFIG_OPENPLATEN_DEV_HUB_CERT_PEM};
        if (!kDevCert.empty()) {
            if (assign_unescaped_pem(kDevCert, out.hub_cert_pem) &&
                is_single_cert_pem(out.hub_cert_pem.view())) {
                ESP_LOGW(kTag, "Using Kconfig OPENPLATEN_DEV_HUB_CERT_PEM fallback (dev builds only)");
            } else {
                out.hub_cert_pem.clear();
                ESP_LOGE(kTag, "Rejecting invalid/multi-cert/oversized CONFIG_OPENPLATEN_DEV_HUB_CERT_PEM");
            }
        }
    }
#endif

#if CONFIG_OPENPLATEN_DEV_BENCH_PSK_ENABLE
    if (out.psk_len == 0u) {
        constexpr std::string_view kBenchPsk{CONFIG_OPENPLATEN_DEV_BENCH_PSK};
        if (kBenchPsk.size() >= openplaten::kMinPskLen && kBenchPsk.size() <= out.psk.size()) {
            std::memcpy(out.psk.data(), kBenchPsk.data(), kBenchPsk.size());
            out.psk_len = kBenchPsk.size();
            ESP_LOGW(kTag, "Using Kconfig OPENPLATEN_DEV_BENCH_PSK fallback (dev builds only)");
        }
    }
#endif

    ESP_LOGI(kTag, "NetConfig loaded: wifi=%s, wss=%s, pinned_cert=%s, cert_fp=%s, psk=%u B",
             out.has_wifi_credentials() ? "configured" : "unset",
             out.hub_wss_url.empty() ? "unset" : out.hub_wss_url.c_str(),
             out.has_pinned_cert_pem() ? "yes" : "no",
             out.has_cert_sha256 ? "yes" : "no",
             static_cast<unsigned>(out.psk_len));
}

esp_err_t save_wifi_credentials(std::string_view ssid, std::string_view pass) noexcept {
    if (ssid.empty() || ssid.size() > kMaxWifiSsidLen || pass.size() > kMaxWifiPassLen ||
        has_nul_byte(ssid) || has_nul_byte(pass)) {
        return ESP_ERR_INVALID_ARG;
    }

    CStringBuf<kMaxWifiSsidLen> ssid_buf{};
    CStringBuf<kMaxWifiPassLen> pass_buf{};
    if (!ssid_buf.assign(ssid) || !pass_buf.assign(pass)) {
        openplaten::secure_zero(pass_buf.data.data(), pass_buf.data.size());
        return ESP_ERR_INVALID_ARG;
    }

    nvs_handle_t handle = 0;
    esp_err_t err       = nvs_open(kNsNet, NVS_READWRITE, &handle);
    if (err != ESP_OK) {
        openplaten::secure_zero(pass_buf.data.data(), pass_buf.data.size());
        return err;
    }

    err = nvs_set_str(handle, kKeySsid, ssid_buf.c_str());
    if (err == ESP_OK) {
        err = nvs_set_str(handle, kKeyPass, pass_buf.c_str());
    }
    if (err == ESP_OK) {
        err = nvs_commit(handle);
    }

    nvs_close(handle);
    openplaten::secure_zero(pass_buf.data.data(), pass_buf.data.size());
    return err;
}

esp_err_t save_hub_wss_config(std::string_view wss_url,
                              std::string_view cert_pem,
                              const std::array<uint8_t, 32>* cert_sha256) noexcept {
    if (!is_valid_wss_url(wss_url) || cert_pem.empty() || cert_pem.size() > kMaxHubCertPemLen ||
        !is_single_cert_pem(cert_pem)) {
        return ESP_ERR_INVALID_ARG;
    }
    if (cert_sha256 != nullptr && !pem_cert_matches_sha256(cert_pem, *cert_sha256)) {
        return ESP_ERR_INVALID_ARG;
    }

    CStringBuf<kMaxHubWssUrlLen> url_buf{};
    if (!url_buf.assign(wss_url)) {
        return ESP_ERR_INVALID_ARG;
    }
    // Cold provisioning path only (never hot path): PSRAM copy for NUL-terminated NVS string.
    char* pem_cstr = static_cast<char*>(
        heap_caps_malloc(cert_pem.size() + 1u, MALLOC_CAP_SPIRAM | MALLOC_CAP_8BIT));
    if (pem_cstr == nullptr) {
        return ESP_ERR_NO_MEM;
    }
    std::memcpy(pem_cstr, cert_pem.data(), cert_pem.size());
    pem_cstr[cert_pem.size()] = '\0';

    nvs_handle_t handle = 0;
    esp_err_t err       = nvs_open(kNsNet, NVS_READWRITE, &handle);
    if (err == ESP_OK) {
        err = nvs_set_str(handle, kKeyHubUrl, url_buf.c_str());
        if (err == ESP_OK) {
            err = nvs_set_str(handle, kKeyCert, pem_cstr);
        }
        if (err == ESP_OK) {
            if (cert_sha256 != nullptr) {
                err = nvs_set_blob(handle, kKeyCertFp, cert_sha256->data(), cert_sha256->size());
            } else {
                const esp_err_t erase_err = nvs_erase_key(handle, kKeyCertFp);
                if (erase_err != ESP_OK && erase_err != ESP_ERR_NVS_NOT_FOUND) {
                    err = erase_err;
                }
            }
        }
        if (err == ESP_OK) {
            err = nvs_commit(handle);
        }
        nvs_close(handle);
    }

    free(pem_cstr);
    return err;
}

esp_err_t save_psk(std::span<const uint8_t> psk) noexcept {
    if (psk.size() < openplaten::kMinPskLen || psk.size() > kMaxPskLen) {
        return ESP_ERR_INVALID_ARG;
    }
    nvs_handle_t handle = 0;
    esp_err_t err       = nvs_open(kNsAuth, NVS_READWRITE, &handle);
    if (err != ESP_OK) {
        return err;
    }
    err = nvs_set_blob(handle, kKeyPsk, psk.data(), psk.size());
    if (err == ESP_OK) {
        err = nvs_commit(handle);
    }
    nvs_close(handle);
    return err;
}

}  // namespace openplaten::transport
