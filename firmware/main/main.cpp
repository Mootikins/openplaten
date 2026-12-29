#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <new>
#include <optional>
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
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"
#include "nvs_flash.h"
#include "sdkconfig.h"
#include "soc/rtc_cntl_reg.h"
#include "soc/soc.h"

#include "board_profile.hpp"
#include "openplaten/asset_cache.hpp"
#include "openplaten/auth.hpp"
#include "openplaten/cbor_codec.hpp"
#include "openplaten/cobs.hpp"
#include "openplaten/improv.hpp"
#include "openplaten/scene_store.hpp"
#include "openplaten/state_machines.hpp"
#include "hal/display_rgb.hpp"
#include "hal/io_expander.hpp"
#include "hal/power_telemetry.hpp"
#include "hal/touch_gt911.hpp"
#include "transport/net_config.hpp"
#include "transport/wifi_wss.hpp"
#include "ui/lvgl_scene.hpp"

// Compile-time Phase 0B stress test toggle (set -DOPENPLATEN_PHASE0B_STRESS_ENABLE=1 for 8h soak)
#ifndef OPENPLATEN_PHASE0B_STRESS_ENABLE
#define OPENPLATEN_PHASE0B_STRESS_ENABLE 0
#endif

// Compile-time Phase 0A bench bring-up toggles (MUST remain 0 in production builds!)
//   OPENPLATEN_PHASE0A_BENCH_RESPONDER        : permits unauthenticated USB Hello->HelloAck(true) on bench
//   OPENPLATEN_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM: permits OTA rollback cancel on local display+touch self-test
//   OPENPLATEN_PHASE0A_I2C_PROBE              : runs whitelisted 19-address I2C bus scan on boot (~20s)
#ifndef OPENPLATEN_PHASE0A_BENCH_RESPONDER
#define OPENPLATEN_PHASE0A_BENCH_RESPONDER 0
#endif

#ifndef OPENPLATEN_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM
#define OPENPLATEN_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM 0
#endif

#ifndef OPENPLATEN_PHASE0A_I2C_PROBE
#define OPENPLATEN_PHASE0A_I2C_PROBE 0
#endif

namespace {

constexpr const char* kTag       = "openplaten_main";
constexpr const char* kFwVersion = "0.2.0-phase24";

constexpr uint32_t kDeviceCapabilities    = 0x1Fu;  // USB + RGB + Touch + Wi-Fi WSS + Overlay Modal & ShortClick
constexpr uint64_t kHelloRetryIntervalMs  = 2000u;
constexpr uint64_t kUsbPriorityGraceMs    = 4000u;  // Wait 4s on boot/plug for USB Hub before dialing WSS
constexpr uint64_t kLivenessSuspectMs     = 10'000u;
constexpr uint64_t kLivenessDisconnectMs  = 20'000u;
constexpr uint64_t kImprovConnectTimeoutMs = 15'000u;
constexpr uint32_t kRxControlGrantThresh  = 8u;
constexpr uint32_t kRxBulkGrantThresh     = 4u;
constexpr size_t   kPsramAssetPoolBytes   = 1024u * 1024u;  // 1 MiB ephemeral PSRAM asset cache

namespace board = openplaten::board::active;

enum class LinkKind : uint8_t {
    None = 0,
    Usb  = 1,
    Wifi = 2,
};

// Static global instances (zero heap allocation on hot paths)
openplaten::hal::IoExpander g_io_expander{};
openplaten::hal::DisplayRgb g_display{};
openplaten::hal::TouchGt911 g_touch{};
openplaten::hal::CompositeBatterySource g_power_source{};
openplaten::DevicePowerDisplayController g_power_ctrl{};
openplaten::SerialModeMux g_serial_mux{};
openplaten::CreditWindow g_credits{16u, 8u};
openplaten::transport::NetConfig g_net_config{};
openplaten::transport::WifiWssManager g_wifi_wss{};

// Mutexes synchronizing Core 0 (transport) and Core 1 (LVGL).
// STRICT LOCK ORDER: always acquire g_scene_mutex BEFORE g_asset_mutex if both are needed.
StaticSemaphore_t g_scene_mutex_buf{};
SemaphoreHandle_t g_scene_mutex = nullptr;
StaticSemaphore_t g_asset_mutex_buf{};
SemaphoreHandle_t g_asset_mutex = nullptr;

// PSRAM-allocated arenas initialized via heap_caps_aligned_alloc + placement new in app_main().
openplaten::ui::LvglSceneUi* g_ui                 = nullptr;
openplaten::WireSceneDocument* g_scene_slot_a     = nullptr;
openplaten::WireSceneDocument* g_scene_slot_b     = nullptr;
uint8_t* g_scene_staging_buf               = nullptr;
openplaten::SceneChunk* g_scene_chunk_rx          = nullptr;
openplaten::WidgetPatch* g_widget_patch_rx        = nullptr;
openplaten::OverlayShow* g_overlay_rx             = nullptr;
uint8_t* g_psram_asset_pool                = nullptr;
openplaten::AssetPutChunk* g_asset_chunk_rx       = nullptr;
openplaten::ProvisionNet* g_provision_rx          = nullptr;

openplaten::TransactionalSceneReceiver* g_scene_rx = nullptr;
openplaten::RefCountedAssetCache* g_asset_cache    = nullptr;
openplaten::AssetReceiver* g_asset_rx              = nullptr;

alignas(openplaten::TransactionalSceneReceiver) uint8_t g_scene_rx_storage[sizeof(openplaten::TransactionalSceneReceiver)]{};
alignas(openplaten::RefCountedAssetCache) uint8_t g_asset_cache_storage[sizeof(openplaten::RefCountedAssetCache)]{};
alignas(openplaten::AssetReceiver) uint8_t g_asset_rx_storage[sizeof(openplaten::AssetReceiver)]{};

std::atomic<bool> g_hub_hello_verified{false};
std::atomic<bool> g_scene_applied_once{false};
std::atomic<bool> g_ota_marked_valid{false};
std::atomic<bool> g_ioexp_ready{false};
// Must be armed explicitly by local physical confirmation (e.g. Settings -> Setup) to allow
// re-provisioning Wi-Fi over USB once credentials are already stored in NVS.
std::atomic<bool> g_physical_improv_armed{false};

uint64_t g_boot_id = 0;
openplaten::FixedString<openplaten::kMaxDeviceIdLen> g_device_id{};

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
    g_asset_mutex = xSemaphoreCreateMutexStatic(&g_asset_mutex_buf);
    if (g_scene_mutex == nullptr || g_asset_mutex == nullptr) {
        return false;
    }

    g_ui                = alloc_psram_object<openplaten::ui::LvglSceneUi>();
    g_scene_slot_a      = alloc_psram_object<openplaten::WireSceneDocument>();
    g_scene_slot_b      = alloc_psram_object<openplaten::WireSceneDocument>();
    g_scene_chunk_rx    = alloc_psram_object<openplaten::SceneChunk>();
    g_widget_patch_rx   = alloc_psram_object<openplaten::WidgetPatch>();
    g_overlay_rx        = alloc_psram_object<openplaten::OverlayShow>();
    g_asset_chunk_rx    = alloc_psram_object<openplaten::AssetPutChunk>();
    g_provision_rx      = alloc_psram_object<openplaten::ProvisionNet>();
    g_scene_staging_buf = static_cast<uint8_t*>(
        heap_caps_aligned_alloc(4u, openplaten::kMaxSceneBytes, MALLOC_CAP_SPIRAM));
    g_psram_asset_pool  = static_cast<uint8_t*>(
        heap_caps_aligned_alloc(4u, kPsramAssetPoolBytes, MALLOC_CAP_SPIRAM));

    if (g_ui == nullptr || g_scene_slot_a == nullptr || g_scene_slot_b == nullptr ||
        g_scene_chunk_rx == nullptr || g_widget_patch_rx == nullptr ||
        g_overlay_rx == nullptr || g_asset_chunk_rx == nullptr ||
        g_provision_rx == nullptr || g_scene_staging_buf == nullptr ||
        g_psram_asset_pool == nullptr) {
        ESP_LOGE(kTag, "FATAL: PSRAM arena allocation failed!");
        return false;
    }

    g_scene_rx = ::new (g_scene_rx_storage) openplaten::TransactionalSceneReceiver(
        *g_scene_slot_a, *g_scene_slot_b,
        std::span<uint8_t>(g_scene_staging_buf, openplaten::kMaxSceneBytes));
    g_asset_cache = ::new (g_asset_cache_storage) openplaten::RefCountedAssetCache(
        std::span<uint8_t>(g_psram_asset_pool, kPsramAssetPoolBytes));
    g_asset_rx = ::new (g_asset_rx_storage) openplaten::AssetReceiver(*g_asset_cache);

    ESP_LOGI(kTag,
             "PSRAM arenas initialized (ui=%u B, 2x WireSceneDocument=%u B, staging=%u B, assets=%u B)",
             static_cast<unsigned>(sizeof(openplaten::ui::LvglSceneUi)),
             static_cast<unsigned>(2u * sizeof(openplaten::WireSceneDocument)),
             static_cast<unsigned>(openplaten::kMaxSceneBytes),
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
    std::snprintf(id_buf, sizeof(id_buf), "platen-%02x%02x%02x%02x%02x%02x",
                  mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    (void)g_device_id.assign(id_buf);

    g_boot_id = (static_cast<uint64_t>(esp_random()) << 32u) |
                static_cast<uint64_t>(esp_random());
}

void generate_nonzero_nonce(std::array<uint8_t, 32>& out) noexcept {
    do {
        esp_fill_random(out.data(), out.size());
    } while (openplaten::is_all_zero_32(out));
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
[[maybe_unused]] void run_phase0a_i2c_probe(i2c_master_bus_handle_t bus) noexcept {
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
        if (!openplaten::Ch422gShadow::is_safe_probe_addr(addr)) {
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
// Core 0: Unified USB (COBS+CBOR) + Wi-Fi (Pinned WSS CBOR) + Improv Arbiter
// ============================================================================

struct LinkHandshake {
    bool has_pending_nonce        = false;
    bool awaiting_hello_ack       = false;
    bool has_sent_first_hello     = false;
    uint64_t pending_session      = 0;
    uint64_t last_hello_tx_ms     = 0;
    uint64_t backoff_until_ms     = 0;
    uint32_t superseded_attempts  = 0;
    std::array<uint8_t, 32> pending_device_nonce{};

    void clear_pending() noexcept {
        has_pending_nonce  = false;
        awaiting_hello_ack = false;
        pending_session    = 0;
        openplaten::secure_zero(pending_device_nonce.data(), pending_device_nonce.size());
    }
};

struct ProtocolRuntimeState {
    openplaten::UsbFrameDecoder usb_decoder{};
    openplaten::ImprovStreamDecoder improv_decoder{};
    std::array<uint8_t, openplaten::kMaxCborPayload> cbor_tx{};
    std::array<uint8_t, openplaten::kMaxWireUsbFrame> wire_tx{};
    std::array<uint8_t, openplaten::kImprovMaxPacketBytes> improv_tx{};
    std::array<uint8_t, 256> usb_rx_chunk{};
    bool scrub_usb_rx_chunk = false;

    LinkKind active_link      = LinkKind::None;
    uint64_t tx_seq           = 0;
    uint64_t input_event_id   = 0;
    uint64_t active_session   = 0;
    uint64_t applied_rev      = 0;
    uint64_t last_hub_rx_ms   = 0;
    uint64_t last_ping_tx_ms  = 0;
    uint64_t usb_seen_since_ms = 0;

    LinkHandshake usb_hs{};
    LinkHandshake wifi_hs{};

    // Inbound credit accounting (replenish Hub via CreditGrant)
    uint32_t rx_control_since_grant = 0;
    uint32_t rx_bulk_since_grant    = 0;

    // Deferred SceneApplied retry slot (prevents dropping SceneApplied at 0 credits)
    std::optional<openplaten::ui::SceneRenderResult> pending_scene_applied{};
    // 1-slot retry buffer for discrete InputEvents (Press/Release/LongPress/SliderEnd/TabSelect)
    std::optional<openplaten::InputEvent> pending_discrete_input{};
    // 1-slot retry buffer for OverlaySelect (never drop a picker selection at 0 credits)
    std::optional<openplaten::OverlaySelect> pending_overlay_select{};

    // Improv Wi-Fi STA connection wait state (non-blocking; NVS written ONLY after STA gets IP!)
    bool improv_connecting          = false;
    bool improv_had_prev_wifi       = false;
    uint64_t improv_connect_start_ms = 0;
    openplaten::transport::CStringBuf<openplaten::transport::kMaxWifiSsidLen> improv_pending_ssid{};
    openplaten::transport::CStringBuf<openplaten::transport::kMaxWifiPassLen> improv_pending_pass{};

    void clear_improv_pending() noexcept {
        improv_connecting       = false;
        improv_had_prev_wifi    = false;
        improv_connect_start_ms = 0;
        openplaten::secure_zero(improv_pending_ssid.data.data(), improv_pending_ssid.data.size());
        improv_pending_ssid.len = 0;
        openplaten::secure_zero(improv_pending_pass.data.data(), improv_pending_pass.data.size());
        improv_pending_pass.len = 0;
    }

    // UI status & backlight sync cache
    bool last_notified_usb         = false;
    bool last_notified_wifi        = false;
    bool last_applied_backlight    = true;
    uint8_t last_applied_backlight_pct = 100u;

    // Configurable Display Power Policy (composed across WidgetPatch deltas)
    uint8_t display_sleep_mode  = 0u;   // 0=Sleep, 1=DimOnly, 2=AlwaysOn
    uint32_t configured_dim_s   = 30u;  // 5..3600
    uint32_t configured_blank_s = 60u;  // 10..7200

#if OPENPLATEN_PHASE0A_BENCH_RESPONDER
    uint64_t bench_session_counter = 1;
#endif
};

ProtocolRuntimeState g_proto{};

LinkHandshake& handshake_for(LinkKind link) noexcept {
    return (link == LinkKind::Wifi) ? g_proto.wifi_hs : g_proto.usb_hs;
}

[[nodiscard]] bool is_credit_exempt(openplaten::MsgType type) noexcept {
    switch (type) {
        case openplaten::MsgType::Hello:
        case openplaten::MsgType::HelloAck:
        case openplaten::MsgType::AuthChallenge:
        case openplaten::MsgType::AuthResponse:
        case openplaten::MsgType::CreditGrant:
        case openplaten::MsgType::Superseded:
        case openplaten::MsgType::Error:
        case openplaten::MsgType::Ping:
        case openplaten::MsgType::Pong:
        case openplaten::MsgType::ReleaseAll:
        case openplaten::MsgType::AssetAck:
        case openplaten::MsgType::ProvisionNetAck:
            return true;
        default:
            return false;
    }
}

[[nodiscard]] openplaten::CreditLane lane_for_msg(openplaten::MsgType type) noexcept {
    switch (type) {
        case openplaten::MsgType::SceneBegin:
        case openplaten::MsgType::SceneChunk:
        case openplaten::MsgType::SceneCommit:
        case openplaten::MsgType::AssetPutStart:
        case openplaten::MsgType::AssetPutChunk:
        case openplaten::MsgType::AssetPutCommit:
        case openplaten::MsgType::OtaBegin:
        case openplaten::MsgType::OtaChunk:
        case openplaten::MsgType::OtaCommit:
            return openplaten::CreditLane::Bulk;
        default:
            return openplaten::CreditLane::Control;
    }
}

[[nodiscard]] bool write_usb_raw_bounded(std::span<const uint8_t> bytes,
                                         bool send_cobs_resync_on_trunc) noexcept {
    constexpr uint64_t kTxDeadlineMs = 100u;
    const uint64_t deadline          = monotonic_ms() + kTxDeadlineMs;
    size_t sent                      = 0;

    while (sent < bytes.size()) {
        const uint64_t now = monotonic_ms();
        if (now >= deadline) {
            break;
        }
        const uint64_t rem_ms = deadline - now;
        const int n = usb_serial_jtag_write_bytes(
            bytes.data() + sent,
            bytes.size() - sent,
            pdMS_TO_TICKS(rem_ms > 20u ? 20u : rem_ms));
        if (n > 0) {
            sent += static_cast<size_t>(n);
        } else if (n < 0) {
            break;
        }
    }

    if (sent == bytes.size()) {
        return true;
    }
    if (send_cobs_resync_on_trunc && sent > 0u) {
        const uint8_t resync = 0x00u;
        (void)usb_serial_jtag_write_bytes(&resync, 1u, pdMS_TO_TICKS(10));
    }
    return false;
}

template <typename PayloadT>
bool send_message_on_link(LinkKind link,
                          openplaten::MsgType type,
                          std::optional<uint64_t> ack,
                          const PayloadT& payload) noexcept {
    if (link == LinkKind::None) {
        return false;
    }
    const bool exempt           = is_credit_exempt(type);
    const openplaten::CreditLane lane  = lane_for_msg(type);
    if (!exempt) {
        if (link != g_proto.active_link || !g_credits.try_consume(lane)) {
            return false;  // Respect peer flow-control window
        }
    }

    auto refund_if_needed = [&]() noexcept {
        if (!exempt) {
            g_credits.grant(lane, 1u);
        }
    };

    openplaten::EnvelopeHeader hdr{};
    hdr.seq      = ++g_proto.tx_seq;
    hdr.ack      = ack;
    hdr.msg_type = static_cast<uint32_t>(type);

    size_t cbor_len = 0;
    if (openplaten::encode_envelope(hdr, payload, g_proto.cbor_tx, cbor_len) != openplaten::CborError::Ok) {
        refund_if_needed();
        return false;
    }

    const std::span<const uint8_t> cbor_span(g_proto.cbor_tx.data(), cbor_len);
    bool ok = false;
    if (link == LinkKind::Wifi) {
        // ARCHITECTURE.md §3.4 / §4.1: Raw CBOR directly over binary WebSocket frame (no COBS/CRC-16)
        ok = g_wifi_wss.send_cbor_frame(cbor_span);
    } else {
        const auto wire_len = openplaten::usb_frame_encode(cbor_span, g_proto.wire_tx);
        if (wire_len.has_value()) {
            ok = write_usb_raw_bounded(
                std::span<const uint8_t>(g_proto.wire_tx.data(), *wire_len), true);
        }
    }
    if (!ok) {
        refund_if_needed();
    }
    return ok;
}

template <typename PayloadT>
bool send_active_message(openplaten::MsgType type,
                         std::optional<uint64_t> ack,
                         const PayloadT& payload) noexcept {
    return send_message_on_link(g_proto.active_link, type, ack, payload);
}

void notify_ui_transport_status(uint64_t utc_epoch_secs = 0u) noexcept {
    const bool connected = (g_proto.active_link != LinkKind::None);
    const openplaten::ActiveTransportCode xport =
        (g_proto.active_link == LinkKind::Usb)
            ? openplaten::ActiveTransportCode::Usb
            : ((g_proto.active_link == LinkKind::Wifi) ? openplaten::ActiveTransportCode::Wifi
                                                       : openplaten::ActiveTransportCode::None);
    if (g_ui != nullptr) {
        g_ui->notify_status(connected,
                            xport,
                            usb_serial_jtag_is_connected(),
                            g_wifi_wss.has_ip(),
                            g_device_id.view(),
                            utc_epoch_secs);
    }
}

void sync_ui_power_state(const openplaten::PowerTelemetry& pwr) noexcept {
    if (pwr.external_power.has_value()) {
        g_power_ctrl.set_external_power(pwr.external_power);
    }
    if (g_ui != nullptr) {
        g_ui->notify_power_state(
            pwr.usb_bus_active,
            pwr.state_of_charge.has_value(),
            pwr.state_of_charge.value_or(0u),
            pwr.charging.value_or(false));
    }
}

void initiate_hello_on_link(LinkKind link, uint64_t now) noexcept {
    if (link == LinkKind::None) {
        return;
    }
    LinkHandshake& hs = handshake_for(link);
    generate_nonzero_nonce(hs.pending_device_nonce);
    hs.has_pending_nonce    = true;
    hs.awaiting_hello_ack   = false;
    hs.pending_session      = 0;
    hs.last_hello_tx_ms     = now;
    hs.has_sent_first_hello = true;

    openplaten::Hello hello{};
    hello.protocol_version = openplaten::kProtocolVersion;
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
    hello.auth_nonce = hs.pending_device_nonce;

    (void)send_message_on_link(link, openplaten::MsgType::Hello, std::nullopt, hello);
}

void drop_active_session(uint64_t now,
                         const char* reason,
                         bool superseded_backoff = false) noexcept {
    const LinkKind prev_link = g_proto.active_link;
    if (prev_link == LinkKind::None) {
        return;
    }
    ESP_LOGW(kTag, "Dropping %s session (%s)",
             prev_link == LinkKind::Usb ? "USB" : "Wi-Fi", reason);

    g_proto.active_link            = LinkKind::None;
    g_proto.active_session         = 0;
    g_proto.input_event_id         = 0;
    g_proto.rx_control_since_grant = 0;
    g_proto.rx_bulk_since_grant    = 0;
    g_proto.pending_scene_applied.reset();
    g_proto.pending_discrete_input.reset();
    g_proto.pending_overlay_select.reset();
    if (g_ui != nullptr) {
        g_ui->notify_dismiss_overlay(std::nullopt);
    }

    LinkHandshake& hs = handshake_for(prev_link);
    hs.clear_pending();
    if (superseded_backoff) {
        const uint32_t delay = openplaten::DevicePowerDisplayController::reconnect_backoff_ms(
            hs.superseded_attempts++, 2000u, 30'000u);
        hs.backoff_until_ms     = now + delay;
        hs.last_hello_tx_ms     = now;
        hs.has_sent_first_hello = true;
        if (prev_link == LinkKind::Wifi) {
            g_wifi_wss.disconnect_wss_with_backoff(now, delay);
        }
    } else {
        hs.has_sent_first_hello = false;
        if (prev_link == LinkKind::Wifi) {
            g_wifi_wss.disconnect_wss_with_backoff(now, 1000u);
        }
    }

    if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
        g_scene_rx->abort_staging();
        xSemaphoreGive(g_scene_mutex);
    }
    if (xSemaphoreTake(g_asset_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
        g_asset_rx->abort();
        xSemaphoreGive(g_asset_mutex);
    }

    g_hub_hello_verified.store(false, std::memory_order_relaxed);
    if (prev_link == LinkKind::Usb) {
        g_serial_mux.on_session_closed();
    }
    (void)g_power_ctrl.transition_transport(openplaten::TransportState::Disconnected, now, true);
    notify_ui_transport_status(0u);
}

void flush_pending_peer_credits(bool force) noexcept {
    if (g_proto.active_link == LinkKind::None) {
        return;
    }
    if (g_proto.rx_bulk_since_grant > 0u &&
        (force || g_proto.rx_bulk_since_grant >= kRxBulkGrantThresh)) {
        openplaten::CreditGrant grant{static_cast<uint8_t>(openplaten::CreditLane::Bulk),
                                      g_proto.rx_bulk_since_grant};
        if (send_active_message(openplaten::MsgType::CreditGrant, std::nullopt, grant)) {
            g_proto.rx_bulk_since_grant = 0u;
        }
    }
    if (g_proto.rx_control_since_grant > 0u &&
        (force || g_proto.rx_control_since_grant >= kRxControlGrantThresh)) {
        openplaten::CreditGrant grant{static_cast<uint8_t>(openplaten::CreditLane::Control),
                                      g_proto.rx_control_since_grant};
        if (send_active_message(openplaten::MsgType::CreditGrant, std::nullopt, grant)) {
            g_proto.rx_control_since_grant = 0u;
        }
    }
}

void maybe_replenish_peer_credits(LinkKind link, openplaten::MsgType received_type) noexcept {
    if (link != g_proto.active_link || g_proto.active_link == LinkKind::None ||
        is_credit_exempt(received_type)) {
        return;
    }
    if (lane_for_msg(received_type) == openplaten::CreditLane::Bulk) {
        ++g_proto.rx_bulk_since_grant;
    } else {
        ++g_proto.rx_control_since_grant;
    }
    flush_pending_peer_credits(false);
}

void sync_hardware_backlight() noexcept {
    const bool want_on = g_power_ctrl.is_backlight_on();
    const bool dim_cue = (g_power_ctrl.display_state() == openplaten::DisplayState::DimCue);
    if (g_ui != nullptr) {
        g_ui->set_display_blanked(!want_on);
        g_ui->set_idle_dim_cue(dim_cue);
    }
    if (!g_ioexp_ready.load(std::memory_order_relaxed)) {
        return;
    }
    if constexpr (board::kHasHardwareBacklightPwm) {
        uint8_t eff_pct = 0u;
        if (want_on) {
            const uint8_t active_pct = (g_ui != nullptr) ? g_ui->target_backlight_pct() : 100u;
            eff_pct                  = active_pct;
            if (dim_cue) {
                const uint8_t dim_pct = (g_ui != nullptr) ? g_ui->idle_dim_pct() : 25u;
                eff_pct               = std::min(active_pct, dim_pct);
                if (eff_pct < 1u) {
                    eff_pct = 1u;
                }
            }
        }
        if (eff_pct != g_proto.last_applied_backlight_pct) {
            if (g_io_expander.set_backlight_brightness_pct(eff_pct) == ESP_OK) {
                g_proto.last_applied_backlight_pct = eff_pct;
                g_proto.last_applied_backlight     = (eff_pct > 0u);
            }
        }
    } else {
        if (want_on != g_proto.last_applied_backlight) {
            if (g_io_expander.set_backlight(want_on) == ESP_OK) {
                g_proto.last_applied_backlight = want_on;
            }
        }
    }
}

void apply_display_power_policy(uint64_t now) noexcept {
    openplaten::PowerDisplayConfig cfg = g_power_ctrl.config();
    switch (g_proto.display_sleep_mode) {
        case 1u:  // DimOnly: dim after timeout, never blank or stop RGB panel
            cfg.dim_timeout_ms        = g_proto.configured_dim_s * 1000u;
            cfg.blank_timeout_ms      = 0u;
            cfg.panel_stop_timeout_ms = 0u;
            break;
        case 2u:  // AlwaysOn: never dim, never blank, never stop RGB panel
            cfg.dim_timeout_ms        = 0u;
            cfg.blank_timeout_ms      = 0u;
            cfg.panel_stop_timeout_ms = 0u;
            break;
        case 0u:  // Sleep: dim -> blank -> stop RGB panel
        default:
            cfg.dim_timeout_ms        = g_proto.configured_dim_s * 1000u;
            cfg.blank_timeout_ms      = g_proto.configured_blank_s * 1000u;
            cfg.panel_stop_timeout_ms = g_proto.configured_blank_s * 2000u;
            break;
    }
    g_power_ctrl.update_config(cfg, now);
    ESP_LOGI(kTag,
             "Display power policy updated: mode=%u dim=%lus blank=%lus panel_stop=%lus idle_dim=%u%%",
             static_cast<unsigned>(g_proto.display_sleep_mode),
             static_cast<unsigned long>(cfg.dim_timeout_ms / 1000u),
             static_cast<unsigned long>(cfg.blank_timeout_ms / 1000u),
             static_cast<unsigned long>(cfg.panel_stop_timeout_ms / 1000u),
             static_cast<unsigned>(g_ui != nullptr ? g_ui->idle_dim_pct() : 25u));
}

// ============================================================================
// Improv Wi-Fi Serial RPC Handlers (Active ONLY in Discovery / Provisioning)
// ============================================================================

void send_improv_current_state(openplaten::ImprovState state) noexcept {
    size_t len = 0;
    if (openplaten::encode_improv_current_state(state, g_proto.improv_tx, len) == openplaten::ImprovStatus::Ok) {
        (void)write_usb_raw_bounded(std::span<const uint8_t>(g_proto.improv_tx.data(), len), false);
    }
}

void send_improv_error(openplaten::ImprovError err) noexcept {
    size_t len = 0;
    if (openplaten::encode_improv_error_state(err, g_proto.improv_tx, len) == openplaten::ImprovStatus::Ok) {
        (void)write_usb_raw_bounded(std::span<const uint8_t>(g_proto.improv_tx.data(), len), false);
    }
}

void send_improv_rpc_result(openplaten::ImprovRpcCommand cmd,
                            std::span<const std::string_view> strings) noexcept {
    size_t len = 0;
    if (openplaten::encode_improv_rpc_result(cmd, strings, g_proto.improv_tx, len) == openplaten::ImprovStatus::Ok) {
        (void)write_usb_raw_bounded(std::span<const uint8_t>(g_proto.improv_tx.data(), len), false);
    }
}

[[nodiscard]] bool improv_provisioning_permitted() noexcept {
    return !g_net_config.has_wifi_credentials() ||
           g_physical_improv_armed.load(std::memory_order_acquire);
}

void restore_prior_wifi_if_any() noexcept {
    if (g_proto.improv_had_prev_wifi && g_net_config.has_wifi_credentials()) {
        ESP_LOGI(kTag, "Restoring prior provisioned Wi-Fi STA credentials");
        (void)g_wifi_wss.connect_wifi_sta(g_net_config.wifi_ssid.view(),
                                          g_net_config.wifi_pass.view());
    }
}

void finish_improv_to_discovery() noexcept {
    g_proto.clear_improv_pending();
    g_proto.improv_decoder.reset();
    g_serial_mux.exit_provisioning();
}

void handle_improv_packet(const openplaten::ImprovPacket& pkt, uint64_t now) noexcept {
    if (pkt.type != openplaten::ImprovPacketType::RpcCommand) {
        if (!g_proto.improv_connecting) {
            finish_improv_to_discovery();
        }
        return;
    }

    switch (pkt.command) {
        case openplaten::ImprovRpcCommand::RequestCurrentState: {
            if (g_wifi_wss.has_ip()) {
                send_improv_current_state(openplaten::ImprovState::Provisioned);
                char ip_buf[24]{};
                char url_buf[40]{};
                if (g_wifi_wss.format_ip_str(ip_buf, sizeof(ip_buf))) {
                    std::snprintf(url_buf, sizeof(url_buf), "http://%s", ip_buf);
                    const std::array<std::string_view, 1> urls{url_buf};
                    send_improv_rpc_result(openplaten::ImprovRpcCommand::RequestCurrentState, urls);
                } else {
                    send_improv_rpc_result(openplaten::ImprovRpcCommand::RequestCurrentState, {});
                }
            } else if (g_proto.improv_connecting) {
                send_improv_current_state(openplaten::ImprovState::Provisioning);
            } else {
                send_improv_current_state(openplaten::ImprovState::Ready);
            }
            if (!g_proto.improv_connecting) {
                finish_improv_to_discovery();
            }
            break;
        }
        case openplaten::ImprovRpcCommand::RequestDeviceInfo: {
            const std::array<std::string_view, 4> info = {
                "Platen",
                kFwVersion,
                "ESP32-S3",
                g_device_id.view(),
            };
            send_improv_rpc_result(openplaten::ImprovRpcCommand::RequestDeviceInfo, info);
            if (!g_proto.improv_connecting) {
                finish_improv_to_discovery();
            }
            break;
        }
        case openplaten::ImprovRpcCommand::SendWifiSettings: {
            if (!improv_provisioning_permitted()) {
                ESP_LOGW(kTag, "Rejecting unauthenticated Improv SendWifiSettings (already provisioned)");
                send_improv_error(openplaten::ImprovError::NotAuthorized);
                finish_improv_to_discovery();
                break;
            }
            const std::string_view ssid = pkt.wifi.ssid.view();
            const std::string_view pass = pkt.wifi.password.view();
            ESP_LOGI(kTag, "Improv SendWifiSettings received (ssid_len=%u); testing STA before NVS write",
                     static_cast<unsigned>(ssid.size()));

            // Hold candidate credentials in RAM only — NEVER overwrite NVS until STA gets IP!
            if (!g_proto.improv_pending_ssid.assign(ssid) ||
                !g_proto.improv_pending_pass.assign(pass)) {
                send_improv_error(openplaten::ImprovError::InvalidRpcPacket);
                send_improv_current_state(openplaten::ImprovState::Ready);
                finish_improv_to_discovery();
                break;
            }
            g_proto.improv_had_prev_wifi = g_net_config.has_wifi_credentials();

            send_improv_error(openplaten::ImprovError::NoError);
            send_improv_current_state(openplaten::ImprovState::Provisioning);

            if (g_wifi_wss.connect_wifi_sta(ssid, pass) != ESP_OK) {
                send_improv_error(openplaten::ImprovError::UnableToConnect);
                send_improv_current_state(openplaten::ImprovState::Ready);
                restore_prior_wifi_if_any();
                finish_improv_to_discovery();
                break;
            }

            g_proto.improv_connecting       = true;
            g_proto.improv_connect_start_ms = now;
            break;
        }
        default: {
            send_improv_error(openplaten::ImprovError::UnknownRpcCommand);
            finish_improv_to_discovery();
            break;
        }
    }
}

void tick_improv_provisioning(uint64_t now) noexcept {
    if (!g_proto.improv_connecting) {
        return;
    }
    if (g_wifi_wss.has_ip()) {
        // Persist candidate credentials to NVS ONLY after Wi-Fi STA successfully gets an IP!
        const std::string_view ssid = g_proto.improv_pending_ssid.view();
        const std::string_view pass = g_proto.improv_pending_pass.view();
        if (openplaten::transport::save_wifi_credentials(ssid, pass) != ESP_OK ||
            !g_net_config.wifi_ssid.assign(ssid) ||
            !g_net_config.wifi_pass.assign(pass)) {
            ESP_LOGE(kTag, "Failed to persist validated Improv Wi-Fi credentials to NVS");
            send_improv_error(openplaten::ImprovError::UnknownError);
            send_improv_current_state(openplaten::ImprovState::Ready);
            restore_prior_wifi_if_any();
            finish_improv_to_discovery();
            return;
        }
        g_physical_improv_armed.store(false, std::memory_order_release);

        send_improv_error(openplaten::ImprovError::NoError);
        send_improv_current_state(openplaten::ImprovState::Provisioned);
        char ip_buf[24]{};
        char url_buf[40]{};
        if (g_wifi_wss.format_ip_str(ip_buf, sizeof(ip_buf))) {
            std::snprintf(url_buf, sizeof(url_buf), "http://%s", ip_buf);
            const std::array<std::string_view, 1> urls{url_buf};
            send_improv_rpc_result(openplaten::ImprovRpcCommand::SendWifiSettings, urls);
        } else {
            send_improv_rpc_result(openplaten::ImprovRpcCommand::SendWifiSettings, {});
        }
        ESP_LOGI(kTag, "Improv Wi-Fi provisioning persisted & succeeded (IP=%s); returning to Discovery",
                 ip_buf);
        finish_improv_to_discovery();
        return;
    }

    if (now >= g_proto.improv_connect_start_ms &&
        (now - g_proto.improv_connect_start_ms) >= kImprovConnectTimeoutMs) {
        ESP_LOGW(kTag, "Improv Wi-Fi STA connection timed out; keeping prior NVS credentials");
        send_improv_error(openplaten::ImprovError::UnableToConnect);
        send_improv_current_state(openplaten::ImprovState::Ready);
        restore_prior_wifi_if_any();
        finish_improv_to_discovery();
    }
}

// ============================================================================
// Shared CBOR Frame Handler (Identical Protocol Over USB & Pinned-TLS WSS!)
// ============================================================================

void handle_inbound_cbor_frame(LinkKind link, std::span<const uint8_t> cbor_frame) noexcept {
    if (link == LinkKind::Usb && !g_serial_mux.accepts_binary_frames()) {
        return;
    }

    openplaten::EnvelopeView env{};
    if (openplaten::decode_envelope(cbor_frame, env) != openplaten::CborError::Ok) {
        openplaten::ProtoError err{};
        err.code = static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame);
        (void)err.message.emplace(
            openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("bad envelope"));
        (void)send_message_on_link(link, openplaten::MsgType::Error, std::nullopt, err);
        return;
    }

    const uint64_t now = monotonic_ms();
    if (link == g_proto.active_link && g_proto.active_link != LinkKind::None) {
        g_proto.last_hub_rx_ms = now;
        if (g_power_ctrl.transport_state() == openplaten::TransportState::Suspect) {
            const openplaten::TransportState active_state =
                (link == LinkKind::Usb) ? openplaten::TransportState::ActiveUsb
                                        : openplaten::TransportState::ActiveWifi;
            (void)g_power_ctrl.transition_transport(active_state, now, true);
        }
    }

    const openplaten::MsgType msg_type = env.header.typed();
    switch (msg_type) {
        case openplaten::MsgType::Ping: {
            openplaten::PingPong ping{};
            if (openplaten::decode_payload(env.payload_cbor, ping, 1u) == openplaten::CborError::Ok) {
                (void)send_message_on_link(link, openplaten::MsgType::Pong, env.header.seq, ping);
            }
            break;
        }
        case openplaten::MsgType::Pong: {
            break;
        }
        case openplaten::MsgType::CreditGrant: {
            if (link != g_proto.active_link) break;
            openplaten::CreditGrant grant{};
            if (openplaten::decode_payload(env.payload_cbor, grant, 1u) == openplaten::CborError::Ok) {
                g_credits.grant(static_cast<openplaten::CreditLane>(grant.lane), grant.credits);
            }
            break;
        }
        case openplaten::MsgType::Superseded: {
            if (link == g_proto.active_link && g_proto.active_link != LinkKind::None) {
                drop_active_session(now, "superseded by hub", /*superseded_backoff=*/true);
            }
            break;
        }
        case openplaten::MsgType::AuthChallenge: {
            openplaten::AuthChallenge ch{};
            if (openplaten::decode_payload(env.payload_cbor, ch, 1u) != openplaten::CborError::Ok ||
                ch.protocol_version != openplaten::kProtocolVersion ||
                ch.session_id == 0u ||
                ch.negotiated_caps > 0xFFFFFFFFull) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_message_on_link(link, openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            LinkHandshake& hs = handshake_for(link);
            if (!hs.has_pending_nonce || g_net_config.psk_len < openplaten::kMinPskLen) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_message_on_link(link, openplaten::MsgType::Error, env.header.seq, err);
                break;
            }

            openplaten::HandshakeTranscript transcript{};
            transcript.protocol_version = ch.protocol_version;
            transcript.device_id        = g_device_id.view();
            transcript.hub_id           = ch.hub_id.view();
            transcript.boot_id          = g_boot_id;
            transcript.session_id       = ch.session_id;
            transcript.device_caps      = kDeviceCapabilities;
            transcript.negotiated_caps  = static_cast<uint32_t>(ch.negotiated_caps);
            transcript.device_nonce     = hs.pending_device_nonce;
            transcript.hub_nonce        = ch.hub_nonce;

            const std::span<const uint8_t> psk = g_net_config.psk_span();
            if (!openplaten::verify_transcript_mac(psk, openplaten::kDomainHubTranscript, transcript, ch.hub_mac)) {
                ESP_LOGW(kTag, "AuthChallenge hub_mac verification FAILED on %s",
                         link == LinkKind::Usb ? "USB" : "Wi-Fi");
                hs.clear_pending();
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_message_on_link(link, openplaten::MsgType::Error, env.header.seq, err);
                break;
            }

            openplaten::AuthResponse resp{};
            resp.session_id = ch.session_id;
            if (!openplaten::compute_transcript_mac(psk, openplaten::kDomainDeviceTranscript,
                                             transcript, resp.device_mac)) {
                hs.clear_pending();
                break;
            }

            hs.pending_session    = ch.session_id;
            hs.awaiting_hello_ack = true;
            hs.last_hello_tx_ms   = now;
            (void)send_message_on_link(link, openplaten::MsgType::AuthResponse, env.header.seq, resp);
            break;
        }
        case openplaten::MsgType::HelloAck: {
            openplaten::HelloAck ack{};
            if (openplaten::decode_payload(env.payload_cbor, ack, 1u) != openplaten::CborError::Ok) {
                break;
            }
            LinkHandshake& hs = handshake_for(link);
            if (ack.authenticated &&
                hs.awaiting_hello_ack &&
                ack.session_id != 0u &&
                ack.session_id == hs.pending_session) {
                // Cleanly supersede any prior Wi-Fi session if USB just authenticated!
                if (link == LinkKind::Usb && g_proto.active_link == LinkKind::Wifi) {
                    ESP_LOGI(kTag, "USB authenticated takeover over active Wi-Fi session");
                    g_proto.wifi_hs.clear_pending();
                    g_proto.pending_scene_applied.reset();
                    g_proto.pending_discrete_input.reset();
                    g_proto.pending_overlay_select.reset();
                    if (g_ui != nullptr) {
                        g_ui->notify_dismiss_overlay(std::nullopt);
                    }
                    if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                        g_scene_rx->abort_staging();
                        xSemaphoreGive(g_scene_mutex);
                    }
                    if (xSemaphoreTake(g_asset_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                        g_asset_rx->abort();
                        xSemaphoreGive(g_asset_mutex);
                    }
                    g_wifi_wss.stop_wss_cleanly();
                } else if (link == LinkKind::Wifi && g_proto.active_link == LinkKind::Usb) {
                    // USB always has strict priority over Wi-Fi; ignore late Wi-Fi HelloAck
                    hs.clear_pending();
                    g_wifi_wss.stop_wss_cleanly();
                    break;
                }

                g_proto.active_link            = link;
                g_proto.active_session         = ack.session_id;
                g_proto.input_event_id         = 0;
                g_proto.last_hub_rx_ms         = now;
                g_proto.rx_control_since_grant = 0;
                g_proto.rx_bulk_since_grant    = 0;
                hs.superseded_attempts         = 0;
                hs.backoff_until_ms            = 0;
                hs.clear_pending();

                g_credits.reset(ack.initial_control_credits, ack.initial_bulk_credits);
                if (link == LinkKind::Usb) {
                    if (g_proto.improv_connecting) {
                        restore_prior_wifi_if_any();
                    }
                    g_proto.clear_improv_pending();
                    g_proto.improv_decoder.reset();
                    (void)g_serial_mux.on_authenticated_session();
                    (void)g_power_ctrl.transition_transport(openplaten::TransportState::ActiveUsb, now, true);
                } else {
                    if (!g_proto.improv_connecting) {
                        g_proto.improv_decoder.reset();
                        if (g_serial_mux.mode() == openplaten::SerialMode::Provisioning) {
                            g_serial_mux.exit_provisioning();
                        }
                    }
                    (void)g_power_ctrl.transition_transport(openplaten::TransportState::ActiveWifi, now, true);
                }
                g_hub_hello_verified.store(true, std::memory_order_relaxed);
                notify_ui_transport_status(ack.utc_epoch_secs);
                ESP_LOGI(kTag, "Authenticated %s session established (session_id=%llu)",
                         link == LinkKind::Usb ? "USB" : "Wi-Fi",
                         static_cast<unsigned long long>(ack.session_id));
            } else {
                ESP_LOGW(kTag, "HelloAck rejected or mismatched session_id on %s",
                         link == LinkKind::Usb ? "USB" : "Wi-Fi");
                hs.clear_pending();
            }
            break;
        }
        case openplaten::MsgType::Hello: {
#if OPENPLATEN_PHASE0A_BENCH_RESPONDER
            if (link == LinkKind::Usb) {
                openplaten::Hello hello{};
                if (openplaten::decode_payload(env.payload_cbor, hello, 1u) == openplaten::CborError::Ok) {
                    openplaten::HelloAck ack{};
                    ack.protocol_version        = openplaten::kProtocolVersion;
                    ack.session_id              = g_proto.bench_session_counter++;
                    ack.negotiated_caps         = hello.capabilities;
                    ack.authenticated           = true;
                    ack.initial_control_credits = 16u;
                    ack.initial_bulk_credits    = 8u;
                    ack.utc_epoch_secs          = 0u;

                    g_proto.active_link    = LinkKind::Usb;
                    g_proto.active_session = ack.session_id;
                    g_proto.last_hub_rx_ms = now;
                    g_credits.reset(ack.initial_control_credits, ack.initial_bulk_credits);
                    (void)g_serial_mux.on_authenticated_session();
                    (void)g_power_ctrl.transition_transport(openplaten::TransportState::ActiveUsb, now, true);
                    g_hub_hello_verified.store(true, std::memory_order_relaxed);
                    notify_ui_transport_status(ack.utc_epoch_secs);
                    (void)send_message_on_link(link, openplaten::MsgType::HelloAck, env.header.seq, ack);
                }
            }
#else
            openplaten::HelloAck ack{};
            ack.protocol_version = openplaten::kProtocolVersion;
            ack.authenticated    = false;
            ack.reject_reason =
                openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("pairing_required");
            (void)send_message_on_link(link, openplaten::MsgType::HelloAck, env.header.seq, ack);
#endif
            break;
        }
        case openplaten::MsgType::SceneBegin: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            openplaten::SceneBegin begin{};
            if (openplaten::decode_payload(env.payload_cbor, begin, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            openplaten::SceneResult res = openplaten::SceneResult::InvalidState;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                res = g_scene_rx->on_scene_begin(begin);
                xSemaphoreGive(g_scene_mutex);
            }
            if (res != openplaten::SceneResult::Ok) {
                openplaten::SceneApplied applied{
                    begin.rev, false,
                    openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(openplaten::scene_result_str(res))};
                (void)send_active_message(openplaten::MsgType::SceneApplied, env.header.seq, applied);
            }
            break;
        }
        case openplaten::MsgType::SceneChunk: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            if (openplaten::decode_payload(env.payload_cbor, *g_scene_chunk_rx, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            openplaten::SceneResult res = openplaten::SceneResult::InvalidState;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                res = g_scene_rx->on_scene_chunk(*g_scene_chunk_rx);
                xSemaphoreGive(g_scene_mutex);
            }
            if (res != openplaten::SceneResult::Ok) {
                openplaten::SceneApplied applied{
                    g_scene_chunk_rx->rev, false,
                    openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(openplaten::scene_result_str(res))};
                (void)send_active_message(openplaten::MsgType::SceneApplied, env.header.seq, applied);
            }
            break;
        }
        case openplaten::MsgType::SceneCommit: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            openplaten::SceneCommit commit{};
            if (openplaten::decode_payload(env.payload_cbor, commit, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            openplaten::SceneResult res = openplaten::SceneResult::InvalidState;
            uint64_t active_rev  = 0;
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(100)) == pdTRUE) {
                res        = g_scene_rx->on_scene_commit(commit);
                active_rev = g_scene_rx->active_revision();
                xSemaphoreGive(g_scene_mutex);
            }
            if (res == openplaten::SceneResult::Ok) {
                g_power_ctrl.wake_display(now);
                sync_hardware_backlight();
                if (g_ui != nullptr && g_ui->is_initialized()) {
                    g_ui->notify_render_scene(active_rev);
                } else {
                    g_proto.applied_rev = active_rev;
                    g_scene_applied_once.store(true, std::memory_order_relaxed);
                    openplaten::SceneApplied applied{commit.rev, true, std::nullopt};
                    (void)send_active_message(openplaten::MsgType::SceneApplied, env.header.seq, applied);
                }
            } else {
                ESP_LOGW(kTag, "SceneCommit rev=%llu failed (%s); retained rev=%llu",
                         static_cast<unsigned long long>(commit.rev),
                         openplaten::scene_result_str(res),
                         static_cast<unsigned long long>(active_rev));
                openplaten::SceneApplied applied{
                    commit.rev, false,
                    openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(openplaten::scene_result_str(res))};
                (void)send_active_message(openplaten::MsgType::SceneApplied, env.header.seq, applied);
            }
            break;
        }
        case openplaten::MsgType::WidgetPatch: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            if (openplaten::decode_payload(env.payload_cbor, *g_widget_patch_rx, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            // Capture Hub local clock_time delta and synthetic "__*" system controls
            // even if the active scene does not contain those widget IDs.
            bool power_policy_dirty = false;
            bool backlight_dirty    = false;
            for (const auto& delta : g_widget_patch_rx->deltas) {
                const std::string_view id = delta.widget_id.view();
                if (id == "clock_time" &&
                    delta.label.has_value() && !delta.label->empty()) {
                    if (g_ui != nullptr) {
                        g_ui->notify_clock_text(delta.label->view());
                    }
                } else if (id == "__brightness" && delta.value.has_value()) {
                    const int32_t v   = *delta.value;
                    const uint8_t pct = (v < 10) ? 10u : (v > 100 ? 100u : static_cast<uint8_t>(v));
                    if (g_ui != nullptr) {
                        g_ui->notify_brightness_pct(pct);
                    }
                    backlight_dirty = true;
                } else if (id == "__display_sleep_mode" && delta.value.has_value()) {
                    const int32_t v = *delta.value;
                    if (v >= 0 && v <= 2) {
                        g_proto.display_sleep_mode = static_cast<uint8_t>(v);
                        power_policy_dirty         = true;
                    }
                } else if (id == "__idle_dim_pct" && delta.value.has_value()) {
                    const int32_t v   = *delta.value;
                    const uint8_t pct = (v < 1) ? 1u : (v > 100 ? 100u : static_cast<uint8_t>(v));
                    if (g_ui != nullptr) {
                        g_ui->notify_idle_dim_pct(pct);
                    }
                    backlight_dirty = true;
                } else if (id == "__dim_timeout_s" && delta.value.has_value()) {
                    const int32_t v          = *delta.value;
                    const uint32_t clamped_s = (v < 5) ? 5u : (v > 3600 ? 3600u : static_cast<uint32_t>(v));
                    g_proto.configured_dim_s = clamped_s;
                    power_policy_dirty       = true;
                } else if (id == "__blank_timeout_s" && delta.value.has_value()) {
                    const int32_t v            = *delta.value;
                    const uint32_t clamped_s   = (v < 10) ? 10u : (v > 7200 ? 7200u : static_cast<uint32_t>(v));
                    g_proto.configured_blank_s = clamped_s;
                    power_policy_dirty         = true;
                }
            }
            if (power_policy_dirty) {
                apply_display_power_policy(now);
                sync_hardware_backlight();
            } else if (backlight_dirty) {
                sync_hardware_backlight();
            }
            openplaten::SceneResult res = openplaten::SceneResult::InvalidState;
            uint64_t active_rev  = 0;
            std::optional<uint8_t> switched_tab{};
            if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                res        = g_scene_rx->apply_widget_patch(*g_widget_patch_rx, nullptr, &switched_tab);
                active_rev = g_scene_rx->active_revision();
                xSemaphoreGive(g_scene_mutex);
            }
            if (res == openplaten::SceneResult::Ok) {
                if (g_ui != nullptr) {
                    if (switched_tab.has_value()) {
                        g_power_ctrl.wake_display(now);
                        sync_hardware_backlight();
                        g_ui->notify_switch_tab(*switched_tab);
                    }
                    if (!g_widget_patch_rx->deltas.empty()) {
                        g_ui->notify_dirty_widgets(active_rev);
                    }
                }
            } else if (res == openplaten::SceneResult::StaleRevision) {
                openplaten::ResyncRequired req{active_rev};
                (void)send_active_message(openplaten::MsgType::ResyncRequired, env.header.seq, req);
            }
            break;
        }
        case openplaten::MsgType::OverlayShow: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            if (g_overlay_rx == nullptr) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::Oom),
                                           env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            if (openplaten::decode_payload(env.payload_cbor, *g_overlay_rx, 1u) !=
                openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                           env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            g_power_ctrl.wake_display(now);
            sync_hardware_backlight();
            if (g_ui != nullptr) {
                g_ui->notify_show_overlay(*g_overlay_rx);
            }
            break;
        }
        case openplaten::MsgType::OverlayDismiss: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            openplaten::OverlayDismiss dismiss{};
            if (openplaten::decode_payload(env.payload_cbor, dismiss, 1u) !=
                openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                           env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            if (g_ui != nullptr) {
                if (dismiss.overlay_id.has_value()) {
                    g_ui->notify_dismiss_overlay(dismiss.overlay_id->view());
                } else {
                    g_ui->notify_dismiss_overlay(std::nullopt);
                }
            }
            break;
        }
        case openplaten::MsgType::Toast: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            openplaten::Toast toast{};
            if (openplaten::decode_payload(env.payload_cbor, toast, 1u) == openplaten::CborError::Ok) {
                g_power_ctrl.wake_display(now);
                sync_hardware_backlight();
                if (g_ui != nullptr) {
                    g_ui->notify_toast(toast.message.view(), toast.duration_ms);
                }
            }
            break;
        }
        case openplaten::MsgType::AssetPutStart: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            openplaten::AssetPutStart start{};
            if (openplaten::decode_payload(env.payload_cbor, start, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            uint32_t next_offset = 0;
            openplaten::AssetError res  = openplaten::AssetError::InvalidState;
            if (xSemaphoreTake(g_asset_mutex, pdMS_TO_TICKS(100)) == pdTRUE) {
                res = g_asset_rx->on_put_start(start, next_offset);
                xSemaphoreGive(g_asset_mutex);
            }
            openplaten::AssetAck ack{start.hash16, next_offset, res == openplaten::AssetError::Ok, std::nullopt};
            if (res != openplaten::AssetError::Ok) {
                ack.err = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(
                    openplaten::asset_error_str(res));
            }
            (void)send_active_message(openplaten::MsgType::AssetAck, env.header.seq, ack);
            break;
        }
        case openplaten::MsgType::AssetPutChunk: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            if (openplaten::decode_payload(env.payload_cbor, *g_asset_chunk_rx, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            uint32_t next_offset = 0;
            openplaten::AssetError res  = openplaten::AssetError::InvalidState;
            if (xSemaphoreTake(g_asset_mutex, pdMS_TO_TICKS(100)) == pdTRUE) {
                res = g_asset_rx->on_put_chunk(*g_asset_chunk_rx, next_offset);
                xSemaphoreGive(g_asset_mutex);
            }
            openplaten::AssetAck ack{g_asset_chunk_rx->hash16, next_offset,
                              res == openplaten::AssetError::Ok, std::nullopt};
            if (res != openplaten::AssetError::Ok) {
                ack.err = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(
                    openplaten::asset_error_str(res));
            }
            (void)send_active_message(openplaten::MsgType::AssetAck, env.header.seq, ack);
            break;
        }
        case openplaten::MsgType::AssetPutCommit: {
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) break;
            openplaten::AssetPutCommit commit{};
            if (openplaten::decode_payload(env.payload_cbor, commit, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            uint32_t committed_len = 0u;
            openplaten::AssetError res    = openplaten::AssetError::InvalidState;
            if (xSemaphoreTake(g_asset_mutex, pdMS_TO_TICKS(100)) == pdTRUE) {
                res = g_asset_rx->on_put_commit(commit, committed_len);
                xSemaphoreGive(g_asset_mutex);
            }
            openplaten::AssetAck ack{commit.hash16, committed_len, res == openplaten::AssetError::Ok, std::nullopt};
            if (res != openplaten::AssetError::Ok) {
                ack.err = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(
                    openplaten::asset_error_str(res));
            }
            (void)send_active_message(openplaten::MsgType::AssetAck, env.header.seq, ack);
            // Refresh rendered widgets using authoritative active_revision() (strict lock order:
            // g_asset_mutex is already released before acquiring g_scene_mutex).
            if (res == openplaten::AssetError::Ok) {
                uint64_t active_rev = 0u;
                if (xSemaphoreTake(g_scene_mutex, pdMS_TO_TICKS(50)) == pdTRUE) {
                    active_rev = g_scene_rx->active_revision();
                    xSemaphoreGive(g_scene_mutex);
                }
                if (active_rev > 0u && g_ui != nullptr) {
                    g_ui->notify_dirty_widgets(active_rev);
                }
            }
            break;
        }
        case openplaten::MsgType::EnterBootloader: {
            const bool over_usb = (link == LinkKind::Usb);
            if (link != g_proto.active_link || g_proto.active_link == LinkKind::None) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_message_on_link(link, openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            openplaten::EnterBootloader req{};
            if (openplaten::decode_payload(env.payload_cbor, req, 1u) != openplaten::CborError::Ok ||
                !g_serial_mux.request_bootloader(req.confirm_magic, over_usb, false)) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::Unauth),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            ESP_LOGW(kTag, "Entering ESP32-S3 ROM USB download mode on authorized USB request");
            vTaskDelay(pdMS_TO_TICKS(50));
            REG_SET_BIT(RTC_CNTL_OPTION1_REG, RTC_CNTL_FORCE_DOWNLOAD_BOOT);
            esp_restart();
            break;
        }
        case openplaten::MsgType::ProvisionNet: {
            // Always zeroize PSRAM ProvisionNet secrets AND USB RX SRAM buffers on scope exit
            // regardless of path (including auth/decode/validation failures).
            struct ProvisionResetGuard {
                openplaten::ProvisionNet* ptr = nullptr;
                bool over_usb          = false;
                ~ProvisionResetGuard() noexcept {
                    if (ptr != nullptr) {
                        ptr->reset();
                    }
                    if (over_usb) {
                        g_proto.usb_decoder.secure_zero_buffers();
                        g_proto.scrub_usb_rx_chunk = true;
                    }
                }
            };
            ProvisionResetGuard reset_guard{g_provision_rx, link == LinkKind::Usb};

            // STRICT SECURITY GATE: ProvisionNet is ONLY permitted over an authenticated USB session!
            if (link != LinkKind::Usb ||
                g_proto.active_link != LinkKind::Usb ||
                g_serial_mux.mode() != openplaten::SerialMode::Connected) {
                ESP_LOGW(kTag, "Rejecting ProvisionNet: requires authenticated USB session");
                openplaten::ProtoError err{
                    static_cast<uint32_t>(openplaten::ProtoErrorCode::Unauth),
                    env.header.seq,
                    openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("usb_auth_required")};
                (void)send_message_on_link(link, openplaten::MsgType::Error, env.header.seq, err);
                break;
            }
            if (g_provision_rx == nullptr) {
                openplaten::ProtoError err{static_cast<uint32_t>(openplaten::ProtoErrorCode::Oom),
                                    env.header.seq, std::nullopt};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }

            if (openplaten::decode_payload(env.payload_cbor, *g_provision_rx, 1u) != openplaten::CborError::Ok) {
                openplaten::ProtoError err{
                    static_cast<uint32_t>(openplaten::ProtoErrorCode::BadFrame),
                    env.header.seq,
                    openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("bad provision_net")};
                (void)send_active_message(openplaten::MsgType::Error, env.header.seq, err);
                break;
            }

            auto send_provision_ack = [&](bool ok, const char* err_msg) noexcept {
                openplaten::ProvisionNetAck ack{};
                ack.ok              = ok;
                ack.wifi_configured = g_net_config.has_wifi_credentials();
                ack.wss_configured  = g_net_config.has_hub_wss_config();
                if (err_msg != nullptr && err_msg[0] != '\0') {
                    ack.err = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(err_msg);
                }
                char ip_buf[46]{};
                if (g_wifi_wss.format_ip_str(ip_buf, sizeof(ip_buf))) {
                    ack.wifi_ip.emplace();
                    if (!ack.wifi_ip->assign(ip_buf)) {
                        ack.wifi_ip.reset();
                    }
                }
                (void)send_active_message(openplaten::MsgType::ProvisionNetAck, env.header.seq, ack);
            };

            const openplaten::ProvisionNet& req = *g_provision_rx;
            const bool want_wifi         = req.wifi_ssid.has_value();
            const bool want_wss          = req.hub_wss_url.has_value() || req.hub_cert_pem.has_value();
            const bool want_psk          = req.has_psk;

            // Validate ALL supplied fields BEFORE writing anything to NVS.
            if (req.wifi_pass.has_value() && !want_wifi) {
                send_provision_ack(false, "wifi_pass requires wifi_ssid");
                break;
            }
            if (req.hub_cert_sha256.has_value() && !want_wss) {
                send_provision_ack(false, "hub_cert_sha256 requires hub_cert_pem");
                break;
            }
            if (!want_wifi && !want_wss && !want_psk) {
                send_provision_ack(false, "no provisioning fields supplied");
                break;
            }

            std::string_view eff_url{};
            std::string_view eff_pem{};
            const std::array<uint8_t, 32>* eff_fp = nullptr;
            if (want_wss) {
                eff_url = req.hub_wss_url.has_value() ? req.hub_wss_url->view()
                                                      : g_net_config.hub_wss_url.view();
                eff_pem = req.hub_cert_pem.has_value() ? req.hub_cert_pem->view()
                                                       : g_net_config.hub_cert_pem.view();
                if (eff_url.empty() || !openplaten::transport::is_valid_wss_url(eff_url)) {
                    send_provision_ack(false, "invalid hub_wss_url (wss:// required)");
                    break;
                }
                if (eff_pem.empty() || !openplaten::transport::is_single_cert_pem(eff_pem)) {
                    send_provision_ack(false, "invalid hub_cert_pem");
                    break;
                }
                if (req.hub_cert_sha256.has_value()) {
                    if (openplaten::is_all_zero_32(*req.hub_cert_sha256) ||
                        !openplaten::transport::pem_cert_matches_sha256(eff_pem, *req.hub_cert_sha256)) {
                        send_provision_ack(false, "hub_cert_sha256 mismatch");
                        break;
                    }
                    eff_fp = &(*req.hub_cert_sha256);
                } else if (!req.hub_cert_pem.has_value() && g_net_config.has_cert_sha256) {
                    if (!openplaten::transport::pem_cert_matches_sha256(eff_pem,
                                                                 g_net_config.hub_cert_sha256)) {
                        send_provision_ack(false, "hub_cert_sha256 mismatch");
                        break;
                    }
                    eff_fp = &g_net_config.hub_cert_sha256;
                }
            }

            if (want_psk &&
                (req.psk_len < openplaten::kMinPskLen || req.psk_len > openplaten::transport::kMaxPskLen)) {
                send_provision_ack(false, "invalid psk length");
                break;
            }

            // Persist validated fields to NVS (g_net_config still holds prior values until reload).
            if (want_wss) {
                if (openplaten::transport::save_hub_wss_config(eff_url, eff_pem, eff_fp) != ESP_OK) {
                    ESP_LOGE(kTag, "ProvisionNet: save_hub_wss_config failed");
                    openplaten::transport::load_net_config(g_net_config);
                    send_provision_ack(false, "nvs_save_wss_failed");
                    break;
                }
            }
            if (want_wifi) {
                const std::string_view pass_sv =
                    req.wifi_pass.has_value() ? req.wifi_pass->view() : std::string_view{};
                if (openplaten::transport::save_wifi_credentials(req.wifi_ssid->view(), pass_sv) !=
                    ESP_OK) {
                    ESP_LOGE(kTag, "ProvisionNet: save_wifi_credentials failed");
                    openplaten::transport::load_net_config(g_net_config);
                    send_provision_ack(false, "nvs_save_wifi_failed");
                    break;
                }
            }
            if (want_psk) {
                if (openplaten::transport::save_psk(req.psk_span()) != ESP_OK) {
                    ESP_LOGE(kTag, "ProvisionNet: save_psk failed");
                    openplaten::transport::load_net_config(g_net_config);
                    send_provision_ack(false, "nvs_save_psk_failed");
                    break;
                }
            }

            openplaten::transport::load_net_config(g_net_config);
            if (want_wifi) {
                g_physical_improv_armed.store(false, std::memory_order_release);
                // Associate STA in background (WIFI_STORAGE_RAM); USB session stays uninterrupted.
                (void)g_wifi_wss.connect_wifi_sta(g_net_config.wifi_ssid.view(),
                                                  g_net_config.wifi_pass.view());
            }

            ESP_LOGI(kTag, "ProvisionNet applied over USB (wifi=%s, wss=%s, psk_rotated=%s)",
                     g_net_config.has_wifi_credentials() ? "yes" : "no",
                     g_net_config.has_hub_wss_config() ? "yes" : "no",
                     want_psk ? "yes" : "no");
            send_provision_ack(true, nullptr);
            if (g_ui != nullptr) {
                g_ui->notify_toast("Wi-Fi & WSS Configured!", 3000u);
            }
            break;
        }
        default:
            break;
    }

    maybe_replenish_peer_credits(link, msg_type);
}

void process_usb_rx_bytes(std::span<const uint8_t> bytes, uint64_t now) noexcept {
    openplaten::ImprovPacket improv_pkt{};
    std::span<const uint8_t> cobs_payload{};

    for (uint8_t b : bytes) {
        // STRICT INVARIANT (ARCHITECTURE.md §4.2):
        // Re-check SerialMode::Connected on EVERY byte so bytes immediately following
        // HelloAck inside the same 256-byte read chunk NEVER reach improv_decoder!
        // Also gate Improv strictly to unprovisioned first-boot OR explicit physical confirmation
        // (and never while actively connected over Wi-Fi with existing credentials).
        const bool allow_improv =
            (g_serial_mux.mode() != openplaten::SerialMode::Connected) &&
            (g_proto.active_link != LinkKind::Wifi || !g_net_config.has_wifi_credentials()) &&
            improv_provisioning_permitted();

        if (!allow_improv) {
            if (g_serial_mux.accepts_binary_frames() &&
                g_proto.usb_decoder.feed_byte(b, cobs_payload) == openplaten::UsbDecodeEvent::FrameReady) {
                handle_inbound_cbor_frame(LinkKind::Usb, cobs_payload);
            }
            continue;
        }

        const auto ev = g_proto.improv_decoder.feed_byte(b, improv_pkt);
        if (g_proto.improv_decoder.in_frame() && g_serial_mux.mode() == openplaten::SerialMode::Discovery) {
            (void)g_serial_mux.enter_provisioning(now, improv_provisioning_permitted());
        }

        if (ev == openplaten::ImprovDecodeEvent::PacketReady) {
            g_proto.usb_decoder.reset();
            handle_improv_packet(improv_pkt, now);
            improv_pkt.reset();
            continue;
        }
        if (ev == openplaten::ImprovDecodeEvent::HeaderError) {
            if (g_serial_mux.mode() == openplaten::SerialMode::Provisioning && !g_proto.improv_connecting) {
                finish_improv_to_discovery();
            }
            continue;
        }
        if (ev == openplaten::ImprovDecodeEvent::ChecksumError ||
            ev == openplaten::ImprovDecodeEvent::PayloadError) {
            if (g_serial_mux.mode() == openplaten::SerialMode::Provisioning) {
                send_improv_error(openplaten::ImprovError::InvalidRpcPacket);
                if (!g_proto.improv_connecting) {
                    finish_improv_to_discovery();
                }
            }
            continue;
        }

        if (!g_proto.improv_decoder.in_frame() && g_serial_mux.accepts_binary_frames()) {
            if (g_proto.usb_decoder.feed_byte(b, cobs_payload) == openplaten::UsbDecodeEvent::FrameReady) {
                handle_inbound_cbor_frame(LinkKind::Usb, cobs_payload);
            }
        }
    }
}

void transport_protocol_task(void* /*arg*/) {
    constexpr size_t kUsjRingSize = 9216u;
    static_assert(kUsjRingSize >= 2u * openplaten::kMaxWireUsbFrame,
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
    ESP_LOGI(kTag, "Unified USB + Wi-Fi WSS + Improv protocol task active on Core %d (USJ=%u B)",
             xPortGetCoreID(), static_cast<unsigned>(kUsjRingSize));

    uint64_t last_telemetry_ms     = monotonic_ms();
    uint64_t last_credit_flush_ms  = last_telemetry_ms;
    uint64_t last_power_poll_ms    = 0u;
    bool power_ui_synced        = false;
    bool last_power_usb         = false;

    while (true) {
        const int n = usb_serial_jtag_read_bytes(
            g_proto.usb_rx_chunk.data(),
            g_proto.usb_rx_chunk.size(),
            pdMS_TO_TICKS(20));

        const uint64_t now       = monotonic_ms();
        const bool usb_connected = usb_serial_jtag_is_connected();
        const bool wifi_has_ip   = g_wifi_wss.has_ip();

        if (usb_connected) {
            if (g_proto.usb_seen_since_ms == 0u) {
                g_proto.usb_seen_since_ms = now;
            }
        } else {
            g_proto.usb_seen_since_ms = 0u;
            g_proto.usb_hs.clear_pending();
        }

        if (g_ui != nullptr) {
            if (const uint64_t touch_ts = g_ui->take_last_touch_ms(); touch_ts > 0u) {
                (void)g_power_ctrl.on_touch_activity(touch_ts);
            }
        }

        g_power_ctrl.tick(now);
        g_power_ctrl.set_usb_bus_active(usb_connected);
        if (!power_ui_synced ||
            usb_connected != last_power_usb ||
            (now >= last_power_poll_ms && (now - last_power_poll_ms) >= 5000u)) {
            power_ui_synced    = true;
            last_power_usb     = usb_connected;
            last_power_poll_ms = now;
            sync_ui_power_state(g_power_source.sample(now));
        }
        const auto prev_serial_mode = g_serial_mux.mode();
        g_serial_mux.tick(now);
        if (prev_serial_mode == openplaten::SerialMode::Provisioning &&
            g_serial_mux.mode() != openplaten::SerialMode::Provisioning) {
            if (g_proto.improv_connecting) {
                restore_prior_wifi_if_any();
            }
            g_proto.clear_improv_pending();
            g_proto.improv_decoder.reset();
        }
        sync_hardware_backlight();

        if (g_proto.active_link == LinkKind::None &&
            (usb_connected != g_proto.last_notified_usb ||
             wifi_has_ip != g_proto.last_notified_wifi)) {
            g_proto.last_notified_usb  = usb_connected;
            g_proto.last_notified_wifi = wifi_has_ip;
            notify_ui_transport_status(0u);
        }

        // 1. Process USB-Serial-JTAG bytes (Improv in Discovery/Provisioning; COBS+CBOR in Discovery/Connected)
        if (n > 0) {
            process_usb_rx_bytes(
                std::span<const uint8_t>(g_proto.usb_rx_chunk.data(), static_cast<size_t>(n)),
                now);
            if (g_proto.scrub_usb_rx_chunk) {
                g_proto.scrub_usb_rx_chunk = false;
                openplaten::secure_zero(g_proto.usb_rx_chunk.data(), g_proto.usb_rx_chunk.size());
            }
        }

        // 2. Tick Improv STA connect completion/timeout
        tick_improv_provisioning(now);

        // 3. Transport arbitration: USB has priority; bring up WSS when USB is absent or
        //    hasn't authenticated within kUsbPriorityGraceMs (dumb charger / Wi-Fi-only desk mode).
        //    Never drop an active Wi-Fi session just because USB was plugged into a PC without Hub!
        const bool usb_grace_active =
            (g_proto.active_link != LinkKind::Wifi) &&
            usb_connected &&
            g_proto.usb_seen_since_ms > 0u &&
            now >= g_proto.usb_seen_since_ms &&
            (now - g_proto.usb_seen_since_ms) < kUsbPriorityGraceMs;
        const bool want_wss =
            (g_proto.active_link != LinkKind::Usb) &&
            !g_proto.improv_connecting &&
            !usb_grace_active &&
            wifi_has_ip &&
            g_net_config.has_hub_wss_config() &&
            now >= g_proto.wifi_hs.backoff_until_ms;

        g_wifi_wss.tick(now, want_wss, g_power_ctrl.recommended_wifi_ps());

        if (g_wifi_wss.take_wss_just_connected()) {
            g_proto.wifi_hs.clear_pending();
            g_proto.wifi_hs.has_sent_first_hello = false;
            initiate_hello_on_link(LinkKind::Wifi, monotonic_ms());
        }
        if (g_wifi_wss.take_wss_just_disconnected()) {
            g_proto.wifi_hs.clear_pending();
            if (g_proto.active_link == LinkKind::Wifi) {
                drop_active_session(monotonic_ms(), "wss disconnected");
            }
        }

        // 4. Drain inbound binary CBOR frames from pinned-TLS WSS (identical protocol handler!)
        std::span<const uint8_t> ws_frame{};
        uint8_t ws_slot = 0xFFu;
        while (g_wifi_wss.poll_rx_frame(ws_frame, ws_slot)) {
            handle_inbound_cbor_frame(LinkKind::Wifi, ws_frame);
            g_wifi_wss.release_rx_slot(ws_slot);
        }

        // 5. Drain Core 1 LVGL scene render completions -> send SceneApplied + satisfy OTA gate!
        openplaten::ui::SceneRenderResult render_res{};
        while (g_ui != nullptr && g_ui->poll_render_done(render_res)) {
            if (render_res.ok) {
                g_proto.applied_rev = render_res.rev;
                g_scene_applied_once.store(true, std::memory_order_relaxed);
                ESP_LOGI(kTag, "LVGL rendered scene rev=%llu; queuing SceneApplied",
                         static_cast<unsigned long long>(render_res.rev));
            }
            g_proto.pending_scene_applied = render_res;
        }

        if (g_proto.pending_scene_applied.has_value() && g_proto.active_link != LinkKind::None) {
            const auto& pending = *g_proto.pending_scene_applied;
            openplaten::SceneApplied applied{pending.rev, pending.ok, std::nullopt};
            if (!pending.ok) {
                applied.err = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(
                    "lvgl_render_failed");
            }
            if (send_active_message(openplaten::MsgType::SceneApplied, std::nullopt, applied)) {
                g_proto.pending_scene_applied.reset();
            }
        }

        // 6. Drain Core 1 LVGL touch InputEvents -> send over active transport (USB or Wi-Fi).
        //    Retry any stashed discrete event (Press/Release/LongPress/SliderEnd) first so a
        //    transient 0-credit window or truncated USB write NEVER silently drops Release/SliderEnd!
        if (g_proto.pending_discrete_input.has_value() && g_proto.active_link != LinkKind::None) {
            if (send_active_message(openplaten::MsgType::InputEvent, std::nullopt,
                                    *g_proto.pending_discrete_input)) {
                g_proto.pending_discrete_input.reset();
            }
        }

        if (!g_proto.pending_discrete_input.has_value()) {
            openplaten::ui::UiInputItem ui_ev{};
            while (g_ui != nullptr && g_ui->poll_input_event(ui_ev)) {
                if (g_proto.active_link == LinkKind::None) {
                    continue;
                }
                if (ui_ev.kind == openplaten::InputKind::SliderMove &&
                    g_credits.available(openplaten::CreditLane::Control) <= 4u) {
                    continue;
                }
                openplaten::InputEvent ev{};
                ev.event_id       = ++g_proto.input_event_id;
                ev.scene_revision = ui_ev.scene_rev;
                (void)ev.widget_id.assign(ui_ev.widget_id);
                ev.kind = ui_ev.kind;
                if (ui_ev.has_value) {
                    ev.value = ui_ev.value;
                }
                if (!send_active_message(openplaten::MsgType::InputEvent, std::nullopt, ev)) {
                    if (ui_ev.kind != openplaten::InputKind::SliderMove) {
                        g_proto.pending_discrete_input = ev;
                        break;  // Preserve strict event ordering until retried on next tick
                    }
                }
            }
        }

        // 6b. Drain Core 1 LVGL picker OverlaySelect events -> send over active transport.
        if (g_proto.pending_overlay_select.has_value() && g_proto.active_link != LinkKind::None) {
            if (send_active_message(openplaten::MsgType::OverlaySelect, std::nullopt,
                                    *g_proto.pending_overlay_select)) {
                g_proto.pending_overlay_select.reset();
            }
        }

        if (!g_proto.pending_overlay_select.has_value()) {
            openplaten::OverlaySelect sel{};
            while (g_ui != nullptr && g_ui->poll_overlay_select(sel)) {
                if (g_proto.active_link == LinkKind::None) {
                    continue;
                }
                if (!send_active_message(openplaten::MsgType::OverlaySelect, std::nullopt, sel)) {
                    g_proto.pending_overlay_select = sel;
                    break;
                }
            }
        }

        // 7. Resample monotonic clock after RX handlers for safe unsigned elapsed math
        const uint64_t now_post_rx = monotonic_ms();

        // USB Discovery probing (runs both when offline AND while on Wi-Fi so USB can take over!)
        if (g_proto.active_link != LinkKind::Usb &&
            g_serial_mux.mode() == openplaten::SerialMode::Discovery &&
            usb_connected &&
            now_post_rx >= g_proto.usb_hs.backoff_until_ms &&
            (!g_proto.usb_hs.has_sent_first_hello ||
             (now_post_rx >= g_proto.usb_hs.last_hello_tx_ms &&
              (now_post_rx - g_proto.usb_hs.last_hello_tx_ms) >= kHelloRetryIntervalMs))) {
            initiate_hello_on_link(LinkKind::Usb, now_post_rx);
        }

        // Wi-Fi WSS Hello retry while WSS socket is connected but not yet authenticated
        if (g_proto.active_link == LinkKind::None &&
            g_wifi_wss.is_wss_connected() &&
            now_post_rx >= g_proto.wifi_hs.backoff_until_ms &&
            (!g_proto.wifi_hs.has_sent_first_hello ||
             (now_post_rx >= g_proto.wifi_hs.last_hello_tx_ms &&
              (now_post_rx - g_proto.wifi_hs.last_hello_tx_ms) >= kHelloRetryIntervalMs))) {
            initiate_hello_on_link(LinkKind::Wifi, now_post_rx);
        }

        // 8. Active session liveness supervision (USB or Wi-Fi)
        if (g_proto.active_link != LinkKind::None) {
            const uint64_t silent_ms =
                (now_post_rx >= g_proto.last_hub_rx_ms)
                    ? (now_post_rx - g_proto.last_hub_rx_ms)
                    : 0u;
            const bool link_physically_up =
                (g_proto.active_link == LinkKind::Usb) ? usb_connected
                                                       : g_wifi_wss.is_wss_connected();

            if (!link_physically_up || silent_ms >= kLivenessDisconnectMs) {
                drop_active_session(now_post_rx,
                                    link_physically_up ? "liveness timeout" : "link lost");
            } else if (silent_ms >= kLivenessSuspectMs) {
                if (g_power_ctrl.transport_state() == openplaten::TransportState::ActiveUsb ||
                    g_power_ctrl.transport_state() == openplaten::TransportState::ActiveWifi) {
                    (void)g_power_ctrl.transition_transport(
                        openplaten::TransportState::Suspect, now_post_rx, true);
                }
                if (now_post_rx >= g_proto.last_ping_tx_ms &&
                    (now_post_rx - g_proto.last_ping_tx_ms) >= 2000u) {
                    g_proto.last_ping_tx_ms = now_post_rx;
                    (void)send_active_message(openplaten::MsgType::Ping, std::nullopt,
                                              openplaten::PingPong{now_post_rx});
                }
            }
        }

        // 8b. Periodically flush any pending/retried peer CreditGrants so transient USB/WSS
        //     TX stalls or partial (<threshold) credit remainders can never deadlock the Hub.
        if (g_proto.active_link != LinkKind::None) {
            const bool overdue_retry =
                (g_proto.rx_control_since_grant >= kRxControlGrantThresh) ||
                (g_proto.rx_bulk_since_grant >= kRxBulkGrantThresh);
            if (overdue_retry ||
                (now_post_rx >= last_credit_flush_ms &&
                 (now_post_rx - last_credit_flush_ms) >= 2000u)) {
                last_credit_flush_ms = now_post_rx;
                flush_pending_peer_credits(!overdue_retry);
            }
        }

        // 9. Periodic telemetry every 5 s while connected (populates live Wi-Fi RSSI!)
        if (g_proto.active_link != LinkKind::None &&
            now_post_rx >= last_telemetry_ms &&
            (now_post_rx - last_telemetry_ms) >= 5000u) {
            last_telemetry_ms  = now_post_rx;
            last_power_poll_ms = now_post_rx;
            openplaten::Telemetry tel{};
            tel.power = g_power_source.sample(now_post_rx);
            sync_ui_power_state(tel.power);
            if (const auto rssi = g_wifi_wss.sample_rssi_dbm(); rssi.has_value()) {
                tel.wifi_rssi_dbm = static_cast<int32_t>(*rssi);
            }
            tel.free_internal_sram_bytes = static_cast<uint32_t>(heap_caps_get_free_size(MALLOC_CAP_INTERNAL));
            tel.largest_dma_block_bytes  = static_cast<uint32_t>(
                heap_caps_get_largest_free_block(MALLOC_CAP_DMA | MALLOC_CAP_INTERNAL));
            tel.free_psram_bytes         = static_cast<uint32_t>(heap_caps_get_free_size(MALLOC_CAP_SPIRAM));
            tel.active_transport         = g_power_ctrl.telemetry_transport_code();
            tel.display_state            = g_power_ctrl.telemetry_display_code();
            tel.rgb_underrun_count       = g_display.underrun_count();
            tel.uptime_ms                = now_post_rx;
            (void)send_active_message(openplaten::MsgType::Telemetry, std::nullopt, tel);
        }
    }
}

}  // namespace

extern "C" void app_main(void) {
    ESP_LOGI(kTag,
             "OpenPlaten firmware %s booting [board=%s %ux%u] (ESP-IDF %s, Phase0A_Verified=%s)",
             kFwVersion,
             board::kBoardName,
             static_cast<unsigned>(board::kLcdHRes),
             static_cast<unsigned>(board::kLcdVRes),
             esp_get_idf_version(),
             board::kHardwareVerifiedPhase0A ? "YES" : "NO-REFERENCE-PROFILE");

    // 1. NVS init + identity & network/pairing config load
    esp_err_t err = nvs_flash_init();
    if (err == ESP_ERR_NVS_NO_FREE_PAGES || err == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_ERROR_CHECK(nvs_flash_erase());
        err = nvs_flash_init();
    }
    ESP_ERROR_CHECK(err);

    init_device_identity();
    openplaten::transport::load_net_config(g_net_config);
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

    // 4. Single-owner I/O expander (CH422G on LCD-5/5B, CH32V003 on LCD-7B: SD_CS=1, LCD_BL=0, USB_SEL=0)
    const bool ioexp_ok = (g_io_expander.init(i2c_bus) == ESP_OK);
    g_ioexp_ready.store(ioexp_ok, std::memory_order_relaxed);

    // 4B. Auto-detect optional battery sensor once at boot:
    //     safe I2C fuel gauges (0x55 BQ27441, 0x0B LC709203F — never 0x20..0x3F!),
    //     CH32V003 onboard battery ADC (LCD-7B @ 0x24 reg 0x06),
    //     or opt-in CONFIG_OPENPLATEN_BAT_ADC_GPIO divider, else honest PowerStateOnlySource.
    g_power_source.init(i2c_bus, &g_io_expander);

    // 5. Phase 0A whitelisted I2C probe (disabled by default for ~1.5s fast boot;
    //    enable -DOPENPLATEN_PHASE0A_I2C_PROBE=1 for initial board bring-up scans)
#if OPENPLATEN_PHASE0A_I2C_PROBE
    run_phase0a_i2c_probe(i2c_bus);
#endif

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
    openplaten::hal::DisplayRgbConfig disp_cfg{};
    disp_cfg.pclk_hz     = openplaten::hal::kConfiguredLcdPclkHz;
    disp_cfg.pinned_core = board::kCoreDisplayUi;
    const bool display_ok = (g_display.init_pinned(disp_cfg) == ESP_OK);

    // 8. Start LVGL 9.3 interactive scene renderer on Core 1 + attach GT911 touch & asset cache
    bool lvgl_ok = false;
    if (display_ok) {
#if !OPENPLATEN_PHASE0B_STRESS_ENABLE
        lvgl_ok = (g_ui != nullptr &&
                   g_ui->init(&g_display,
                              touch_ok ? g_touch.handle() : nullptr,
                              g_scene_rx,
                              g_scene_mutex,
                              g_asset_cache,
                              g_asset_mutex,
                              g_device_id.view()) == ESP_OK);
#else
        (void)g_display.render_test_pattern(0u, 0u);
        lvgl_ok = true;
#endif
        if (ioexp_ok) {
            (void)g_io_expander.set_backlight(true);
            g_proto.last_applied_backlight     = true;
            g_proto.last_applied_backlight_pct = 100u;
        }
    }
    log_heap_report("post-rgb-lvgl");

    // 9. Initialize Wi-Fi STA + Pinned-TLS WSS manager (strictly WIFI_STORAGE_RAM)
    if (g_wifi_wss.init(&g_net_config) != ESP_OK) {
        ESP_LOGW(kTag, "Wi-Fi WSS manager init degraded (USB transport still available)");
    }
    log_heap_report("post-wifi-init");

    // 10. Start unified Core 0 USB + Wi-Fi WSS + Improv protocol task (10 KiB stack)
    xTaskCreatePinnedToCore(
        &transport_protocol_task,
        "platen_xport",
        10240,
        nullptr,
        5,
        nullptr,
        board::kCoreNetworkUsb);

    // 11. Verified OTA rollback cancellation gate:
    //     Production requires: display_ok && lvgl_ok && touch_ok && verified Hub HelloAck && first SceneApplied.
#if OPENPLATEN_PHASE0A_ALLOW_LOCAL_OTA_CONFIRM
    maybe_confirm_ota_valid(display_ok && lvgl_ok, touch_ok, display_ok && lvgl_ok && touch_ok);
#endif

    // 12. Main supervision loop (+ optional Phase 0B continuous RGB stress test)
    uint32_t tick_count = 0;
    while (true) {
#if OPENPLATEN_PHASE0B_STRESS_ENABLE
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
