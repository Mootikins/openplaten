#pragma once

#include <cstdint>
#include <span>

#include "driver/i2c_master.h"
#include "esp_adc/adc_cali.h"
#include "esp_adc/adc_oneshot.h"
#include "sdkconfig.h"

#include "openplaten/cbor_codec.hpp"

#ifndef CONFIG_OPENPLATEN_BAT_ADC_GPIO
#define CONFIG_OPENPLATEN_BAT_ADC_GPIO -1
#endif

#ifndef CONFIG_OPENPLATEN_BAT_ADC_DIVIDER_X100
#define CONFIG_OPENPLATEN_BAT_ADC_DIVIDER_X100 300
#endif

namespace openplaten::hal {

class IoExpander;

/// Pluggable battery/power telemetry interface (ARCHITECTURE.md Section 3.4).
/// Implementations MUST report honest std::nullopt fields when hardware cannot
/// directly measure a property (never synthesize fake 100% SOC or VBAT readings).
class BatterySource {
public:
    virtual ~BatterySource() noexcept = default;

    /// Sample current power state at monotonic timestamp `now_ms`.
    [[nodiscard]] virtual PowerTelemetry sample(uint64_t now_ms) noexcept = 0;
};

/// Default v1 implementation for stock Waveshare ESP32-S3-Touch-LCD-5 / 5B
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

enum class BatteryBackend : uint8_t {
    PowerStateOnly = 0,
    Bq27441,
    Lc709203f,
    AdcDivider,
    Ch32v003Adc,
};

/// Auto-detecting battery telemetry source (ARCHITECTURE.md Section 3.4).
///
/// Boot probe order (strictly non-intrusive; NEVER probes CH422G range 0x20..0x3F):
///   1. TI BQ27441 fuel gauge @ 0x55 (Voltage 0x04, AverageCurrent 0x10, SOC 0x1C)
///   2. ON Semi LC709203F fuel gauge @ 0x0B (Wake 0x15=0x0001, CellVoltage 0x09, ITE 0x0F + PEC)
///   3. CH32V003 onboard battery ADC @ 0x24 reg 0x06 (on boards with `kHasCh32v003BatteryAdc`)
///   4. Opt-in Kconfig ADC resistor divider (`CONFIG_OPENPLATEN_BAT_ADC_GPIO >= 0`, e.g. GPIO6 / AD)
///   5. Fallback to `PowerStateOnlySource` (`usb_bus_active`, honest `std::nullopt` SOC)
class CompositeBatterySource final : public BatterySource {
public:
    CompositeBatterySource() noexcept = default;
    ~CompositeBatterySource() noexcept override;

    CompositeBatterySource(const CompositeBatterySource&)            = delete;
    CompositeBatterySource& operator=(const CompositeBatterySource&) = delete;

    /// Probe safe external fuel gauges once at boot (plus CH32V003 ADC on 7B or optional VBAT ADC GPIO).
    void init(i2c_master_bus_handle_t i2c_bus,
              IoExpander* io_expander = nullptr,
              int adc_gpio            = CONFIG_OPENPLATEN_BAT_ADC_GPIO,
              int divider_x100        = CONFIG_OPENPLATEN_BAT_ADC_DIVIDER_X100) noexcept;

    /// Release any I2C / ADC driver handles.
    void deinit() noexcept;

    [[nodiscard]] PowerTelemetry sample(uint64_t now_ms) noexcept override;
    [[nodiscard]] BatteryBackend active_backend() const noexcept { return backend_; }

    /// SMBus CRC-8/ATM (poly 0x07, init 0x00) used by LC709203F PEC frames.
    [[nodiscard]] static uint8_t smbus_crc8(std::span<const uint8_t> data) noexcept;

    /// Piecewise-linear 1S Li-ion voltage-to-SOC lookup (3.30V = 0% .. 4.18V = 100%).
    [[nodiscard]] static uint8_t liion_1s_mv_to_soc_pct(uint16_t voltage_mv) noexcept;

private:
    [[nodiscard]] bool probe_and_init_bq27441(i2c_master_bus_handle_t i2c_bus) noexcept;
    [[nodiscard]] bool probe_and_init_lc709203f(i2c_master_bus_handle_t i2c_bus) noexcept;
    [[nodiscard]] bool probe_and_init_ch32v003_adc(IoExpander* io_expander) noexcept;
    [[nodiscard]] bool init_adc_divider(int adc_gpio, int divider_x100) noexcept;

    [[nodiscard]] bool bq27441_read_u16(uint8_t cmd, uint16_t& out) const noexcept;
    [[nodiscard]] bool lc709203f_write_u16(uint8_t reg, uint16_t val) const noexcept;
    [[nodiscard]] bool lc709203f_read_u16(uint8_t reg, uint16_t& out) const noexcept;

    [[nodiscard]] bool sample_bq27441(PowerTelemetry& out) const noexcept;
    [[nodiscard]] bool sample_lc709203f(PowerTelemetry& out) const noexcept;
    [[nodiscard]] bool sample_ch32v003_adc(PowerTelemetry& out) const noexcept;
    [[nodiscard]] bool sample_adc_divider(PowerTelemetry& out) const noexcept;

    PowerStateOnlySource fallback_{};
    BatteryBackend backend_ = BatteryBackend::PowerStateOnly;

    // I2C fuel gauge handle (shared IDF 5.5 i2c_master bus)
    i2c_master_dev_handle_t i2c_dev_ = nullptr;

    // Non-owning CH32V003 IO expander pointer (LCD-7B onboard battery ADC @ reg 0x06)
    IoExpander* io_expander_ = nullptr;

    // Optional VBAT ADC oneshot + calibration handles
    adc_oneshot_unit_handle_t adc_handle_ = nullptr;
    adc_cali_handle_t adc_cali_           = nullptr;
    adc_unit_t adc_unit_                  = ADC_UNIT_1;
    adc_channel_t adc_chan_               = ADC_CHANNEL_0;
    int adc_divider_x100_                 = 300;
    bool adc_cali_curve_fitting_          = false;

    // Short-lived cache for transient I2C/ADC bus contention
    bool has_last_valid_          = false;
    uint64_t last_valid_ms_       = 0;
    PowerTelemetry last_valid_{};
};

}  // namespace openplaten::hal
