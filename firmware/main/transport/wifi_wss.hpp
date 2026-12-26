#pragma once

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <span>

#include "esp_err.h"
#include "esp_event.h"
#include "esp_netif.h"
#include "esp_websocket_client.h"
#include "freertos/FreeRTOS.h"
#include "freertos/queue.h"

#include "openplaten/cobs.hpp"
#include "openplaten/state_machines.hpp"
#include "openplaten/ws_reassembler.hpp"
#include "transport/net_config.hpp"

namespace openplaten::transport {

/// Core 0 Wi-Fi STA + Pinned-Certificate `wss://` WebSocket Transport Manager.
///
/// Architectural invariants enforced (`docs/ARCHITECTURE.md` §3.3, §3.5, §4.1, §4.3):
///   - Wi-Fi driver strictly uses `WIFI_STORAGE_RAM` (zero silent NVS flash writes).
///   - Initialized AFTER RGB panel bounce-buffer allocation so internal DMA SRAM is protected.
///   - Rejects plaintext `ws://` unconditionally; requires a single pinned Hub TLS cert PEM.
///   - Carries raw canonical integer-keyed CBOR envelopes over binary WebSocket frames
///     (NO COBS/CRC-16 wrapper on WSS) with full multi-frame RFC 6455 PSRAM reassembly.
///   - Offloads `esp_websocket_client_stop/destroy` to a dedicated low-priority Core 0 cleanup
///     task so USB takeover never stalls Core 0 USB RX or touch `InputEvent`s.
///   - Single reconnect owner with capped exponential backoff (`tick()` runs strictly on Core 0).
class WifiWssManager {
public:
    // 28 PSRAM slots (~112 KiB): covers Hub's 16 Control + 4 Bulk + Ping/exempt headroom.
    static constexpr size_t kRxSlotCount      = 28u;
    static constexpr size_t kCleanupQueueLen  = 4u;

    WifiWssManager() noexcept = default;
    ~WifiWssManager() noexcept = default;

    WifiWssManager(const WifiWssManager&)            = delete;
    WifiWssManager& operator=(const WifiWssManager&) = delete;

    /// Initialize esp_netif, default event loop, Wi-Fi STA with WIFI_STORAGE_RAM,
    /// event handlers, Core 0 async WSS teardown worker, and PSRAM RX reassembly slots.
    /// `config` must outlive `WifiWssManager` (static/BSS NetConfig).
    [[nodiscard]] esp_err_t init(const NetConfig* config) noexcept;

    /// Apply new Wi-Fi STA credentials in RAM (`WIFI_STORAGE_RAM`) and initiate STA connect.
    /// Zeroizes temporary `wifi_config_t` immediately after `esp_wifi_set_config`.
    [[nodiscard]] esp_err_t connect_wifi_sta(std::string_view ssid,
                                             std::string_view password) noexcept;

    /// Core 0 periodic tick: drives Wi-Fi exponential reconnect backoff, WSS connect/teardown,
    /// and Wi-Fi power-save policy (`WIFI_PS_NONE` while Display == ON, `WIFI_PS_MIN_MODEM` when blanked).
    void tick(uint64_t now_ms, bool want_wss_connected, WifiPsPolicy ps_policy) noexcept;

    /// Cleanly retire any active WSS client asynchronously without bumping reconnect backoff
    /// (used during intentional USB takeover over active Wi-Fi).
    void stop_wss_cleanly() noexcept;

    /// Retire any active WSS client asynchronously and enforce an exponential reconnect backoff
    /// (e.g. after Hub `Superseded` or session liveness timeout). Never double-increments
    /// backoff attempts if `tick()` already retired the client.
    void disconnect_wss_with_backoff(uint64_t now_ms, uint32_t backoff_ms = 2000u) noexcept;

    /// Send a raw CBOR envelope as a single binary WebSocket frame (no COBS/CRC-16).
    [[nodiscard]] bool send_cbor_frame(std::span<const uint8_t> cbor_payload) noexcept;

    /// Non-blocking poll for the next completely reassembled inbound binary CBOR frame.
    /// Caller MUST call `release_rx_slot(out_slot_idx)` once finished processing `out_frame`.
    [[nodiscard]] bool poll_rx_frame(std::span<const uint8_t>& out_frame,
                                     uint8_t& out_slot_idx) noexcept;

    /// Return a previously polled PSRAM RX slot back to the free pool.
    void release_rx_slot(uint8_t slot_idx) noexcept;

    /// Edge-triggered notification that the underlying WSS socket just connected.
    [[nodiscard]] bool take_wss_just_connected() noexcept {
        return ws_just_connected_.exchange(false, std::memory_order_acq_rel);
    }

    /// Edge-triggered notification that the underlying WSS socket dropped.
    [[nodiscard]] bool take_wss_just_disconnected() noexcept {
        return ws_just_disconnected_.exchange(false, std::memory_order_acq_rel);
    }

    [[nodiscard]] bool is_initialized() const noexcept { return initialized_; }
    [[nodiscard]] bool is_wifi_associated() const noexcept {
        return sta_associated_.load(std::memory_order_acquire);
    }
    [[nodiscard]] bool has_ip() const noexcept {
        return has_ip_.load(std::memory_order_acquire);
    }
    [[nodiscard]] bool is_wss_connected() const noexcept {
        return ws_connected_.load(std::memory_order_acquire);
    }

    /// Sample live AP RSSI (dBm) via `esp_wifi_sta_get_ap_info`, or std::nullopt if not associated.
    [[nodiscard]] std::optional<int8_t> sample_rssi_dbm() const noexcept;

    /// Format current STA IPv4 address into `out_buf` (e.g. "192.168.1.42"). Returns false if no IP.
    [[nodiscard]] bool format_ip_str(char* out_buf, size_t out_cap) const noexcept;

    [[nodiscard]] uint32_t rx_drop_count() const noexcept {
        return rx_drop_count_.load(std::memory_order_relaxed);
    }

private:
    struct RxFrameDesc {
        uint8_t slot_idx = 0;
        uint16_t len     = 0;
    };

    static void wifi_event_handler(void* arg,
                                   esp_event_base_t event_base,
                                   int32_t event_id,
                                   void* event_data);
    static void ip_event_handler(void* arg,
                                 esp_event_base_t event_base,
                                 int32_t event_id,
                                 void* event_data);
    static void ws_event_handler(void* arg,
                                 esp_event_base_t event_base,
                                 int32_t event_id,
                                 void* event_data);
    static void ws_cleanup_task(void* arg);

    void on_wifi_event(int32_t event_id, void* event_data) noexcept;
    void on_ip_event(int32_t event_id, void* event_data) noexcept;
    void on_ws_event(int32_t event_id, const esp_websocket_event_data_t* data) noexcept;

    void start_wss_client(uint64_t now_ms) noexcept;
    void retire_wss_client_async() noexcept;
    void drain_stale_rx_frames() noexcept;

    const NetConfig* config_               = nullptr;
    esp_netif_t* sta_netif_                = nullptr;
    esp_event_handler_instance_t wifi_ev_  = nullptr;
    esp_event_handler_instance_t ip_ev_    = nullptr;
    esp_websocket_client_handle_t ws_      = nullptr;
    std::atomic<esp_websocket_client_handle_t> active_ws_{nullptr};

    // Async WSS cleanup worker queue (static storage, zero runtime heap allocs)
    StaticQueue_t cleanup_q_struct_{};
    uint8_t cleanup_q_storage_[kCleanupQueueLen * sizeof(esp_websocket_client_handle_t)]{};
    QueueHandle_t cleanup_q_ = nullptr;
    std::atomic<uint32_t> pending_cleanups_{0};

    // PSRAM RX buffers: kRxSlotCount x kMaxCborPayload + 1 reassembly staging buffer
    uint8_t* rx_slots_buf_   = nullptr;
    uint8_t* rx_staging_buf_ = nullptr;
    QueueHandle_t free_slots_q_   = nullptr;
    QueueHandle_t ready_frames_q_ = nullptr;
    WsBinaryReassembler rx_reassembler_{{}};

    // Atomic cross-task state flags (written by IDF event tasks, read by Core 0 protocol task)
    std::atomic<bool> wifi_started_{false};
    std::atomic<bool> wifi_configured_{false};
    std::atomic<bool> sta_associated_{false};
    std::atomic<bool> has_ip_{false};
    std::atomic<uint32_t> ip_addr_u32_{0};
    std::atomic<bool> wifi_reconnect_needed_{false};
    std::atomic<bool> intentional_wifi_disconnect_{false};

    std::atomic<bool> ws_connected_{false};
    std::atomic<bool> ws_disconnect_pending_{false};
    std::atomic<bool> rx_overflow_disconnect_{false};
    std::atomic<bool> ws_just_connected_{false};
    std::atomic<bool> ws_just_disconnected_{false};
    std::atomic<uint32_t> rx_drop_count_{0};

    // Core 0 backoff & policy state
    uint32_t wifi_reconnect_attempts_ = 0;
    uint64_t next_wifi_connect_ms_    = 0;
    uint32_t ws_reconnect_attempts_   = 0;
    uint64_t next_ws_connect_ms_      = 0;
    bool ps_policy_applied_           = false;
    WifiPsPolicy last_ps_policy_      = WifiPsPolicy::None;
    bool initialized_                 = false;
};

}  // namespace openplaten::transport
