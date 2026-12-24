#include <array>
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <new>
#include <span>

#include "driver/gpio.h"
#include "driver/i2c_master.h"
#include "driver/usb_serial_jtag.h"
#include "esp_err.h"
#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_mac.h"
#include "esp_ota_ops.h"
#include "esp_random.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "esp_wifi.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"
#include "nvs.h"
#include "nvs_flash.h"
#include "sdkconfig.h"
#include "soc/rtc_cntl_reg.h"
#include "soc/soc.h"

#include "board_profile.hpp"
#include "cyd/asset_cache.hpp"
#include "cyd/auth.hpp"
#include "cyd/cbor_codec.hpp"
#include "cyd/cobs.hpp"
#include "cyd/scene_store.hpp"
#include "cyd/state_machines.hpp"
#include "hal/display_rgb.hpp"
#include "hal/io_expander.hpp"
#include "hal/power_telemetry.hpp"
#include "hal/touch_gt911.hpp"
#include "ui/lvgl_scene.hpp"

// Compile-time Phase 0B stress test toggle (set -DCYD_PHASE0B_STRESS_ENABLE=1 for 8h soak)
#ifndef CYD_PHASE0B_STRESS_ENABLE
#define CYD_PHASE0B_STRESS_ENABLE 0
#endif

// Compile-time Phase 0A bench bring-up toggles (MUST remain 0 in production builds!)
//   CYD_PHASE0A_BENCH_RESPONDER        : permits unauthenticated USB Hello->HelloAck(true) on bench
//   CYD_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM: permits OTA rollback cancel on local display+touch self-test
#ifndef CYD_PHASE0A_BENCH_RESPONDER
#define CYD_PHASE0A_BENCH_RESPONDER 0
#endif

#ifndef CYD_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM
#define CYD_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM 0
#endif

namespace {

constexpr const char* kTag       = "cyd_main";
constexpr const char* kFwVersion = "0.1.0-phase1b";

constexpr uint32_t kDeviceCapabilities    = 0x07u;  // USB + RGB + Touch
constexpr uint64_t kHelloRetryIntervalMs  = 2000u;
constexpr uint64_t kLivenessSuspectMs     = 10'000u;
constexpr uint64_t kLivenessDisconnectMs  = 20'000u;
constexpr uint32_t kRxControlGrantThresh  = 8u;
constexpr uint32_t kRxBulkGrantThresh     = 4u;
constexpr size_t   kPsramAssetPoolBytes   = 1024u * 1024u;  // 1 MiB ephemeral PSRAM asset cache

namespace board = cyd::board::active;

// Static global instances (zero heap allocation on hot paths)
cyd::hal::IoExpander g_io_expander{};
cyd::hal::DisplayRgb g_display{};
cyd::hal::TouchGt911 g_touch{};
cyd::hal::PowerStateOnlySource g_power_source{};
cyd::DevicePowerDisplayController g_power_ctrl{};
cyd::SerialModeMux g_serial_mux{};
cyd::CreditWindow g_credits{16u, 8u};
cyd::ui::LvglSceneUi g_ui{};

// Mutex protecting short reads/writes on g_scene_rx between Core 0 (USB) and Core 1 (LVGL).
StaticSemaphore_t g_scene_mutex_buf{};
SemaphoreHandle_t g_scene_mutex = nullptr;

// PSRAM-allocated arenas initialized via heap_caps_aligned_alloc + placement new in app_main().
cyd::WireSceneDocument* g_scene_slot_a     = nullptr;
cyd::WireSceneDocument* g_scene_slot_b     = nullptr;
uint8_t* g_scene_staging_buf               = nullptr;
cyd::SceneChunk* g_scene_chunk_rx          = nullptr;
cyd::WidgetPatch* g_widget_patch_rx        = nullptr;
uint8_t* g_psram_asset_pool                = nullptr;
cyd::AssetPutChunk* g_asset_chunk_rx       = nullptr;

cyd::TransactionalSceneReceiver* g_scene_rx = nullptr;
cyd::RefCountedAssetCache* g_asset_cache    = nullptr;
cyd::AssetReceiver* g_asset_rx              = nullptr;

alignas(cyd::TransactionalSceneReceiver) uint8_t g_scene_rx_storage[sizeof(cyd::TransactionalSceneReceiver)]{};
alignas(cyd::RefCountedAssetCache) uint8_t g_asset_cache_storage[sizeof(cyd::RefCountedAssetCache)]{};
alignas(cyd::AssetReceiver) uint8_t g_asset_rx_storage[sizeof(cyd::AssetReceiver)]{};

std::atomic<bool> g_hub_hello_verified{false};
std::atomic<bool> g_scene_applied_once{false};
std::atomic<bool> g_ota_marked_valid{false};
std::atomic<bool> g_ioexp_ready{false};

uint64_t g_boot_id = 0;
cyd::FixedString<cyd::kMaxDeviceIdLen> g_device_id{};

// Pre-shared pairing key loaded from NVS ("cyd_auth"/"psk")
std::array<uint8_t, 64> g_psk_buf{};
size_t g_psk_len = 0;

template <typename T>
T* alloc_psram_object() noexcept {
    constexpr size_t kAlign = alignof(T) < 4u ? 4u : alignof(T);
    void* mem = heap_caps_aligned_alloc(kAlign, sizeof(T), MALLOC_CAP_SPIRAM);
    if (mem == nullptr) {
        return nullptr;
    }
    return ::new (mem) T{};
}

bool init_psram_arenas() noexcept {
    g_scene_mutex = xSemaphoreCreateMutexStatic(&g_scene_mutex_buf);
    if (g_scene_mutex == nullptr) {
        return false;
    }

    g_scene_slot_a      = alloc_psram_object<cyd::WireSceneDocument>();
    g_scene_slot_b      = alloc_psram_object<cyd::WireSceneDocument>();
    g_scene_chunk_rx    = alloc_psram_object<cyd::SceneChunk>();
    g_widget_patch_rx   = alloc_psram_object<cyd::WidgetPatch>();
    g_asset_chunk_rx    = alloc_psram_object<cyd::AssetPutChunk>();
    g_scene_staging_buf = static_cast<uint8_t*>(
        heap_caps_aligned_alloc(4u, cyd::kMaxSceneBytes, MALLOC_CAP_SPIRAM));
    g_psram_asset_pool  = static_cast<uint8_t*>(
        heap_caps_aligned_alloc(4u, kPsramAssetPoolBytes, MALLOC_CAP_SPIRAM));

    if (g_scene_slot_a == nullptr || g_scene_slot_b == nullptr ||
        g_scene_chunk_rx == nullptr || g_widget_patch_rx == nullptr ||
        g_asset_chunk_rx == nullptr || g_scene_staging_buf == nullptr ||
        g_psram_asset_pool == nullptr) {
        ESP_LOGE(kTag, "FATAL: PSRAM arena allocation failed!");
        return false;
    }

    g_scene_rx = ::new (g_scene_rx_storage) cyd::TransactionalSceneReceiver(
        *g_scene_slot_a, *g_scene_slot_b,
        std::span<uint8_t>(g_scene_staging_buf, cyd::kMaxSceneBytes));
    g_asset_cache = ::new (g_asset_cache_storage) cyd::RefCountedAssetCache(
        std::span<uint8_t>(g_psram_asset_pool, kPsramAssetPoolBytes));
    g_asset_rx = ::new (g_asset_rx_storage) cyd::AssetReceiver(*g_asset_cache);

    ESP_LOGI(kTag, "PSRAM arenas initialized (2x WireSceneDocument=%u B, staging=%u B, assets=%u B)",
             static_cast<unsigned>(2u * sizeof(cyd::WireSceneDocument)),
             static_cast<unsigned>(cyd::kMaxSceneBytes),
             static_cast<unsigned>(kPsramAssetPoolBytes));
    return true;
}

uint64_t monotonic_ms() noexcept {
    return static_cast<uint64_t>(esp_timer_get_time() / 1000LL);
}

void init_device_identity() noexcept {
    uint8_t mac[6]{};
    esp_read_mac(mac, ESP_MAC_WIFI_STA);

    char id_buf[32]{};
    std::snprintf(id_buf, sizeof(id_buf), "cyd-%02x%02x%02x%02x%02x%02x",
                  mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    (void)g_device_id.assign(id_buf);

    g_boot_id = (static_cast<uint64_t>(esp_random()) << 32u) |
                static_cast<uint64_t>(esp_random());
}

void load_psk_from_nvs() noexcept {
    nvs_handle_t handle = 0;
    if (nvs_open("cyd_auth", NVS_READONLY, &handle) == ESP_OK) {
        size_t len = g_psk_buf.size();
        if (nvs_get_blob(handle, "psk", g_psk_buf.data(), &len) == ESP_OK &&
            len >= cyd::kMinPskLen && len <= g_psk_buf.size()) {
            g_psk_len = len;
            ESP_LOGI(kTag, "Loaded %u-byte device PSK from NVS", static_cast<unsigned>(g_psk_len));
        } else {
            cyd::secure_zero(g_psk_buf.data(), g_psk_buf.size());
            g_psk_len = 0;
        }
        nvs_close(handle);
    }

#if CONFIG_CYD_DEV_BENCH_PSK_ENABLE
    if (g_psk_len == 0u) {
        constexpr std::string_view kBenchPsk{CONFIG_CYD_DEV_BENCH_PSK};
        if (kBenchPsk.size() >= cyd::kMinPskLen && kBenchPsk.size() <= g_psk_buf.size()) {
            std::memcpy(g_psk_buf.data(), kBenchPsk.data(), kBenchPsk.size());
            g_psk_len = kBenchPsk.size();
            ESP_LOGW(kTag, "Using Kconfig CYD_DEV_BENCH_PSK fallback (Phase 1B dev builds only)");
        }
    }
#endif
}

void generate_nonzero_nonce(std::array<uint8_t, 32>& out) noexcept {
    do {
        esp_fill_random(out.data(), out.size());
    } while (cyd::is_all_zero_32(out));
}

void log_heap_report(const char* stage) noexcept {
    const size_t free_internal = heap_caps_get_free_size(MALLOC_CAP_INTERNAL);
    const size_t min_internal  = heap_caps_get_minimum_free_size(MALLOC_CAP_INTERNAL);
    const size_t largest_dma   = heap_caps_get_largest_free_block(MALLOC_CAP_DMA | MALLOC_CAP_INTERNAL);
    const size_t free_psram    = heap_caps_get_free_size(MALLOC_CAP_SPIRAM);
    const size_t min_psram     = heap_caps_get_minimum_free_size(MALLOC_CAP_SPIRAM);

    ESP_LOGI(kTag,
             "[HEAP %s] internal_free=%u B (min=%u B), largest_dma=%u B, "
             "psram_free=%u B (min=%u B), rgb_frames=%lu, rgb_underruns=%lu",
             stage,
             static_cast<unsigned>(free_internal),
             static_cast<unsigned>(min_internal),
             static_cast<unsigned>(largest_dma),
             static_cast<unsigned>(free_psram),
             static_cast<unsigned>(min_psram),
             static_cast<unsigned long>(g_display.frame_count()),
             static_cast<unsigned long>(g_display.underrun_count()));
}

/// Safe whitelisted I2C probe for Phase 0A verification.
/// NOTE: IDF `i2c_master_probe()` issues a 0-byte write-address transaction
/// (START + addr+W + STOP), which would act as a command write on CH422G!
/// Therefore we strictly skip the entire CH422G 0x20..0x3F address range
/// (including MAX17048 @ 0x36) and only probe whitelisted non-conflicting addresses.
void run_phase0a_i2c_probe(i2c_master_bus_handle_t bus) noexcept {
    ESP_LOGI(kTag, "=== Phase 0A Whitelisted I2C Probe (SDA=GPIO%d, SCL=GPIO%d) ===",
             board::kPinI2cSda, board::kPinI2cScl);
    ESP_LOGW(kTag,
             "Skipping 0x20..0x3F (CH422G address range; 0-byte probe would write CH422G)");

    static constexpr uint8_t kWhitelist[] = {
        0x0Bu, 0x14u,
        0x40u, 0x41u, 0x42u, 0x43u, 0x44u, 0x45u, 0x46u, 0x47u,
        0x48u, 0x49u, 0x4Au, 0x4Bu, 0x4Cu, 0x4Du, 0x4Eu, 0x4Fu,
        0x51u, 0x55u, 0x5Du,
    };

    for (uint8_t addr : kWhitelist) {
        if (!cyd::Ch422gShadow::is_safe_probe_addr(addr)) {
            continue;
        }
        const esp_err_t err = i2c_master_probe(bus, addr, board::kI2cTimeoutMs);
        if (err == ESP_OK) {
            const char* hint = "unknown";
            if (addr == board::kAddrPcf85063Rtc)  hint = "PCF85063 RTC";
            if (addr == board::kAddrGt911Primary) hint = "GT911 Touch (0x5D)";
            if (addr == board::kAddrGt911Alt)     hint = "GT911 Touch (0x14)";
            if (addr == board::kAddrLc709203f)    hint = "LC709203F Fuel Gauge";
            if (addr == board::kAddrBq27441)      hint = "BQ27441 Fuel Gauge";
            ESP_LOGI(kTag, "  I2C ACK at 0x%02X (%s)", addr, hint);
        }
    }
}

/// Read GT911 Product ID (0x8140..0x8143), FW version (0x8144..0x8145), and resolution (0x8146..0x8149).
bool probe_gt911_info(i2c_master_bus_handle_t bus, uint8_t addr7) noexcept {
    i2c_device_config_t dev_cfg{};
    dev_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
    dev_cfg.device_address  = addr7;
    dev_cfg.scl_speed_hz    = board::kI2cClockHz;

    i2c_master_dev_handle_t dev = nullptr;
    if (i2c_master_bus_add_device(bus, &dev_cfg, &dev) != ESP_OK) {
        return false;
    }

    const uint8_t reg_addr[2] = {0x81u, 0x40u};
    uint8_t info[11]{};
    const esp_err_t err = i2c_master_transmit_receive(
        dev, reg_addr, sizeof(reg_addr), info, sizeof(info), board::kI2cTimeoutMs);

    i2c_master_bus_rm_device(dev);

    if (err != ESP_OK) {
        ESP_LOGW(kTag, "GT911 @ 0x%02X register read failed: %s", addr7, esp_err_to_name(err));
        return false;
    }

    const uint16_t fw_ver = static_cast<uint16_t>(info[4] | (static_cast<uint16_t>(info[5]) << 8u));
    const uint16_t x_res  = static_cast<uint16_t>(info[6] | (static_cast<uint16_t>(info[7]) << 8u));
    const uint16_t y_res  = static_cast<uint16_t>(info[8] | (static_cast<uint16_t>(info[9]) << 8u));
    const uint8_t vendor  = info[10];

    ESP_LOGI(kTag,
             "GT911 @ 0x%02X OK: ProductID=\"%c%c%c%c\" FW=0x%04X Res=%ux%u Vendor=0x%02X",
             addr7,
             info[0] ? static_cast<char>(info[0]) : '?',
             info[1] ? static_cast<char>(info[1]) : '?',
             info[2] ? static_cast<char>(info[2]) : '?',
             info[3] ? static_cast<char>(info[3]) : '?',
             static_cast<unsigned>(fw_ver),
             static_cast<unsigned>(x_res),
             static_cast<unsigned>(y_res),
             static_cast<unsigned>(vendor));
    return true;
}

/// Configure Wi-Fi storage to RAM ONLY so the Wi-Fi driver never writes NVS silently
/// during RGB display refresh (ARCHITECTURE.md Section 3.3).
void configure_wifi_ram_storage() noexcept {
    wifi_init_config_t cfg = WIFI_INIT_CONFIG_DEFAULT();
    esp_err_t err = esp_wifi_init(&cfg);
    if (err == ESP_OK) {
        err = esp_wifi_set_storage(WIFI_STORAGE_RAM);
        if (err != ESP_OK) {
            ESP_LOGE(kTag, "esp_wifi_set_storage(WIFI_STORAGE_RAM) failed: %s",
                     esp_err_to_name(err));
        } else {
            ESP_LOGI(kTag, "Wi-Fi initialized with WIFI_STORAGE_RAM (zero silent NVS writes)");
        }
    } else {
        ESP_LOGW(kTag, "esp_wifi_init skipped/failed (%s)", esp_err_to_name(err));
    }
}

void maybe_confirm_ota_valid(bool display_ok,
                             bool touch_ok,
                             bool session_and_scene_ok) noexcept {
    if (g_ota_marked_valid.load(std::memory_order_relaxed)) {
        return;
    }
    if (!display_ok || !touch_ok || !session_and_scene_ok) {
        return;
    }

    const esp_partition_t* running = esp_ota_get_running_partition();
    esp_ota_img_states_t state     = ESP_OTA_IMG_UNDEFINED;
    if (running != nullptr && esp_ota_get_state_partition(running, &state) == ESP_OK) {
        if (state == ESP_OTA_IMG_PENDING_VERIFY) {
            const esp_err_t err = esp_ota_mark_app_valid_cancel_rollback();
            if (err == ESP_OK) {
                g_ota_marked_valid.store(true, std::memory_order_relaxed);
                ESP_LOGI(kTag, "OTA rollback cancelled: app marked VALID");
            } else {
                ESP_LOGE(kTag, "esp_ota_mark_app_valid_cancel_rollback failed: %s",
                         esp_err_to_name(err));
            }
        } else {
            g_ota_marked_valid.store(true, std::memory_order_relaxed);
        }
    }
}

// ============================================================================
// Core 0: USB-Serial-JTAG COBS+CBOR Session, 2-Round Mutual Auth & Flow Control
// ============================================================================

struct UsbSessionState {
    cyd::UsbFrameDecoder decoder{};
    std::array<uint8_t, cyd::kMaxCborPayload> cbor_tx{};
    std::array<uint8_t, cyd::kMaxWireUsbFrame> wire_tx{};
    std::array<uint8_t, 256> rx_chunk{};

    uint64_t tx_seq           = 0;
    uint64_t input_event_id   = 0;
    uint64_t active_session   = 0;
    uint64_t applied_rev      = 0;
    uint64_t last_hello_tx_ms = 0;
    uint64_t last_hub_rx_ms   = 0;
    uint64_t last_ping_tx_ms  = 0;
    bool has_sent_first_hello = false;
    bool last_notified_usb    = false;

    // Pending 2-round challenge-response handshake state
    bool has_pending_nonce    = false;
    bool awaiting_hello_ack   = false;
    uint64_t pending_session  = 0;
    std::array<uint8_t, 32> pending_device_nonce{};

    // Inbound credit accounting (replenish Hub via CreditGrant)
    uint32_t rx_control_since_grant = 0;
    uint32_t rx_bulk_since_grant    = 0;

    // Deferred SceneApplied retry slot (prevents dropping SceneApplied at 0 credits)
    std::optional<cyd::ui::SceneRenderResult> pending_scene_applied{};

    // Hardware backlight sync cache
    bool last_applied_backlight = true;

#if CYD_PHASE0A_BENCH_RESPONDER
    uint64_t bench_session_counter = 1;
#endif

    void clear_handshake() noexcept {
        has_pending_nonce  = false;
        awaiting_hello_ack = false;
        pending_session    = 0;
        cyd::secure_zero(pending_device_nonce.data(), pending_device_nonce.size());
    }
};

UsbSessionState g_usb_state{};

[[nodiscard]] bool is_credit_exempt(cyd::MsgType type) noexcept {
    switch (type) {
        case cyd::MsgType::Hello:
        case cyd::MsgType::HelloAck:
        case cyd::MsgType::AuthChallenge:
        case cyd::MsgType::AuthResponse:
        case cyd::MsgType::CreditGrant:
        case cyd::MsgType::Superseded:
        case cyd::MsgType::Error:
        case cyd::MsgType::Ping:
        case cyd::MsgType::Pong:
        case cyd::MsgType::ReleaseAll:
            return true;
        default:
            return false;
    }
}

[[nodiscard]] cyd::CreditLane lane_for_msg(cyd::MsgType type) noexcept {
    switch (type) {
        case cyd::MsgType::SceneBegin:
        case cyd::MsgType::SceneChunk:
        case cyd::MsgType::SceneCommit:
        case cyd::MsgType::AssetPutStart:
        case cyd::MsgType::AssetPutChunk:
        case cyd::MsgType::AssetPutCommit:
        case cyd::MsgType::OtaBegin:
        case cyd::MsgType::OtaChunk:
        case cyd::MsgType::OtaCommit:
            return cyd::CreditLane::Bulk;
        default:
            return cyd::CreditLane::Control;
    }
}

void write_usb_frame_bounded(std::span<const uint8_t> wire_frame) noexcept {
    constexpr uint64_t kTxDeadlineMs = 100u;
    const uint64_t deadline          = monotonic_ms() + kTxDeadlineMs;
    size_t sent                      = 0;

    while (sent < wire_frame.size()) {
        const uint64_t now = monotonic_ms();
        if (now >= deadline) {
            break;
        }
        const uint64_t rem_ms = deadline - now;
        const int n = usb_serial_jtag_write_bytes(
            wire_frame.data() + sent,
            wire_frame.size() - sent,
            pdMS_TO_TICKS(rem_ms > 20u ? 20u : rem_ms));
        if (n > 0) {
            sent += static_cast<size_t>(n);
        } else if (n < 0) {
            break;
        }
    }

    if (sent > 0u && sent < wire_frame.size()) {
        const uint8_t resync = 0x00u;
        (void)usb_serial_jtag_write_bytes(&resync, 1u, pdMS_TO_TICKS(10));
    }
}

template <typename PayloadT>
bool send_usb_message(cyd::MsgType type,
                      std::optional<uint64_t> ack,
                      const PayloadT& payload) noexcept {
    if (!is_credit_exempt(type)) {
        if (!g_credits.try_consume(lane_for_msg(type))) {
            return false;  // Respect peer flow-control window
        }
    }

    cyd::EnvelopeHeader hdr{};
    hdr.seq      = ++g_usb_state.tx_seq;
    hdr.ack      = ack;
    hdr.msg_type = static_cast<uint32_t>(type);

    size_t cbor_len = 0;
    if (cyd::encode_envelope(hdr, payload, g_usb_state.cbor_tx, cbor_len) != cyd::CborError::Ok) {
        return false;
    }

    const auto wire_len = cyd::usb_frame_encode(
        std::span<const uint8_t>(g_usb_state.cbor_tx.data(), cbor_len),
        g_usb_state.wire_tx);
    if (!wire_len.has_value()) {
        return false;
    }

    write_usb_frame_bounded(std::span<const uint8_t>(g_usb_state.wire_tx.data(), *wire_len));
    return true;
}

void initiate_device_hello(uint64_t now) noexcept {
    generate_nonzero_nonce(g_usb_state.pending_device_nonce);
    g_usb_state.has_pending_nonce    = true;
    g_usb_state.awaiting_hello_ack   = false;
    g_usb_state.pending_session      = 0;
    g_usb_state.last_hello_tx_ms     = now;
    g_usb_state.has_sent_first_hello = true;

    cyd::Hello hello{};
    hello.protocol_version = cyd::kProtocolVersion;
    hello.device_id        = g_device_id;
    hello.boot_id          = g_boot_id;
    (void)hello.fw_version.assign(kFwVersion);
    hello.capabilities     = kDeviceCapabilities;
    hello.screen_w         = board::kLcdHRes;
    hello.screen_h         = board::kLcdVRes;

    if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
        hello.scene_revision = g_scene_rx->active_revision();
        if (g_scene_rx->has_active_scene()) {
            hello.scene_hash = g_scene_rx->active_sha256();
        }
        xSemaphoreGive(g_scene_mutex);
    }
    hello.auth_nonce = g_usb_state.pending_device_nonce;

    (void)send_usb_message(cyd::MsgType::Hello, std::nullopt, hello);
}

void drop_usb_session(uint64_t now,
                      const char* reason,
                      bool backoff_before_retry = false) noexcept {
    ESP_LOGW(kTag, "Dropping USB session (%s)", reason);
    g_usb_state.active_session         = 0;
    g_usb_state.input_event_id         = 0;
    g_usb_state.rx_control_since_grant = 0;
    g_usb_state.rx_bulk_since_grant    = 0;
    g_usb_state.pending_scene_applied.reset();
    if (backoff_before_retry) {
        g_usb_state.last_hello_tx_ms     = monotonic_ms();
        g_usb_state.has_sent_first_hello = true;
    } else {
        g_usb_state.has_sent_first_hello = false;
    }
    g_usb_state.clear_handshake();
    if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
        g_scene_rx->abort_staging();
        xSemaphoreGive(g_scene_mutex);
    }
    g_asset_rx->abort();
    g_hub_hello_verified.store(false, std::memory_order_relaxed);
    g_serial_mux.on_session_closed();
    (void)g_power_ctrl.transition_transport(cyd::TransportState::Disconnected, now, true);
    g_ui.notify_status(false, usb_serial_jtag_is_connected(), g_device_id.view(), 0u);
}

void maybe_replenish_peer_credits(cyd::MsgType received_type) noexcept {
    if (g_serial_mux.mode() != cyd::SerialMode::Connected || is_credit_exempt(received_type)) {
        return;
    }
    if (lane_for_msg(received_type) == cyd::CreditLane::Bulk) {
        if (++g_usb_state.rx_bulk_since_grant >= kRxBulkGrantThresh) {
            cyd::CreditGrant grant{static_cast<uint8_t>(cyd::CreditLane::Bulk),
                                   g_usb_state.rx_bulk_since_grant};
            g_usb_state.rx_bulk_since_grant = 0;
            (void)send_usb_message(cyd::MsgType::CreditGrant, std::nullopt, grant);
        }
    } else {
        if (++g_usb_state.rx_control_since_grant >= kRxControlGrantThresh) {
            cyd::CreditGrant grant{static_cast<uint8_t>(cyd::CreditLane::Control),
                                   g_usb_state.rx_control_since_grant};
            g_usb_state.rx_control_since_grant = 0;
            (void)send_usb_message(cyd::MsgType::CreditGrant, std::nullopt, grant);
        }
    }
}

void sync_hardware_backlight() noexcept {
    if (!g_ioexp_ready.load(std::memory_order_relaxed)) {
        return;
    }
    const bool want_on = g_power_ctrl.is_backlight_on();
    if (want_on != g_usb_state.last_applied_backlight) {
        if (g_io_expander.set_backlight(want_on) == ESP_OK) {
            g_usb_state.last_applied_backlight = want_on;
        }
    }
}

void handle_usb_cbor_frame(std::span<const uint8_t> cbor_frame) noexcept {
    if (!g_serial_mux.accepts_binary_frames()) {
        return;
    }

    cyd::EnvelopeView env{};
    if (cyd::decode_envelope(cbor_frame, env) != cyd::CborError::Ok) {
        cyd::ProtoError err{};
        err.code = static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame);
        (void)err.message.emplace(
            cyd::FixedString<cyd::kMaxLabelLen>::from_truncated("bad envelope"));
        (void)send_usb_message(cyd::MsgType::Error, std::nullopt, err);
        return;
    }

    const uint64_t now = monotonic_ms();
    if (g_serial_mux.mode() == cyd::SerialMode::Connected) {
        g_usb_state.last_hub_rx_ms = now;
        if (g_power_ctrl.transport_state() == cyd::TransportState::Suspect) {
            (void)g_power_ctrl.transition_transport(cyd::TransportState::ActiveUsb, now, true);
        }
    }

    const cyd::MsgType msg_type = env.header.typed();
    switch (msg_type) {
        case cyd::MsgType::Ping: {
            cyd::PingPong ping{};
            if (cyd::decode_payload(env.payload_cbor, ping, 1u) == cyd::CborError::Ok) {
                (void)send_usb_message(cyd::MsgType::Pong, env.header.seq, ping);
            }
            break;
        }
        case cyd::MsgType::Pong: {
            break;
        }
        case cyd::MsgType::CreditGrant: {
            cyd::CreditGrant grant{};
            if (cyd::decode_payload(env.payload_cbor, grant, 1u) == cyd::CborError::Ok) {
                g_credits.grant(static_cast<cyd::CreditLane>(grant.lane), grant.credits);
            }
            break;
        }
        case cyd::MsgType::Superseded: {
            if (g_serial_mux.mode() == cyd::SerialMode::Connected) {
                drop_usb_session(now, "superseded by hub", /*backoff_before_retry=*/true);
            }
            break;
        }
        case cyd::MsgType::AuthChallenge: {
            cyd::AuthChallenge ch{};
            if (cyd::decode_payload(env.payload_cbor, ch, 1u) != cyd::CborError::Ok ||
                ch.protocol_version != cyd::kProtocolVersion ||
                ch.session_id == 0u ||
                ch.negotiated_caps > 0xFFFFFFFFull) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            if (!g_usb_state.has_pending_nonce || g_psk_len < cyd::kMinPskLen) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }

            cyd::HandshakeTranscript transcript{};
            transcript.protocol_version = ch.protocol_version;
            transcript.device_id        = g_device_id.view();
            transcript.hub_id           = ch.hub_id.view();
            transcript.boot_id          = g_boot_id;
            transcript.session_id       = ch.session_id;
            transcript.device_caps      = kDeviceCapabilities;
            transcript.negotiated_caps  = static_cast<uint32_t>(ch.negotiated_caps);
            transcript.device_nonce     = g_usb_state.pending_device_nonce;
            transcript.hub_nonce        = ch.hub_nonce;

            const std::span<const uint8_t> psk(g_psk_buf.data(), g_psk_len);
            if (!cyd::verify_transcript_mac(psk, cyd::kDomainHubTranscript, transcript, ch.hub_mac)) {
                ESP_LOGW(kTag, "AuthChallenge hub_mac verification FAILED");
                g_usb_state.clear_handshake();
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }

            cyd::AuthResponse resp{};
            resp.session_id = ch.session_id;
            if (!cyd::compute_transcript_mac(psk, cyd::kDomainDeviceTranscript,
                                             transcript, resp.device_mac)) {
                g_usb_state.clear_handshake();
                break;
            }

            g_usb_state.pending_session    = ch.session_id;
            g_usb_state.awaiting_hello_ack = true;
            g_usb_state.last_hello_tx_ms   = now;
            (void)send_usb_message(cyd::MsgType::AuthResponse, env.header.seq, resp);
            break;
        }
        case cyd::MsgType::HelloAck: {
            cyd::HelloAck ack{};
            if (cyd::decode_payload(env.payload_cbor, ack, 1u) != cyd::CborError::Ok) {
                break;
            }
            if (ack.authenticated &&
                g_usb_state.awaiting_hello_ack &&
                ack.session_id != 0u &&
                ack.session_id == g_usb_state.pending_session) {
                g_usb_state.active_session         = ack.session_id;
                g_usb_state.input_event_id         = 0;
                g_usb_state.last_hub_rx_ms         = now;
                g_usb_state.rx_control_since_grant = 0;
                g_usb_state.rx_bulk_since_grant    = 0;
                g_usb_state.clear_handshake();

                g_credits.reset(ack.initial_control_credits, ack.initial_bulk_credits);
                (void)g_serial_mux.on_authenticated_session();
                (void)g_power_ctrl.transition_transport(cyd::TransportState::ActiveUsb, now, true);
                g_hub_hello_verified.store(true, std::memory_order_relaxed);
                g_ui.notify_status(true, true, g_device_id.view(), ack.utc_epoch_secs);
                ESP_LOGI(kTag, "Authenticated USB session established (session_id=%llu)",
                         static_cast<unsigned long long>(ack.session_id));
            } else {
                ESP_LOGW(kTag, "HelloAck rejected or mismatched session_id");
                g_usb_state.clear_handshake();
            }
            break;
        }
        case cyd::MsgType::Hello: {
#if CYD_PHASE0A_BENCH_RESPONDER
            cyd::Hello hello{};
            if (cyd::decode_payload(env.payload_cbor, hello, 1u) == cyd::CborError::Ok) {
                cyd::HelloAck ack{};
                ack.protocol_version        = cyd::kProtocolVersion;
                ack.session_id              = g_usb_state.bench_session_counter++;
                ack.negotiated_caps         = hello.capabilities;
                ack.authenticated           = true;
                ack.initial_control_credits = 16u;
                ack.initial_bulk_credits    = 8u;
                ack.utc_epoch_secs          = 0u;

                g_usb_state.active_session = ack.session_id;
                g_usb_state.last_hub_rx_ms = now;
                g_credits.reset(ack.initial_control_credits, ack.initial_bulk_credits);
                (void)g_serial_mux.on_authenticated_session();
                (void)g_power_ctrl.transition_transport(cyd::TransportState::ActiveUsb, now, true);
                g_hub_hello_verified.store(true, std::memory_order_relaxed);
                g_ui.notify_status(true, true, g_device_id.view(), ack.utc_epoch_secs);
                (void)send_usb_message(cyd::MsgType::HelloAck, env.header.seq, ack);
            }
#else
            cyd::HelloAck ack{};
            ack.protocol_version = cyd::kProtocolVersion;
            ack.authenticated    = false;
            ack.reject_reason =
                cyd::FixedString<cyd::kMaxLabelLen>::from_truncated("pairing_required");
            (void)send_usb_message(cyd::MsgType::HelloAck, env.header.seq, ack);
#endif
            break;
        }
        case cyd::MsgType::SceneBegin: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            cyd::SceneBegin begin{};
            if (cyd::decode_payload(env.payload_cbor, begin, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            cyd::SceneResult res = cyd::SceneResult::InvalidState;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                res = g_scene_rx->on_scene_begin(begin);
                xSemaphoreGive(g_scene_mutex);
            }
            if (res != cyd::SceneResult::Ok) {
                cyd::SceneApplied applied{
                    begin.rev, false,
                    cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(cyd::scene_result_str(res))};
                (void)send_usb_message(cyd::MsgType::SceneApplied, env.header.seq, applied);
            }
            break;
        }
        case cyd::MsgType::SceneChunk: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            if (cyd::decode_payload(env.payload_cbor, *g_scene_chunk_rx, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            cyd::SceneResult res = cyd::SceneResult::InvalidState;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                res = g_scene_rx->on_scene_chunk(*g_scene_chunk_rx);
                xSemaphoreGive(g_scene_mutex);
            }
            if (res != cyd::SceneResult::Ok) {
                cyd::SceneApplied applied{
                    g_scene_chunk_rx->rev, false,
                    cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(cyd::scene_result_str(res))};
                (void)send_usb_message(cyd::MsgType::SceneApplied, env.header.seq, applied);
            }
            break;
        }
        case cyd::MsgType::SceneCommit: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            cyd::SceneCommit commit{};
            if (cyd::decode_payload(env.payload_cbor, commit, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            cyd::SceneResult res = cyd::SceneResult::InvalidState;
            uint64_t active_rev  = 0;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(100)) == pdTRUE) {
                res        = g_scene_rx->on_scene_commit(commit);
                active_rev = g_scene_rx->active_revision();
                xSemaphoreGive(g_scene_mutex);
            }
            if (res == cyd::SceneResult::Ok) {
                // Hand off to Core 1 LVGL task; Core 0 sends SceneApplied & sets
                // g_scene_applied_once ONLY after LVGL completes rendering!
                if (g_ui.is_initialized()) {
                    g_ui.notify_render_scene(active_rev);
                } else {
                    g_usb_state.applied_rev = active_rev;
                    g_scene_applied_once.store(true, std::memory_order_relaxed);
                    cyd::SceneApplied applied{commit.rev, true, std::nullopt};
                    (void)send_usb_message(cyd::MsgType::SceneApplied, env.header.seq, applied);
                }
            } else {
                ESP_LOGW(kTag, "SceneCommit rev=%llu failed (%s); retained rev=%llu",
                         static_cast<unsigned long long>(commit.rev),
                         cyd::scene_result_str(res),
                         static_cast<unsigned long long>(active_rev));
                cyd::SceneApplied applied{
                    commit.rev, false,
                    cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(cyd::scene_result_str(res))};
                (void)send_usb_message(cyd::MsgType::SceneApplied, env.header.seq, applied);
            }
            break;
        }
        case cyd::MsgType::WidgetPatch: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            if (cyd::decode_payload(env.payload_cbor, *g_widget_patch_rx, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            cyd::SceneResult res = cyd::SceneResult::InvalidState;
            uint64_t active_rev  = 0;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                res        = g_scene_rx->apply_widget_patch(*g_widget_patch_rx);
                active_rev = g_scene_rx->active_revision();
                xSemaphoreGive(g_scene_mutex);
            }
            if (res == cyd::SceneResult::Ok) {
                g_ui.notify_dirty_widgets(active_rev);
            } else if (res == cyd::SceneResult::StaleRevision) {
                cyd::ResyncRequired req{active_rev};
                (void)send_usb_message(cyd::MsgType::ResyncRequired, env.header.seq, req);
            }
            break;
        }
        case cyd::MsgType::Toast: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            cyd::Toast toast{};
            if (cyd::decode_payload(env.payload_cbor, toast, 1u) == cyd::CborError::Ok) {
                g_ui.notify_toast(toast.message.view(), toast.duration_ms);
            }
            break;
        }
        case cyd::MsgType::AssetPutStart: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            cyd::AssetPutStart start{};
            if (cyd::decode_payload(env.payload_cbor, start, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            uint32_t next_offset = 0;
            const auto res       = g_asset_rx->on_put_start(start, next_offset);
            cyd::AssetAck ack{start.hash16, next_offset, res == cyd::AssetError::Ok, std::nullopt};
            if (res != cyd::AssetError::Ok) {
                ack.err = cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(
                    cyd::asset_error_str(res));
            }
            (void)send_usb_message(cyd::MsgType::AssetAck, env.header.seq, ack);
            break;
        }
        case cyd::MsgType::AssetPutChunk: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            if (cyd::decode_payload(env.payload_cbor, *g_asset_chunk_rx, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            uint32_t next_offset = 0;
            const auto res       = g_asset_rx->on_put_chunk(*g_asset_chunk_rx, next_offset);
            cyd::AssetAck ack{g_asset_chunk_rx->hash16, next_offset,
                              res == cyd::AssetError::Ok, std::nullopt};
            if (res != cyd::AssetError::Ok) {
                ack.err = cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(
                    cyd::asset_error_str(res));
            }
            (void)send_usb_message(cyd::MsgType::AssetAck, env.header.seq, ack);
            break;
        }
        case cyd::MsgType::AssetPutCommit: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                break;
            }
            cyd::AssetPutCommit commit{};
            if (cyd::decode_payload(env.payload_cbor, commit, 1u) != cyd::CborError::Ok) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            const auto res = g_asset_rx->on_put_commit(commit);
            cyd::AssetAck ack{commit.hash16, 0u, res == cyd::AssetError::Ok, std::nullopt};
            if (res != cyd::AssetError::Ok) {
                ack.err = cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(
                    cyd::asset_error_str(res));
            }
            (void)send_usb_message(cyd::MsgType::AssetAck, env.header.seq, ack);
            break;
        }
        case cyd::MsgType::EnterBootloader: {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            cyd::EnterBootloader req{};
            if (cyd::decode_payload(env.payload_cbor, req, 1u) != cyd::CborError::Ok ||
                !g_serial_mux.request_bootloader(req.confirm_magic, /*over_usb=*/true, false)) {
                cyd::ProtoError err{static_cast<uint32_t>(cyd::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_usb_message(cyd::MsgType::Error, env.header.seq, err);
                break;
            }
            ESP_LOGW(kTag, "Entering ESP32-S3 ROM USB download mode on authorized request");
            vTaskDelay(pdMS_TO_TICKS(50));
            REG_SET_BIT(RTC_CNTL_OPTION1_REG, RTC_CNTL_FORCE_DOWNLOAD_BOOT);
            esp_restart();
            break;
        }
        default:
            break;
    }

    maybe_replenish_peer_credits(msg_type);
}

void usb_protocol_task(void* /*arg*/) {
    constexpr size_t kUsjRingSize = 9216u;
    static_assert(kUsjRingSize >= 2u * cyd::kMaxWireUsbFrame,
                  "USJ ring buffers must fit at least 2 full wire frames");

    usb_serial_jtag_driver_config_t usj_cfg{};
    usj_cfg.rx_buffer_size = kUsjRingSize;
    usj_cfg.tx_buffer_size = kUsjRingSize;

    esp_err_t err = usb_serial_jtag_driver_install(&usj_cfg);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "usb_serial_jtag_driver_install failed: %s", esp_err_to_name(err));
        vTaskDelete(nullptr);
        return;
    }
    ESP_LOGI(kTag, "USB-Serial-JTAG COBS+CBOR task active on Core %d (RX/TX=%u B)",
             xPortGetCoreID(), static_cast<unsigned>(kUsjRingSize));

    uint64_t last_telemetry_ms = monotonic_ms();

    while (true) {
        const int n = usb_serial_jtag_read_bytes(
            g_usb_state.rx_chunk.data(),
            g_usb_state.rx_chunk.size(),
            pdMS_TO_TICKS(20));

        const uint64_t now       = monotonic_ms();
        const bool usb_connected = usb_serial_jtag_is_connected();

        if (const uint64_t touch_ts = g_ui.take_last_touch_ms(); touch_ts > 0u) {
            (void)g_power_ctrl.on_touch_activity(touch_ts);
        }

        g_power_ctrl.tick(now);
        g_power_ctrl.set_usb_bus_active(usb_connected);
        g_serial_mux.tick(now);
        sync_hardware_backlight();

        if (g_serial_mux.mode() != cyd::SerialMode::Connected &&
            usb_connected != g_usb_state.last_notified_usb) {
            g_usb_state.last_notified_usb = usb_connected;
            g_ui.notify_status(false, usb_connected, g_device_id.view(), 0u);
        }

        if (n > 0 && g_serial_mux.accepts_binary_frames()) {
            (void)g_usb_state.decoder.feed(
                std::span<const uint8_t>(g_usb_state.rx_chunk.data(), static_cast<size_t>(n)),
                [](std::span<const uint8_t> payload) noexcept {
                    handle_usb_cbor_frame(payload);
                });
        }

        // Drain Core 1 LVGL scene render completions -> send SceneApplied + satisfy OTA gate!
        cyd::ui::SceneRenderResult render_res{};
        while (g_ui.poll_render_done(render_res)) {
            if (render_res.ok) {
                g_usb_state.applied_rev = render_res.rev;
                g_scene_applied_once.store(true, std::memory_order_relaxed);
                ESP_LOGI(kTag, "LVGL rendered scene rev=%llu; queuing SceneApplied",
                         static_cast<unsigned long long>(render_res.rev));
            }
            g_usb_state.pending_scene_applied = render_res;
        }

        // Flush pending SceneApplied only when Connected; retry on next tick if 0 credits.
        if (g_usb_state.pending_scene_applied.has_value() &&
            g_serial_mux.mode() == cyd::SerialMode::Connected) {
            const auto& pending = *g_usb_state.pending_scene_applied;
            cyd::SceneApplied applied{pending.rev, pending.ok, std::nullopt};
            if (!pending.ok) {
                applied.err = cyd::FixedString<cyd::kMaxLabelLen>::from_truncated(
                    "lvgl_render_failed");
            }
            if (send_usb_message(cyd::MsgType::SceneApplied, std::nullopt, applied)) {
                g_usb_state.pending_scene_applied.reset();
            }
        }

        // Drain Core 1 LVGL touch InputEvents -> send over USB when Connected
        cyd::ui::UiInputItem ui_ev{};
        while (g_ui.poll_input_event(ui_ev)) {
            if (g_serial_mux.mode() != cyd::SerialMode::Connected) {
                continue;
            }
            // Drop SliderMove when Control credits are low so Press/Release/SliderEnd/SceneApplied
            // always retain headroom.
            if (ui_ev.kind == cyd::InputKind::SliderMove &&
                g_credits.available(cyd::CreditLane::Control) <= 4u) {
                continue;
            }
            cyd::InputEvent ev{};
            ev.event_id       = ++g_usb_state.input_event_id;
            ev.scene_revision = ui_ev.scene_rev;
            (void)ev.widget_id.assign(ui_ev.widget_id);
            ev.kind = ui_ev.kind;
            if (ui_ev.has_value) {
                ev.value = ui_ev.value;
            }
            (void)send_usb_message(cyd::MsgType::InputEvent, std::nullopt, ev);
        }

        // Resample monotonic clock AFTER inbound frame handling so last_hello_tx_ms updates
        // inside AuthChallenge/Superseded handlers can never underflow unsigned subtraction.
        const uint64_t now_post_rx = monotonic_ms();

        // Actively initiate first Hello immediately on boot in Discovery mode, then retry every 2 s.
        if (g_serial_mux.mode() == cyd::SerialMode::Discovery &&
            usb_connected &&
            (!g_usb_state.has_sent_first_hello ||
             (now_post_rx >= g_usb_state.last_hello_tx_ms &&
              (now_post_rx - g_usb_state.last_hello_tx_ms) >= kHelloRetryIntervalMs))) {
            initiate_device_hello(now_post_rx);
        }

        // Liveness supervision while Connected (ActiveUsb -> Suspect -> Disconnected).
        if (g_serial_mux.mode() == cyd::SerialMode::Connected) {
            const uint64_t silent_ms =
                (now_post_rx >= g_usb_state.last_hub_rx_ms)
                    ? (now_post_rx - g_usb_state.last_hub_rx_ms)
                    : 0u;
            if (!usb_connected || silent_ms >= kLivenessDisconnectMs) {
                drop_usb_session(now_post_rx,
                                 usb_connected ? "liveness timeout" : "usb disconnected");
            } else if (silent_ms >= kLivenessSuspectMs) {
                if (g_power_ctrl.transport_state() == cyd::TransportState::ActiveUsb) {
                    (void)g_power_ctrl.transition_transport(
                        cyd::TransportState::Suspect, now_post_rx, true);
                }
                if (now_post_rx >= g_usb_state.last_ping_tx_ms &&
                    (now_post_rx - g_usb_state.last_ping_tx_ms) >= 2000u) {
                    g_usb_state.last_ping_tx_ms = now_post_rx;
                    (void)send_usb_message(cyd::MsgType::Ping, std::nullopt,
                                           cyd::PingPong{now_post_rx});
                }
            }
        }

        // Emit periodic telemetry every 5 s while connected over USB (respects credits).
        if (g_power_ctrl.is_usb_session_active() &&
            now_post_rx >= last_telemetry_ms &&
            (now_post_rx - last_telemetry_ms) >= 5000u) {
            last_telemetry_ms = now_post_rx;
            cyd::Telemetry tel{};
            tel.power                    = g_power_source.sample(now_post_rx);
            tel.free_internal_sram_bytes = static_cast<uint32_t>(heap_caps_get_free_size(MALLOC_CAP_INTERNAL));
            tel.largest_dma_block_bytes  = static_cast<uint32_t>(
                heap_caps_get_largest_free_block(MALLOC_CAP_DMA | MALLOC_CAP_INTERNAL));
            tel.free_psram_bytes         = static_cast<uint32_t>(heap_caps_get_free_size(MALLOC_CAP_SPIRAM));
            tel.active_transport         = g_power_ctrl.telemetry_transport_code();
            tel.display_state            = g_power_ctrl.telemetry_display_code();
            tel.rgb_underrun_count       = g_display.underrun_count();
            tel.uptime_ms                = now_post_rx;
            (void)send_usb_message(cyd::MsgType::Telemetry, std::nullopt, tel);
        }
    }
}

}  // namespace

extern "C" void app_main(void) {
    ESP_LOGI(kTag,
             "cyd-deck firmware %s booting [board=%s %ux%u] (ESP-IDF %s, Phase0A_Verified=%s)",
             kFwVersion,
             board::kBoardName,
             static_cast<unsigned>(board::kLcdHRes),
             static_cast<unsigned>(board::kLcdVRes),
             esp_get_idf_version(),
             board::kHardwareVerifiedPhase0A ? "YES" : "NO-REFERENCE-PROFILE");

    // 1. NVS init + identity & pairing PSK load
    esp_err_t err = nvs_flash_init();
    if (err == ESP_ERR_NVS_NO_FREE_PAGES || err == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_ERROR_CHECK(nvs_flash_erase());
        err = nvs_flash_init();
    }
    ESP_ERROR_CHECK(err);

    init_device_identity();
    load_psk_from_nvs();
    log_heap_report("boot");

    // 2. Allocate PSRAM arenas (scene slots, staging, RX scratch, 1 MiB asset pool)
    if (!init_psram_arenas()) {
        ESP_LOGE(kTag, "Halting boot: required PSRAM arenas unavailable");
        while (true) {
            vTaskDelay(pdMS_TO_TICKS(1000));
        }
    }

    // 3. Single IDF 5.5 driver/i2c_master.h bus on GPIO8/GPIO9
    i2c_master_bus_config_t i2c_cfg{};
    i2c_cfg.i2c_port                     = static_cast<i2c_port_num_t>(board::kI2cPort);
    i2c_cfg.sda_io_num                   = static_cast<gpio_num_t>(board::kPinI2cSda);
    i2c_cfg.scl_io_num                   = static_cast<gpio_num_t>(board::kPinI2cScl);
    i2c_cfg.clk_source                   = I2C_CLK_SRC_DEFAULT;
    i2c_cfg.glitch_ignore_cnt            = 7;
    i2c_cfg.flags.enable_internal_pullup = true;

    i2c_master_bus_handle_t i2c_bus = nullptr;
    ESP_ERROR_CHECK(i2c_new_master_bus(&i2c_cfg, &i2c_bus));

    // 4. CH422G single-owner shadow expander (forces SD_CS=1, LCD_BL=0)
    const bool ioexp_ok = (g_io_expander.init(i2c_bus) == ESP_OK);
    g_ioexp_ready.store(ioexp_ok, std::memory_order_relaxed);

    // 5. Phase 0A whitelisted I2C probe (explicitly avoids CH422G 0x20..0x3F)
    run_phase0a_i2c_probe(i2c_bus);

    // 6. GT911 reset + address latch (GPIO4=LOW -> 0x5D), info dump, and touch driver init
    bool touch_ok = false;
    if (ioexp_ok) {
        if (g_io_expander.reset_gt911_with_address_latch(
                static_cast<gpio_num_t>(board::kPinTpIrq), /*select_alt_0x14=*/false) == ESP_OK) {
            (void)probe_gt911_info(i2c_bus, board::kAddrGt911Primary);
            touch_ok = (g_touch.init(i2c_bus) == ESP_OK);
        }
        (void)g_io_expander.reset_lcd_panel();
    }

    // 7. Initialize RGB panel on pinned Core 1 BEFORE Wi-Fi / networking (protects DMA SRAM)
    cyd::hal::DisplayRgbConfig disp_cfg{};
    disp_cfg.pclk_hz     = board::kLcdPclkDefaultHz;
    disp_cfg.pinned_core = board::kCoreDisplayUi;
    const bool display_ok = (g_display.init_pinned(disp_cfg) == ESP_OK);

    // 8. Start LVGL 9.3 interactive scene renderer on Core 1 + attach GT911 touch
    bool lvgl_ok = false;
    if (display_ok) {
#if !CYD_PHASE0B_STRESS_ENABLE
        lvgl_ok = (g_ui.init(&g_display,
                             touch_ok ? g_touch.handle() : nullptr,
                             g_scene_rx,
                             g_scene_mutex,
                             g_device_id.view()) == ESP_OK);
#else
        (void)g_display.render_test_pattern(0u, 0u);
        lvgl_ok = true;
#endif
        if (ioexp_ok) {
            (void)g_io_expander.set_backlight(true);
            g_usb_state.last_applied_backlight = true;
        }
    }
    log_heap_report("post-rgb-lvgl");

    // 9. Initialize Wi-Fi with RAM-only storage (prevents silent NVS flash writes)
    configure_wifi_ram_storage();
    log_heap_report("post-wifi-init");

    // 10. Start USB-Serial-JTAG COBS+CBOR session task on Core 0 (8 KiB stack)
    xTaskCreatePinnedToCore(
        &usb_protocol_task,
        "usb_proto",
        8192,
        nullptr,
        5,
        nullptr,
        board::kCoreNetworkUsb);

    // 11. Verified OTA rollback cancellation gate:
    //     Production requires: display_ok && lvgl_ok && touch_ok && verified Hub HelloAck && first SceneApplied.
#if CYD_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM
    maybe_confirm_ota_valid(display_ok && lvgl_ok, touch_ok, display_ok && lvgl_ok && touch_ok);
#endif

    // 12. Main supervision loop (+ optional Phase 0B continuous RGB stress test)
    uint32_t tick_count = 0;
    while (true) {
#if CYD_PHASE0B_STRESS_ENABLE
        if (display_ok) {
            (void)g_display.render_test_pattern(tick_count, 0u);
        }
        if ((tick_count % 300u) == 0u) {
            log_heap_report("phase0b-soak");
        }
        ++tick_count;
        vTaskDelay(pdMS_TO_TICKS(33));
#else
        if ((tick_count % 10u) == 0u) {
            log_heap_report("heartbeat");
        }
        if (!g_ota_marked_valid.load(std::memory_order_relaxed) &&
            g_hub_hello_verified.load(std::memory_order_relaxed) &&
            g_scene_applied_once.load(std::memory_order_relaxed)) {
            maybe_confirm_ota_valid(display_ok && lvgl_ok, touch_ok, true);
        }
        ++tick_count;
        vTaskDelay(pdMS_TO_TICKS(1000));
#endif
    }
}
