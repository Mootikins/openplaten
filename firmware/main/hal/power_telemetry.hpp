#pragma once

#include <cstdint>

#include "cyd/cbor_codec.hpp"

namespace cyd::hal {

/// Pluggable battery/power telemetry interface (ARCHITECTURE.md Section 3.4).
/// Implementations MUST report honest std::nullopt fields when hardware cannot
/// directly measure a property (never synthesize fake 100% SOC or VBAT readings).
class BatterySource {
public:
    virtual ~BatterySource() noexcept = default;

    /// Sample current power state at monotonic timestamp `now_ms`.
    [[nodiscard]] virtual PowerTelemetry sample(uint64_t now_ms) noexcept = 0;
};

/// Default v1 implementation for stock Waveshare ESP32-S3-Touch-LCD-5 Rev 1.2
/// (autonomous CS8501 charger without confirmed VBAT ADC or I2C fuel gauge).
///
/// Reports `usb_bus_active` via `usb_serial_jtag_is_connected()` (SOF activity only)
/// and honestly leaves battery_present, external_power, charging, voltage_mv,
/// current_ma, and state_of_charge as std::nullopt.
class PowerStateOnlySource final : public BatterySource {
public:
    PowerStateOnlySource() noexcept = default;

    [[nodiscard]] PowerTelemetry sample(uint64_t now_ms) noexcept override;

private:
    uint64_t last_sample_ms_ = 0;
};

}  // namespace cyd::hal
