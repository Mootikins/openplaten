#include "hal/power_telemetry.hpp"

#include "driver/usb_serial_jtag.h"

namespace cyd::hal {

PowerTelemetry PowerStateOnlySource::sample(uint64_t now_ms) noexcept {
    PowerTelemetry t{};
    t.battery_present    = std::nullopt;
    t.external_power     = std::nullopt;
    t.charging           = std::nullopt;
    t.usb_bus_active     = usb_serial_jtag_is_connected();
    t.voltage_mv         = std::nullopt;
    t.current_ma         = std::nullopt;
    t.state_of_charge    = std::nullopt;
    t.measurement_source = MeasurementSource::None;
    t.sample_age_ms      = 0u;
    last_sample_ms_      = now_ms;
    return t;
}

}  // namespace cyd::hal
