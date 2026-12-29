#include "openplaten/state_machines.hpp"

#include <limits>

namespace openplaten {

// ============================================================================
// 1. DevicePowerDisplayController
// ============================================================================

DevicePowerDisplayController::DevicePowerDisplayController(const PowerDisplayConfig& cfg) noexcept
    : cfg_(cfg) {}

void DevicePowerDisplayController::tick(uint64_t now_ms) noexcept {
    if (now_ms > last_now_ms_) {
        last_now_ms_ = now_ms;
    }
    const uint64_t idle_ms = current_idle_ms();

    if (cfg_.blank_timeout_ms > 0u && cfg_.panel_stop_timeout_ms > 0u &&
        idle_ms >= cfg_.panel_stop_timeout_ms) {
        display_state_ = DisplayState::PanelStopped;
    } else if (cfg_.blank_timeout_ms > 0u && idle_ms >= cfg_.blank_timeout_ms) {
        display_state_ = DisplayState::Blanked;
    } else if (cfg_.dim_timeout_ms > 0u && idle_ms >= cfg_.dim_timeout_ms) {
        display_state_ = DisplayState::DimCue;
    } else {
        display_state_ = DisplayState::On;
    }

    recompute_power(idle_ms);
}

TouchDisposition DevicePowerDisplayController::on_touch_activity(uint64_t now_ms) noexcept {
    if (now_ms > last_now_ms_) {
        last_now_ms_ = now_ms;
    }
    last_activity_ms_ = now_ms;

    if (display_state_ == DisplayState::Blanked ||
        display_state_ == DisplayState::PanelStopped) {
        display_state_ = DisplayState::On;
        recompute_power(0u);
        return TouchDisposition::ConsumedForWake;
    }

    if (display_state_ == DisplayState::DimCue) {
        display_state_ = DisplayState::On;
        recompute_power(0u);
    }

    return TouchDisposition::ForwardToUi;
}

void DevicePowerDisplayController::wake_display(uint64_t now_ms) noexcept {
    if (now_ms > last_now_ms_) {
        last_now_ms_ = now_ms;
    }
    last_activity_ms_ = now_ms;
    display_state_    = DisplayState::On;
    recompute_power(0u);
}

void DevicePowerDisplayController::update_config(const PowerDisplayConfig& cfg,
                                                 uint64_t now_ms) noexcept {
    if (now_ms > last_now_ms_) {
        last_now_ms_ = now_ms;
    }
    cfg_ = cfg;

    const bool blank_disallowed =
        (cfg_.blank_timeout_ms == 0u) &&
        (display_state_ == DisplayState::Blanked ||
         display_state_ == DisplayState::PanelStopped);
    const bool panel_stop_disallowed =
        (cfg_.panel_stop_timeout_ms == 0u) &&
        (display_state_ == DisplayState::PanelStopped);
    const bool dim_disallowed =
        (cfg_.dim_timeout_ms == 0u) &&
        (display_state_ == DisplayState::DimCue);

    if (blank_disallowed || panel_stop_disallowed || dim_disallowed) {
        last_activity_ms_ = now_ms;
    }

    tick(now_ms);
}

void DevicePowerDisplayController::set_external_power(std::optional<bool> external_power) noexcept {
    external_power_ = external_power;
    recompute_power(current_idle_ms());
}

void DevicePowerDisplayController::set_usb_bus_active(bool active) noexcept {
    usb_bus_active_ = active;
    recompute_power(current_idle_ms());
}

bool DevicePowerDisplayController::transition_transport(TransportState next,
                                                        uint64_t now_ms,
                                                        bool force) noexcept {
    if (now_ms > last_now_ms_) {
        last_now_ms_ = now_ms;
    }
    if (next == transport_state_) {
        return true;
    }

    // Apply hysteresis for non-forced switches between active/suspect transports
    // to prevent rapid USB <-> Wi-Fi oscillation.
    if (!force && has_transport_change_) {
        const uint64_t elapsed = (now_ms >= last_transport_change_)
                                     ? (now_ms - last_transport_change_)
                                     : 0u;
        const bool is_active_switch =
            (transport_state_ == TransportState::ActiveUsb ||
             transport_state_ == TransportState::ActiveWifi ||
             transport_state_ == TransportState::Suspect) &&
            (next == TransportState::ActiveUsb ||
             next == TransportState::ActiveWifi ||
             next == TransportState::Suspect);

        if (is_active_switch && elapsed < cfg_.transport_hysteresis_ms) {
            return false;
        }
    }

    transport_state_      = next;
    last_transport_change_ = now_ms;
    has_transport_change_ = true;

    recompute_power(current_idle_ms());
    return true;
}

uint32_t DevicePowerDisplayController::reconnect_backoff_ms(uint32_t attempt,
                                                            uint32_t base_ms,
                                                            uint32_t max_ms) noexcept {
    if (base_ms == 0u || max_ms == 0u) return 0u;
    uint64_t delay = base_ms;
    const uint32_t shift = attempt > 16u ? 16u : attempt;
    delay <<= shift;
    if (delay > max_ms) {
        return max_ms;
    }
    return static_cast<uint32_t>(delay);
}

ActiveTransportCode DevicePowerDisplayController::telemetry_transport_code() const noexcept {
    switch (transport_state_) {
        case TransportState::ActiveUsb:
            return ActiveTransportCode::Usb;
        case TransportState::ActiveWifi:
            return ActiveTransportCode::Wifi;
        default:
            return ActiveTransportCode::None;
    }
}

void DevicePowerDisplayController::recompute_power(uint64_t idle_ms) noexcept {
    // Invariant 1: Whenever Display == ON, Wi-Fi uses WIFI_PS_NONE and system stays RUN.
    if (display_state_ == DisplayState::On) {
        power_state_ = PowerState::Run;
        wifi_ps_     = WifiPsPolicy::None;
        return;
    }

    // DimCue is still visually active; keep low-latency RUN while visible.
    if (display_state_ == DisplayState::DimCue) {
        power_state_ = PowerState::Run;
        wifi_ps_     = WifiPsPolicy::None;
        return;
    }

    // Display is BLANKED or PANEL_STOPPED.
    // Invariant 2 (USB Awake Rule): NEVER enter LightSleep or DeepSleep while an
    // authenticated USB session is active (USJ PHY would power down and drop host session).
    const bool usb_locked_awake = (transport_state_ == TransportState::ActiveUsb);
    if (usb_locked_awake) {
        power_state_ = cfg_.wifi_fast_failover_on_usb ? PowerState::ModemSleep : PowerState::Run;
        wifi_ps_     = WifiPsPolicy::MinModem;
        return;
    }

    // Not in an active USB session -> allow ModemSleep (WIFI_PS_MIN_MODEM) while blanked.
    wifi_ps_     = WifiPsPolicy::MinModem;
    power_state_ = PowerState::ModemSleep;

    // Only allow LightSleep / DeepSleep when blanking is enabled, on battery
    // (not confirmed externally powered and no active USB SOF), and light sleep is enabled.
    const bool on_confirmed_external = external_power_.value_or(false) || usb_bus_active_;
    if (cfg_.blank_timeout_ms > 0u && !on_confirmed_external && cfg_.allow_battery_light_sleep) {
        if (cfg_.deep_sleep_timeout_ms > 0u && idle_ms >= cfg_.deep_sleep_timeout_ms) {
            power_state_ = PowerState::DeepSleep;
        } else if (cfg_.light_sleep_timeout_ms > 0u && idle_ms >= cfg_.light_sleep_timeout_ms) {
            power_state_ = PowerState::LightSleep;
        }
    }
}

// ============================================================================
// 2. Ch422gShadow
// ============================================================================

std::optional<uint8_t> Ch422gShadow::set_pin(uint8_t exio_bit, bool high) noexcept {
    if (exio_bit >= 8u) {
        return std::nullopt;
    }
    const uint8_t mask = static_cast<uint8_t>(1u << exio_bit);
    if (high) {
        out_byte_ = static_cast<uint8_t>(out_byte_ | mask);
    } else {
        out_byte_ = static_cast<uint8_t>(out_byte_ & static_cast<uint8_t>(~mask));
    }
    return out_byte_;
}

uint8_t Ch422gShadow::update_mask(uint8_t set_mask, uint8_t clear_mask) noexcept {
    out_byte_ = static_cast<uint8_t>((out_byte_ & static_cast<uint8_t>(~clear_mask)) | set_mask);
    return out_byte_;
}

bool Ch422gShadow::get_pin(uint8_t exio_bit) const noexcept {
    if (exio_bit >= 8u) {
        return false;
    }
    return (out_byte_ & static_cast<uint8_t>(1u << exio_bit)) != 0u;
}

// ============================================================================
// 3. CreditWindow
// ============================================================================

CreditWindow::CreditWindow(uint32_t initial_control,
                           uint32_t initial_bulk,
                           uint32_t max_credits) noexcept
    : max_(max_credits == 0u ? 1u : max_credits) {
    reset(initial_control, initial_bulk);
}

void CreditWindow::reset(uint32_t control_credits, uint32_t bulk_credits) noexcept {
    control_ = control_credits > max_ ? max_ : control_credits;
    bulk_    = bulk_credits > max_ ? max_ : bulk_credits;
}

uint32_t CreditWindow::available(CreditLane lane) const noexcept {
    return lane == CreditLane::Control ? control_ : bulk_;
}

bool CreditWindow::can_send(CreditLane lane) const noexcept {
    return available(lane) > 0u;
}

bool CreditWindow::try_consume(CreditLane lane) noexcept {
    uint32_t& slot = (lane == CreditLane::Control) ? control_ : bulk_;
    if (slot == 0u) {
        return false;
    }
    --slot;
    return true;
}

void CreditWindow::grant(CreditLane lane, uint32_t additional) noexcept {
    uint32_t& slot = (lane == CreditLane::Control) ? control_ : bulk_;
    if (additional >= max_ || slot >= max_ - additional) {
        slot = max_;
    } else {
        slot += additional;
    }
}

// ============================================================================
// 4. SerialModeMux
// ============================================================================

SerialModeMux::SerialModeMux(bool start_in_recovery) noexcept
    : mode_(start_in_recovery ? SerialMode::Recovery : SerialMode::Discovery) {}

bool SerialModeMux::enter_provisioning(uint64_t now_ms, bool explicit_or_first_boot) noexcept {
    if (!explicit_or_first_boot) {
        return false;
    }
    if (mode_ == SerialMode::Connected || mode_ == SerialMode::Bootloader) {
        return false;
    }
    mode_                 = SerialMode::Provisioning;
    provisioning_start_ms_ = now_ms;
    return true;
}

void SerialModeMux::tick(uint64_t now_ms, uint32_t provisioning_timeout_ms) noexcept {
    if (mode_ == SerialMode::Provisioning && provisioning_timeout_ms > 0u) {
        const uint64_t elapsed = (now_ms >= provisioning_start_ms_)
                                     ? (now_ms - provisioning_start_ms_)
                                     : 0u;
        if (elapsed >= provisioning_timeout_ms) {
            mode_ = SerialMode::Discovery;
        }
    }
}

void SerialModeMux::exit_provisioning() noexcept {
    if (mode_ == SerialMode::Provisioning) {
        mode_ = SerialMode::Discovery;
    }
}

bool SerialModeMux::on_authenticated_session() noexcept {
    if (mode_ == SerialMode::Bootloader) {
        return false;
    }
    mode_ = SerialMode::Connected;
    return true;
}

void SerialModeMux::on_session_closed() noexcept {
    if (mode_ == SerialMode::Connected) {
        mode_ = SerialMode::Discovery;
    }
}

void SerialModeMux::enter_recovery() noexcept {
    if (mode_ != SerialMode::Bootloader) {
        mode_ = SerialMode::Recovery;
    }
}

bool SerialModeMux::request_bootloader(uint32_t confirm_magic,
                                       bool over_usb,
                                       bool physical_confirmed) noexcept {
    if (confirm_magic != kBootloaderMagic) {
        return false;
    }
    if (!over_usb && !physical_confirmed) {
        return false;  // Rejected over Wi-Fi without physical confirmation
    }
    mode_ = SerialMode::Bootloader;
    return true;
}

}  // namespace openplaten
