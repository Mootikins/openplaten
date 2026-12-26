#include "transport/wifi_wss.hpp"

#include <cstdio>
#include <cstring>

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_wifi.h"
#include "freertos/task.h"

#include "board_profile.hpp"
#include "openplaten/auth.hpp"

namespace openplaten::transport {

namespace {

constexpr const char* kTag = "openplaten_wifi_wss";

}  // namespace

esp_err_t WifiWssManager::init(const NetConfig* config) noexcept {
    if (config == nullptr) {
        return ESP_ERR_INVALID_ARG;
    }
    if (initialized_) {
        return ESP_OK;
    }
    config_ = config;

    // 1. Allocate PSRAM RX frame slots + fragment reassembly staging buffer (~116 KiB total in PSRAM)
    rx_slots_buf_ = static_cast<uint8_t*>(
        heap_caps_aligned_alloc(4u, kRxSlotCount * openplaten::kMaxCborPayload, MALLOC_CAP_SPIRAM));
    rx_staging_buf_ = static_cast<uint8_t*>(
        heap_caps_aligned_alloc(4u, openplaten::kMaxCborPayload, MALLOC_CAP_SPIRAM));
    free_slots_q_   = xQueueCreate(kRxSlotCount, sizeof(uint8_t));
    ready_frames_q_ = xQueueCreate(kRxSlotCount, sizeof(RxFrameDesc));
    cleanup_q_      = xQueueCreateStatic(
        kCleanupQueueLen,
        sizeof(esp_websocket_client_handle_t),
        cleanup_q_storage_,
        &cleanup_q_struct_);

    if (rx_slots_buf_ == nullptr || rx_staging_buf_ == nullptr ||
        free_slots_q_ == nullptr || ready_frames_q_ == nullptr || cleanup_q_ == nullptr) {
        ESP_LOGE(kTag, "Failed to allocate PSRAM WSS RX buffers/queues");
        return ESP_ERR_NO_MEM;
    }

    rx_reassembler_ = WsBinaryReassembler(std::span<uint8_t>(rx_staging_buf_, openplaten::kMaxCborPayload));
    for (uint8_t i = 0; i < kRxSlotCount; ++i) {
        (void)xQueueSend(free_slots_q_, &i, 0);
    }

    // 2. Start low-priority Core 0 WSS teardown worker so stop/destroy never blocks protocol task
    if (xTaskCreatePinnedToCore(
            &WifiWssManager::ws_cleanup_task,
            "ws_cleanup",
            4096,
            this,
            2,
            nullptr,
            openplaten::board::active::kCoreNetworkUsb) != pdPASS) {
        ESP_LOGE(kTag, "Failed to create ws_cleanup worker task");
        return ESP_ERR_NO_MEM;
    }

    // 3. Initialize TCP/IP netif & default event loop
    esp_err_t err = esp_netif_init();
    if (err != ESP_OK && err != ESP_ERR_INVALID_STATE) {
        ESP_LOGE(kTag, "esp_netif_init failed: %s", esp_err_to_name(err));
        return err;
    }

    err = esp_event_loop_create_default();
    if (err != ESP_OK && err != ESP_ERR_INVALID_STATE) {
        ESP_LOGE(kTag, "esp_event_loop_create_default failed: %s", esp_err_to_name(err));
        return err;
    }

    sta_netif_ = esp_netif_create_default_wifi_sta();
    if (sta_netif_ == nullptr) {
        ESP_LOGE(kTag, "esp_netif_create_default_wifi_sta returned NULL");
        return ESP_ERR_NO_MEM;
    }

    // 4. Initialize Wi-Fi driver with RAM-ONLY storage (NEVER writes NVS silently!)
    wifi_init_config_t wifi_cfg = WIFI_INIT_CONFIG_DEFAULT();
    err                         = esp_wifi_init(&wifi_cfg);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_wifi_init failed: %s", esp_err_to_name(err));
        return err;
    }

    err = esp_wifi_set_storage(WIFI_STORAGE_RAM);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_wifi_set_storage(WIFI_STORAGE_RAM) failed: %s", esp_err_to_name(err));
        return err;
    }

    err = esp_wifi_set_mode(WIFI_MODE_STA);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_wifi_set_mode(WIFI_MODE_STA) failed: %s", esp_err_to_name(err));
        return err;
    }

    // 5. Register Wi-Fi & IP event handlers
    err = esp_event_handler_instance_register(
        WIFI_EVENT, ESP_EVENT_ANY_ID, &WifiWssManager::wifi_event_handler, this, &wifi_ev_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "WIFI_EVENT handler registration failed: %s", esp_err_to_name(err));
        return err;
    }

    err = esp_event_handler_instance_register(
        IP_EVENT, IP_EVENT_STA_GOT_IP, &WifiWssManager::ip_event_handler, this, &ip_ev_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "IP_EVENT handler registration failed: %s", esp_err_to_name(err));
        return err;
    }

    initialized_ = true;
    ESP_LOGI(kTag, "Wi-Fi STA initialized (WIFI_STORAGE_RAM enforced; WSS RX pool=%u B PSRAM)",
             static_cast<unsigned>((kRxSlotCount + 1u) * openplaten::kMaxCborPayload));

    // 6. If Wi-Fi credentials are already provisioned, configure & start STA immediately
    if (config_->has_wifi_credentials()) {
        (void)connect_wifi_sta(config_->wifi_ssid.view(), config_->wifi_pass.view());
    }
    return ESP_OK;
}

void WifiWssManager::ws_cleanup_task(void* arg) {
    auto* self = static_cast<WifiWssManager*>(arg);
    if (self == nullptr) {
        vTaskDelete(nullptr);
        return;
    }
    esp_websocket_client_handle_t handle = nullptr;
    while (true) {
        if (xQueueReceive(self->cleanup_q_, &handle, portMAX_DELAY) == pdTRUE) {
            if (handle != nullptr) {
                (void)esp_websocket_client_stop(handle);
                (void)esp_websocket_client_destroy(handle);
            }
            self->pending_cleanups_.fetch_sub(1u, std::memory_order_acq_rel);
        }
    }
}

esp_err_t WifiWssManager::connect_wifi_sta(std::string_view ssid,
                                           std::string_view password) noexcept {
    if (!initialized_ || ssid.empty() || ssid.size() > kMaxWifiSsidLen ||
        password.size() > kMaxWifiPassLen) {
        return ESP_ERR_INVALID_ARG;
    }

    wifi_config_t sta_cfg{};
    std::memcpy(sta_cfg.sta.ssid, ssid.data(), ssid.size());
    if (!password.empty()) {
        std::memcpy(sta_cfg.sta.password, password.data(), password.size());
        sta_cfg.sta.threshold.authmode = WIFI_AUTH_WPA2_PSK;
    } else {
        sta_cfg.sta.threshold.authmode = WIFI_AUTH_OPEN;
    }
    sta_cfg.sta.pmf_cfg.capable  = true;
    sta_cfg.sta.pmf_cfg.required = false;

    const bool was_started = wifi_started_.load(std::memory_order_acquire);
    if (was_started && sta_associated_.load(std::memory_order_acquire)) {
        // Mark disconnect as intentional so stale WIFI_EVENT_STA_DISCONNECTED never races with reconnect
        intentional_wifi_disconnect_.store(true, std::memory_order_release);
        (void)esp_wifi_disconnect();
    }

    esp_err_t err = esp_wifi_set_config(WIFI_IF_STA, &sta_cfg);
    openplaten::secure_zero(&sta_cfg, sizeof(sta_cfg));  // Zeroize passphrase from stack immediately
    if (err != ESP_OK) {
        intentional_wifi_disconnect_.store(false, std::memory_order_release);
        ESP_LOGE(kTag, "esp_wifi_set_config failed: %s", esp_err_to_name(err));
        return err;
    }

    wifi_configured_.store(true, std::memory_order_release);
    sta_associated_.store(false, std::memory_order_release);
    has_ip_.store(false, std::memory_order_release);
    ip_addr_u32_.store(0u, std::memory_order_release);
    wifi_reconnect_attempts_ = 0u;
    next_wifi_connect_ms_    = 0u;
    wifi_reconnect_needed_.store(false, std::memory_order_release);

    if (!was_started) {
        err = esp_wifi_start();
        if (err != ESP_OK) {
            ESP_LOGE(kTag, "esp_wifi_start failed: %s", esp_err_to_name(err));
            return err;
        }
        // WIFI_EVENT_STA_START will call esp_wifi_connect()
    } else {
        err = esp_wifi_connect();
        if (err != ESP_OK) {
            ESP_LOGW(kTag, "esp_wifi_connect returned %s; will retry with backoff",
                     esp_err_to_name(err));
            wifi_reconnect_needed_.store(true, std::memory_order_release);
        }
    }

    ESP_LOGI(kTag, "Wi-Fi STA connecting (RAM storage only)");
    return ESP_OK;
}

void WifiWssManager::wifi_event_handler(void* arg,
                                        esp_event_base_t /*event_base*/,
                                        int32_t event_id,
                                        void* event_data) {
    auto* self = static_cast<WifiWssManager*>(arg);
    if (self != nullptr) {
        self->on_wifi_event(event_id, event_data);
    }
}

void WifiWssManager::ip_event_handler(void* arg,
                                      esp_event_base_t /*event_base*/,
                                      int32_t event_id,
                                      void* event_data) {
    auto* self = static_cast<WifiWssManager*>(arg);
    if (self != nullptr) {
        self->on_ip_event(event_id, event_data);
    }
}

void WifiWssManager::ws_event_handler(void* arg,
                                      esp_event_base_t /*event_base*/,
                                      int32_t event_id,
                                      void* event_data) {
    auto* self = static_cast<WifiWssManager*>(arg);
    if (self != nullptr) {
        self->on_ws_event(event_id, static_cast<const esp_websocket_event_data_t*>(event_data));
    }
}

void WifiWssManager::on_wifi_event(int32_t event_id, void* event_data) noexcept {
    switch (event_id) {
        case WIFI_EVENT_STA_START:
            wifi_started_.store(true, std::memory_order_release);
            if (wifi_configured_.load(std::memory_order_acquire)) {
                (void)esp_wifi_connect();
            }
            break;
        case WIFI_EVENT_STA_STOP:
            wifi_started_.store(false, std::memory_order_release);
            sta_associated_.store(false, std::memory_order_release);
            has_ip_.store(false, std::memory_order_release);
            ip_addr_u32_.store(0u, std::memory_order_release);
            intentional_wifi_disconnect_.store(false, std::memory_order_release);
            break;
        case WIFI_EVENT_STA_CONNECTED:
            intentional_wifi_disconnect_.store(false, std::memory_order_release);
            sta_associated_.store(true, std::memory_order_release);
            wifi_reconnect_needed_.store(false, std::memory_order_release);
            ESP_LOGI(kTag, "Wi-Fi STA associated with AP");
            break;
        case WIFI_EVENT_STA_DISCONNECTED: {
            const auto* dis = static_cast<const wifi_event_sta_disconnected_t*>(event_data);
            sta_associated_.store(false, std::memory_order_release);
            has_ip_.store(false, std::memory_order_release);
            ip_addr_u32_.store(0u, std::memory_order_release);
            if (intentional_wifi_disconnect_.exchange(false, std::memory_order_acq_rel)) {
                ESP_LOGI(kTag, "Ignoring expected STA disconnect during credential switch");
                break;
            }
            if (wifi_configured_.load(std::memory_order_acquire)) {
                wifi_reconnect_needed_.store(true, std::memory_order_release);
            }
            ESP_LOGW(kTag, "Wi-Fi STA disconnected (reason=%u)",
                     dis != nullptr ? static_cast<unsigned>(dis->reason) : 0u);
            break;
        }
        default:
            break;
    }
}

void WifiWssManager::on_ip_event(int32_t event_id, void* event_data) noexcept {
    if (event_id == IP_EVENT_STA_GOT_IP && event_data != nullptr) {
        const auto* ev = static_cast<const ip_event_got_ip_t*>(event_data);
        ip_addr_u32_.store(ev->ip_info.ip.addr, std::memory_order_release);
        has_ip_.store(true, std::memory_order_release);
        ESP_LOGI(kTag, "Wi-Fi STA got IP: " IPSTR, IP2STR(&ev->ip_info.ip));
    }
}

void WifiWssManager::on_ws_event(int32_t event_id,
                                 const esp_websocket_event_data_t* data) noexcept {
    // Ignore stale events from any retiring/old WebSocket client handle!
    if (data == nullptr || data->client != active_ws_.load(std::memory_order_acquire)) {
        return;
    }

    switch (event_id) {
        case WEBSOCKET_EVENT_CONNECTED:
            rx_reassembler_.reset();
            drain_stale_rx_frames();
            rx_overflow_disconnect_.store(false, std::memory_order_release);
            ws_disconnect_pending_.store(false, std::memory_order_release);
            ws_connected_.store(true, std::memory_order_release);
            ws_just_connected_.store(true, std::memory_order_release);
            ESP_LOGI(kTag, "Pinned-TLS wss:// connection established");
            break;

        case WEBSOCKET_EVENT_DISCONNECTED:
        case WEBSOCKET_EVENT_CLOSED:
            rx_reassembler_.reset();
            if (ws_connected_.exchange(false, std::memory_order_acq_rel)) {
                ws_just_disconnected_.store(true, std::memory_order_release);
            }
            ws_disconnect_pending_.store(true, std::memory_order_release);
            ESP_LOGW(kTag, "wss:// disconnected (event=%ld)", static_cast<long>(event_id));
            break;

        case WEBSOCKET_EVENT_ERROR:
            ESP_LOGE(kTag,
                     "wss:// error: type=%d tls_err=0x%x cert_flags=0x%x http_status=%d",
                     static_cast<int>(data->error_handle.error_type),
                     static_cast<unsigned>(data->error_handle.esp_tls_last_esp_err),
                     static_cast<unsigned>(data->error_handle.esp_tls_cert_verify_flags),
                     data->error_handle.esp_ws_handshake_status_code);
            if (!ws_connected_.load(std::memory_order_acquire)) {
                ws_disconnect_pending_.store(true, std::memory_order_release);
            }
            break;

        case WEBSOCKET_EVENT_DATA: {
            if (data->data_len < 0 || data->payload_offset < 0 || data->payload_len < 0) {
                break;
            }
            if (data->data_len > 0 && data->data_ptr == nullptr) {
                break;
            }

            const std::span<const uint8_t> chunk(
                data->data_len > 0 ? reinterpret_cast<const uint8_t*>(data->data_ptr) : nullptr,
                static_cast<size_t>(data->data_len));
            std::span<const uint8_t> complete_msg{};
            const auto ev = rx_reassembler_.feed_chunk(
                data->op_code,
                data->fin,
                static_cast<size_t>(data->payload_offset),
                static_cast<size_t>(data->payload_len),
                chunk,
                complete_msg);

            if (ev == WsReassembleEvent::DroppedError) {
                rx_drop_count_.fetch_add(1u, std::memory_order_relaxed);
                break;
            }
            if (ev == WsReassembleEvent::MessageReady) {
                uint8_t slot_idx = 0;
                if (xQueueReceive(free_slots_q_, &slot_idx, 0) == pdTRUE &&
                    slot_idx < kRxSlotCount) {
                    std::memcpy(
                        rx_slots_buf_ + (static_cast<size_t>(slot_idx) * openplaten::kMaxCborPayload),
                        complete_msg.data(),
                        complete_msg.size());
                    RxFrameDesc desc{slot_idx, static_cast<uint16_t>(complete_msg.size())};
                    if (xQueueSend(ready_frames_q_, &desc, 0) != pdTRUE) {
                        (void)xQueueSend(free_slots_q_, &slot_idx, 0);
                        rx_drop_count_.fetch_add(1u, std::memory_order_relaxed);
                        // Force clean WSS reconnect so peer credit window can never wedge permanently
                        rx_overflow_disconnect_.store(true, std::memory_order_release);
                    }
                } else {
                    rx_drop_count_.fetch_add(1u, std::memory_order_relaxed);
                    // Force clean WSS reconnect so peer credit window can never wedge permanently
                    rx_overflow_disconnect_.store(true, std::memory_order_release);
                }
            }
            break;
        }

        default:
            break;
    }
}

void WifiWssManager::start_wss_client(uint64_t now) noexcept {
    if (ws_ != nullptr || config_ == nullptr ||
        pending_cleanups_.load(std::memory_order_acquire) > 0u) {
        return;  // Wait until any retiring TLS client finishes freeing RAM before dialing again
    }
    // Enforce mandatory wss:// + single pinned certificate PEM — NEVER allow plaintext ws:// or unverified TLS!
    if (!config_->has_hub_wss_config() || !is_valid_wss_url(config_->hub_wss_url.view()) ||
        config_->hub_cert_pem.empty()) {
        return;
    }

    esp_websocket_client_config_t ws_cfg{};
    ws_cfg.uri                         = config_->hub_wss_url.c_str();
    ws_cfg.transport                   = WEBSOCKET_TRANSPORT_OVER_SSL;
    ws_cfg.cert_pem                    = config_->hub_cert_pem.c_str();
    ws_cfg.cert_len                    = 0u;  // Null-terminated PEM
    ws_cfg.skip_cert_common_name_check = false;
    ws_cfg.disable_auto_reconnect      = true;  // Single reconnect owner in WifiWssManager
    ws_cfg.buffer_size                 = 2048;
    ws_cfg.task_stack                  = 8192;  // Generous stack for mbedTLS handshake + WS callbacks
    ws_cfg.task_prio                   = 4;
    ws_cfg.network_timeout_ms          = 2500;  // Fast cancellation on teardown / link drop
    ws_cfg.ping_interval_sec           = 15;
    ws_cfg.pingpong_timeout_sec        = 30;
    ws_cfg.user_context                = this;

    ws_ = esp_websocket_client_init(&ws_cfg);
    if (ws_ == nullptr) {
        ESP_LOGE(kTag, "esp_websocket_client_init failed");
        const uint32_t delay =
            openplaten::DevicePowerDisplayController::reconnect_backoff_ms(ws_reconnect_attempts_++, 1000u, 30'000u);
        next_ws_connect_ms_ = now + delay;
        return;
    }

    active_ws_.store(ws_, std::memory_order_release);

    esp_err_t err = esp_websocket_register_events(
        ws_, WEBSOCKET_EVENT_ANY, &WifiWssManager::ws_event_handler, this);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_websocket_register_events failed: %s", esp_err_to_name(err));
        retire_wss_client_async();
        const uint32_t delay =
            openplaten::DevicePowerDisplayController::reconnect_backoff_ms(ws_reconnect_attempts_++, 1000u, 30'000u);
        next_ws_connect_ms_ = now + delay;
        return;
    }

    ws_disconnect_pending_.store(false, std::memory_order_release);
    err = esp_websocket_client_start(ws_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_websocket_client_start failed: %s", esp_err_to_name(err));
        retire_wss_client_async();
        const uint32_t delay =
            openplaten::DevicePowerDisplayController::reconnect_backoff_ms(ws_reconnect_attempts_++, 1000u, 30'000u);
        next_ws_connect_ms_ = now + delay;
        return;
    }

    ESP_LOGI(kTag, "Dialing pinned-TLS %s", config_->hub_wss_url.c_str());
}

void WifiWssManager::retire_wss_client_async() noexcept {
    esp_websocket_client_handle_t old_ws = ws_;
    ws_                                  = nullptr;
    active_ws_.store(nullptr, std::memory_order_release);
    ws_connected_.store(false, std::memory_order_release);
    ws_disconnect_pending_.store(false, std::memory_order_release);
    rx_overflow_disconnect_.store(false, std::memory_order_release);
    ws_just_connected_.store(false, std::memory_order_release);
    drain_stale_rx_frames();

    if (old_ws != nullptr) {
        pending_cleanups_.fetch_add(1u, std::memory_order_acq_rel);
        if (cleanup_q_ == nullptr || xQueueSend(cleanup_q_, &old_ws, 0) != pdTRUE) {
            // Queue full fallback: stop synchronously so handle never leaks
            (void)esp_websocket_client_stop(old_ws);
            (void)esp_websocket_client_destroy(old_ws);
            pending_cleanups_.fetch_sub(1u, std::memory_order_acq_rel);
        }
    }
}

void WifiWssManager::drain_stale_rx_frames() noexcept {
    if (ready_frames_q_ == nullptr || free_slots_q_ == nullptr) {
        return;
    }
    RxFrameDesc desc{};
    while (xQueueReceive(ready_frames_q_, &desc, 0) == pdTRUE) {
        if (desc.slot_idx < kRxSlotCount) {
            (void)xQueueSend(free_slots_q_, &desc.slot_idx, 0);
        }
    }
}

void WifiWssManager::stop_wss_cleanly() noexcept {
    retire_wss_client_async();
    ws_reconnect_attempts_ = 0u;
    next_ws_connect_ms_    = 0u;
}

void WifiWssManager::disconnect_wss_with_backoff(uint64_t now, uint32_t backoff_ms) noexcept {
    const bool had_active_client = (ws_ != nullptr);
    retire_wss_client_async();

    // Avoid double-incrementing ws_reconnect_attempts_ if tick() already retired ws_!
    uint32_t exp_delay = 0u;
    if (had_active_client) {
        exp_delay = openplaten::DevicePowerDisplayController::reconnect_backoff_ms(
            ws_reconnect_attempts_++, 1000u, 30'000u);
    }
    const uint32_t delay    = backoff_ms > exp_delay ? backoff_ms : exp_delay;
    const uint64_t target   = now + delay;
    if (target > next_ws_connect_ms_) {
        next_ws_connect_ms_ = target;
    }
}

void WifiWssManager::tick(uint64_t now, bool want_wss_connected, WifiPsPolicy ps_policy) noexcept {
    if (!initialized_) {
        return;
    }

    // 1. Apply Wi-Fi power-save policy (WIFI_PS_NONE while Display == ON; WIFI_PS_MIN_MODEM when blanked)
    if (wifi_started_.load(std::memory_order_acquire) &&
        (!ps_policy_applied_ || ps_policy != last_ps_policy_)) {
        const wifi_ps_type_t idf_ps =
            (ps_policy == WifiPsPolicy::None) ? WIFI_PS_NONE : WIFI_PS_MIN_MODEM;
        if (esp_wifi_set_ps(idf_ps) == ESP_OK) {
            last_ps_policy_    = ps_policy;
            ps_policy_applied_ = true;
        }
    }

    // 2. Drive Wi-Fi STA exponential reconnect backoff (non-blocking, Core 0 only)
    if (wifi_configured_.load(std::memory_order_acquire) &&
        wifi_started_.load(std::memory_order_acquire) &&
        !sta_associated_.load(std::memory_order_acquire) &&
        wifi_reconnect_needed_.load(std::memory_order_acquire)) {
        if (next_wifi_connect_ms_ == 0u) {
            const uint32_t delay = openplaten::DevicePowerDisplayController::reconnect_backoff_ms(
                wifi_reconnect_attempts_++, 1000u, 30'000u);
            next_wifi_connect_ms_ = now + delay;
        } else if (now >= next_wifi_connect_ms_) {
            next_wifi_connect_ms_ = 0u;
            wifi_reconnect_needed_.store(false, std::memory_order_release);
            if (esp_wifi_connect() != ESP_OK) {
                wifi_reconnect_needed_.store(true, std::memory_order_release);
            }
        }
    } else if (sta_associated_.load(std::memory_order_acquire)) {
        wifi_reconnect_attempts_ = 0u;
        next_wifi_connect_ms_    = 0u;
    }

    // 3. Manage pinned-TLS WSS client lifecycle
    const bool can_dial_wss =
        want_wss_connected &&
        has_ip_.load(std::memory_order_acquire) &&
        config_ != nullptr &&
        config_->has_hub_wss_config();

    if (!can_dial_wss) {
        if (ws_ != nullptr) {
            ESP_LOGI(kTag, "Retiring wss:// client (transport arbited away or Wi-Fi down)");
            retire_wss_client_async();
        }
        ws_reconnect_attempts_ = 0u;
        next_ws_connect_ms_    = 0u;
        return;
    }

    const bool rx_overflowed = rx_overflow_disconnect_.exchange(false, std::memory_order_acq_rel);
    if (ws_ != nullptr && (ws_disconnect_pending_.load(std::memory_order_acquire) || rx_overflowed)) {
        if (rx_overflowed) {
            ESP_LOGW(kTag, "WSS RX queue overflow; disconnecting to prevent credit wedge");
            if (ws_connected_.load(std::memory_order_acquire)) {
                ws_just_disconnected_.store(true, std::memory_order_release);
            }
        }
        retire_wss_client_async();
        const uint32_t delay = openplaten::DevicePowerDisplayController::reconnect_backoff_ms(
            ws_reconnect_attempts_++, 1000u, 30'000u);
        next_ws_connect_ms_ = now + delay;
    }

    if (ws_ == nullptr && now >= next_ws_connect_ms_) {
        start_wss_client(now);
    }

    if (ws_connected_.load(std::memory_order_acquire)) {
        ws_reconnect_attempts_ = 0u;
    }
}

bool WifiWssManager::send_cbor_frame(std::span<const uint8_t> cbor_payload) noexcept {
    if (ws_ == nullptr || !ws_connected_.load(std::memory_order_acquire) ||
        cbor_payload.empty() || cbor_payload.size() > openplaten::kMaxCborPayload) {
        return false;
    }
    const int sent = esp_websocket_client_send_bin(
        ws_,
        reinterpret_cast<const char*>(cbor_payload.data()),
        static_cast<int>(cbor_payload.size()),
        pdMS_TO_TICKS(100));
    return sent == static_cast<int>(cbor_payload.size());
}

bool WifiWssManager::poll_rx_frame(std::span<const uint8_t>& out_frame,
                                   uint8_t& out_slot_idx) noexcept {
    out_frame    = {};
    out_slot_idx = 0xFFu;
    if (ready_frames_q_ == nullptr) {
        return false;
    }
    RxFrameDesc desc{};
    if (xQueueReceive(ready_frames_q_, &desc, 0) != pdTRUE) {
        return false;
    }
    if (desc.slot_idx >= kRxSlotCount || desc.len == 0u || desc.len > openplaten::kMaxCborPayload) {
        release_rx_slot(desc.slot_idx);
        return false;
    }
    out_slot_idx = desc.slot_idx;
    out_frame    = std::span<const uint8_t>(
        rx_slots_buf_ + (static_cast<size_t>(desc.slot_idx) * openplaten::kMaxCborPayload),
        desc.len);
    return true;
}

void WifiWssManager::release_rx_slot(uint8_t slot_idx) noexcept {
    if (free_slots_q_ != nullptr && slot_idx < kRxSlotCount) {
        (void)xQueueSend(free_slots_q_, &slot_idx, 0);
    }
}

std::optional<int8_t> WifiWssManager::sample_rssi_dbm() const noexcept {
    if (!sta_associated_.load(std::memory_order_acquire)) {
        return std::nullopt;
    }
    wifi_ap_record_t ap_info{};
    if (esp_wifi_sta_get_ap_info(&ap_info) != ESP_OK) {
        return std::nullopt;
    }
    return ap_info.rssi;
}

bool WifiWssManager::format_ip_str(char* out_buf, size_t out_cap) const noexcept {
    if (out_buf == nullptr || out_cap < 16u || !has_ip_.load(std::memory_order_acquire)) {
        return false;
    }
    esp_ip4_addr_t ip{};
    ip.addr = ip_addr_u32_.load(std::memory_order_acquire);
    const int n = std::snprintf(out_buf, out_cap, IPSTR, IP2STR(&ip));
    return n > 0 && static_cast<size_t>(n) < out_cap;
}

}  // namespace openplaten::transport
