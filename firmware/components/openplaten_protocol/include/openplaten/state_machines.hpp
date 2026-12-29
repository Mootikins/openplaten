#pragma once

#include <cstdint>
#include <optional>

#include "openplaten/cbor_codec.hpp"

namespace openplaten {

// ============================================================================
// 1. Decoupled Display, Transport, and Power State Machines
// ============================================================================

enum class DisplayState : uint8_t {
    On           = 0,
    DimCue       = 1,  // Software scrim UX cue only (~0 mW saved)
    Blanked      = 2,  // Backlight off
    PanelStopped = 3,  // Backlight off + RGB DMA torn down
};

enum class TransportState : uint8_t {
    Disconnected   = 0,
    Discovering    = 1,
    Authenticating = 2,
    Synchronizing  = 3,
    ActiveUsb      = 4,
    ActiveWifi     = 5,
    Suspect        = 6,
};

enum class PowerState : uint8_t {
    Run        = 0,  // WIFI_PS_NONE while Display == ON
    ModemSleep = 1,  // WIFI_PS_MIN_MODEM (only when Display != ON)
    LightSleep = 2,  // Wi-Fi-only battery (NEVER during active USB session)
    DeepSleep  = 3,  // Optional battery deep sleep (NEVER during active USB session)
};

enum class WifiPsPolicy : uint8_t {
    None     = 0,  // WIFI_PS_NONE
    MinModem = 1,  // WIFI_PS_MIN_MODEM
};

enum class TouchDisposition : uint8_t {
    ForwardToUi     = 0,
    ConsumedForWake = 1,
};

struct PowerDisplayConfig {
    uint32_t dim_timeout_ms          = 30'000u;
    uint32_t blank_timeout_ms        = 60'000u;
    uint32_t panel_stop_timeout_ms   = 120'000u;
    uint32_t light_sleep_timeout_ms  = 180'000u;
    uint32_t deep_sleep_timeout_ms   = 0u;  // 0 = disabled by default
    uint32_t transport_hysteresis_ms = 3'000u;
    bool allow_battery_light_sleep   = true;
    bool wifi_fast_failover_on_usb   = true;
};

class DevicePowerDisplayController {
public:
    explicit DevicePowerDisplayController(const PowerDisplayConfig& cfg = {}) noexcept;

    /// Advance timers & recompute decoupled states.
    void tick(uint64_t now_ms) noexcept;

    /// Record user touch activity.
    /// Enforces the consume-first-wake-touch rule: when Display is BLANKED or
    /// PANEL_STOPPED, wakes the display to ON and returns ConsumedForWake so
    /// the underlying button is never accidentally triggered.
    [[nodiscard]] TouchDisposition on_touch_activity(uint64_t now_ms) noexcept;

    /// Wake display programmatically (e.g., critical alert or host wake).
    void wake_display(uint64_t now_ms) noexcept;

    /// Update display/power timeout configuration live and recompute state immediately.
    /// Resets inactivity timer to `now_ms` if waking from a state disallowed by `cfg`
    /// (e.g., Blanked/PanelStopped when `blank_timeout_ms == 0`, PanelStopped when
    /// `panel_stop_timeout_ms == 0`, or DimCue when `dim_timeout_ms == 0`).
    void update_config(const PowerDisplayConfig& cfg, uint64_t now_ms) noexcept;

    /// Update external power hint (std::nullopt if unknown on stock Rev 1.2).
    void set_external_power(std::optional<bool> external_power) noexcept;

    /// Update USB bus SOF activity (note: SOF alone is NOT an authenticated USB session).
    void set_usb_bus_active(bool active) noexcept;

    /// Attempt a transport state transition with hysteresis protection against flapping.
    /// Returns true if the transition was applied, false if suppressed by hysteresis.
    bool transition_transport(TransportState next, uint64_t now_ms, bool force = false) noexcept;

    /// Compute capped exponential backoff (ms) for reconnect attempts.
    [[nodiscard]] static uint32_t reconnect_backoff_ms(uint32_t attempt,
                                                       uint32_t base_ms = 500u,
                                                       uint32_t max_ms = 30'000u) noexcept;

    [[nodiscard]] const PowerDisplayConfig& config() const noexcept { return cfg_; }
    [[nodiscard]] DisplayState display_state() const noexcept { return display_state_; }
    [[nodiscard]] TransportState transport_state() const noexcept { return transport_state_; }
    [[nodiscard]] PowerState power_state() const noexcept { return power_state_; }
    [[nodiscard]] WifiPsPolicy recommended_wifi_ps() const noexcept { return wifi_ps_; }
    [[nodiscard]] bool is_usb_session_active() const noexcept {
        return transport_state_ == TransportState::ActiveUsb;
    }
    [[nodiscard]] bool is_backlight_on() const noexcept {
        return display_state_ == DisplayState::On || display_state_ == DisplayState::DimCue;
    }
    [[nodiscard]] DisplayStateCode telemetry_display_code() const noexcept {
        return static_cast<DisplayStateCode>(display_state_);
    }
    [[nodiscard]] ActiveTransportCode telemetry_transport_code() const noexcept;

private:
    [[nodiscard]] uint64_t current_idle_ms() const noexcept {
        return (last_now_ms_ >= last_activity_ms_) ? (last_now_ms_ - last_activity_ms_) : 0u;
    }
    void recompute_power(uint64_t idle_ms) noexcept;

    PowerDisplayConfig cfg_{};
    DisplayState display_state_     = DisplayState::On;
    TransportState transport_state_ = TransportState::Disconnected;
    PowerState power_state_         = PowerState::Run;
    WifiPsPolicy wifi_ps_           = WifiPsPolicy::None;
    std::optional<bool> external_power_;
    bool usb_bus_active_            = false;
    uint64_t last_now_ms_           = 0;
    uint64_t last_activity_ms_      = 0;
    uint64_t last_transport_change_ = 0;
    bool has_transport_change_      = false;
};

// ============================================================================
// 2. CH422G Write-Only Shadow Register & Safe I2C Probe Filter
// ============================================================================

/// CH422G reference pin indices for Waveshare ESP32-S3-Touch-LCD-5 Rev 1.2
/// (Pending Phase 0A verification; EXIO5 is NOT assumed to be USB_SEL).
namespace ch422g_pin {
inline constexpr uint8_t kExio0Di0    = 0u;
inline constexpr uint8_t kExio1TpRst  = 1u;
inline constexpr uint8_t kExio2LcdBl  = 2u;
inline constexpr uint8_t kExio3LcdRst = 3u;
inline constexpr uint8_t kExio4SdCs   = 4u;
inline constexpr uint8_t kExio5Di1    = 5u;
inline constexpr uint8_t kExio6       = 6u;
inline constexpr uint8_t kExio7       = 7u;
}  // namespace ch422g_pin

class Ch422gShadow {
public:
    static constexpr uint8_t kAddrWrSet = 0x24u;  // Mode/system register
    static constexpr uint8_t kAddrWrIo  = 0x38u;  // IO0..IO7 output port register

    static constexpr uint8_t kDefaultModeByte = 0x01u;  // IO_OE = 1 (outputs enabled)

    /// Startup defaults:
    ///   - EXIO4 (SD_CS)   = 1 (SD deselected)
    ///   - EXIO2 (LCD_BL)  = 0 (backlight OFF)
    ///   - EXIO1 (TP_RST)  = 1 (deasserted)
    ///   - EXIO3 (LCD_RST) = 1 (deasserted)
    ///   - EXIO0/5/6/7     = 0 (safe low; does NOT assume EXIO5 = USB_SEL)
    static constexpr uint8_t kDefaultOutByte =
        static_cast<uint8_t>((1u << ch422g_pin::kExio1TpRst) |
                             (1u << ch422g_pin::kExio3LcdRst) |
                             (1u << ch422g_pin::kExio4SdCs));

    constexpr Ch422gShadow() noexcept = default;

    void reset_defaults() noexcept {
        mode_byte_ = kDefaultModeByte;
        out_byte_  = kDefaultOutByte;
    }

    /// Update a single EXIO bit (0..7) without disturbing sibling pins.
    /// Returns the new whole-port output byte to write to kAddrWrIo (0x38).
    [[nodiscard]] std::optional<uint8_t> set_pin(uint8_t exio_bit, bool high) noexcept;

    /// Atomically apply set/clear masks to the whole-port shadow byte.
    [[nodiscard]] uint8_t update_mask(uint8_t set_mask, uint8_t clear_mask) noexcept;

    [[nodiscard]] bool get_pin(uint8_t exio_bit) const noexcept;
    [[nodiscard]] uint8_t out_byte() const noexcept { return out_byte_; }
    [[nodiscard]] uint8_t mode_byte() const noexcept { return mode_byte_; }

    /// CH422G decodes 7-bit I2C addresses in 0x20..0x3F as register/command writes.
    /// Any probe or peripheral in this range (e.g., MAX17048 at 0x36) conflicts!
    [[nodiscard]] static constexpr bool is_ch422g_conflict_addr(uint8_t addr7) noexcept {
        return addr7 >= 0x20u && addr7 <= 0x3Fu;
    }

    /// Safe read-only I2C probe filter: blocks reserved 7-bit addresses (<0x08, >0x77)
    /// and strictly blocks the CH422G 0x20..0x3F range.
    [[nodiscard]] static constexpr bool is_safe_probe_addr(uint8_t addr7) noexcept {
        if (addr7 < 0x08u || addr7 > 0x77u) {
            return false;
        }
        return !is_ch422g_conflict_addr(addr7);
    }

private:
    uint8_t mode_byte_ = kDefaultModeByte;
    uint8_t out_byte_  = kDefaultOutByte;
};

// ============================================================================
// 3. Dual-Lane App-Level Credit Window (Control + Bulk)
// ============================================================================

enum class CreditLane : uint8_t {
    Control = 0,
    Bulk    = 1,
};

class CreditWindow {
public:
    static constexpr uint32_t kDefaultMaxCredits = 64u;

    CreditWindow(uint32_t initial_control = 0u,
                 uint32_t initial_bulk    = 0u,
                 uint32_t max_credits     = kDefaultMaxCredits) noexcept;

    void reset(uint32_t control_credits, uint32_t bulk_credits) noexcept;

    [[nodiscard]] uint32_t available(CreditLane lane) const noexcept;
    [[nodiscard]] bool can_send(CreditLane lane) const noexcept;
    [[nodiscard]] bool try_consume(CreditLane lane) noexcept;
    void grant(CreditLane lane, uint32_t additional) noexcept;

private:
    uint32_t control_ = 0;
    uint32_t bulk_    = 0;
    uint32_t max_     = kDefaultMaxCredits;
};

// ============================================================================
// 4. Serial Mode Multiplexer (4-Protocol Coexistence on Single USB-C Port)
// ============================================================================

enum class SerialMode : uint8_t {
    Bootloader   = 0,  // ROM download mode
    Provisioning = 1,  // Improv Wi-Fi only (first boot or explicit Settings->Setup)
    Discovery    = 2,  // Awaiting authenticated binary Hello
    Connected    = 3,  // Framed COBS+CBOR binary session only
    Recovery     = 4,  // Safe Mode / local recovery menu
};

class SerialModeMux {
public:
    static constexpr uint32_t kDefaultProvisioningTimeoutMs = 180'000u;

    explicit SerialModeMux(bool start_in_recovery = false) noexcept;

    [[nodiscard]] SerialMode mode() const noexcept { return mode_; }

    /// Enter Improv Wi-Fi provisioning mode. Only permitted from Discovery/Recovery
    /// via explicit physical trigger or first-boot unprovisioned flag; NEVER allowed
    /// while Connected (prevents scanning binary payloads for "IMPROV").
    bool enter_provisioning(uint64_t now_ms, bool explicit_or_first_boot) noexcept;

    /// Check provisioning timeout and revert to Discovery when expired.
    void tick(uint64_t now_ms, uint32_t provisioning_timeout_ms = kDefaultProvisioningTimeoutMs) noexcept;

    /// Explicitly return from Provisioning back to Discovery (e.g. after Improv RPC finishes).
    void exit_provisioning() noexcept;

    /// Promote Discovery -> Connected after authenticated Hello/HelloAck completes.
    bool on_authenticated_session() noexcept;

    /// Drop back to Discovery on session disconnect/superseded.
    void on_session_closed() noexcept;

    /// Enter Recovery mode (e.g. crash-loop guard).
    void enter_recovery() noexcept;

    /// Request ROM Bootloader transition.
    /// Strictly enforces: magic == 0xB00710AD AND (over_usb || physical_confirmed).
    /// Always rejected over Wi-Fi without physical confirmation!
    bool request_bootloader(uint32_t confirm_magic,
                            bool over_usb,
                            bool physical_confirmed) noexcept;

    [[nodiscard]] bool accepts_improv_bytes() const noexcept {
        return mode_ == SerialMode::Provisioning;
    }

    [[nodiscard]] bool accepts_binary_frames() const noexcept {
        return mode_ == SerialMode::Discovery || mode_ == SerialMode::Connected ||
               mode_ == SerialMode::Recovery;
    }

private:
    SerialMode mode_               = SerialMode::Discovery;
    uint64_t provisioning_start_ms_ = 0;
};

}  // namespace openplaten
