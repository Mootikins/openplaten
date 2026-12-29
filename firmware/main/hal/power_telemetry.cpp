#include "hal/power_telemetry.hpp"

#include <array>
#include <cstddef>

#include "driver/usb_serial_jtag.h"
#include "esp_adc/adc_cali_scheme.h"
#include "esp_err.h"
#include "esp_log.h"
#include "esp_rom_sys.h"

#include "board_profile.hpp"
#include "hal/io_expander.hpp"
#include "openplaten/state_machines.hpp"

namespace openplaten::hal {

namespace {

constexpr const char* kTag = "openplaten_pwr";

// TI BQ27441 standard command registers (little-endian u16 / i16)
constexpr uint8_t kBq27441RegVoltage        = 0x04u;  // mV (u16)
constexpr uint8_t kBq27441RegAverageCurrent = 0x10u;  // mA (i16, >0 charging, <0 discharging)
constexpr uint8_t kBq27441RegStateOfCharge  = 0x1Cu;  // % (0..100)

// ON Semi LC709203F SMBus registers (little-endian u16 + CRC-8 PEC)
constexpr uint8_t  kLc709203fRegCellVoltage = 0x09u;  // mV (u16)
constexpr uint8_t  kLc709203fRegIte         = 0x0Fu;  // 0.1% units (0..1000)
constexpr uint8_t  kLc709203fRegPowerMode   = 0x15u;  // 0x0001 = Operational, 0x0002 = Sleep
constexpr uint16_t kLc709203fModeActive     = 0x0001u;

constexpr uint64_t kMaxStaleCacheMs   = 60'000u;
constexpr int      kAdcAvgSamples     = 8;
constexpr int      kCh32AdcAvgSamples = 4;

/// Reject any GPIO owned by RGB LCD, shared I2C, touch IRQ, USB, CAN, or microSD.
[[nodiscard]] bool is_board_reserved_gpio(int gpio) noexcept {
    namespace b = board::active;
    if (gpio == b::kPinI2cSda || gpio == b::kPinI2cScl ||
        gpio == b::kPinTpIrq ||
        gpio == b::kPinLcdDe || gpio == b::kPinLcdVsync ||
        gpio == b::kPinLcdHsync || gpio == b::kPinLcdPclk ||
        (b::kPinLcdDisp >= 0 && gpio == b::kPinLcdDisp) ||
        gpio == b::kPinUsbDn || gpio == b::kPinUsbDp ||
        gpio == b::kPinCanTx || gpio == b::kPinCanRx ||
        gpio == b::kPinSdMosi || gpio == b::kPinSdSck || gpio == b::kPinSdMiso) {
        return true;
    }
    for (int pin : b::kLcdDataPins) {
        if (gpio == pin) {
            return true;
        }
    }
    return false;
}

}  // namespace

// ============================================================================
// PowerStateOnlySource (Honest Fallback)
// ============================================================================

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

// ============================================================================
// Pure Helpers (SMBus CRC-8 PEC + 1S Li-ion Voltage->SOC Curve)
// ============================================================================

uint8_t CompositeBatterySource::smbus_crc8(std::span<const uint8_t> data) noexcept {
    uint8_t crc = 0x00u;
    for (uint8_t byte : data) {
        crc ^= byte;
        for (int bit = 0; bit < 8; ++bit) {
            if ((crc & 0x80u) != 0u) {
                crc = static_cast<uint8_t>((crc << 1u) ^ 0x07u);
            } else {
                crc = static_cast<uint8_t>(crc << 1u);
            }
        }
    }
    return crc;
}

uint8_t CompositeBatterySource::liion_1s_mv_to_soc_pct(uint16_t voltage_mv) noexcept {
    struct CurvePoint {
        uint16_t mv;
        uint8_t soc;
    };
    // Piecewise-linear 1S Li-ion curve (3.30V = 0% .. 4.18V = 100%)
    static constexpr CurvePoint kCurve[] = {
        {3300u,   0u},
        {3500u,   5u},
        {3620u,  10u},
        {3680u,  20u},
        {3730u,  30u},
        {3770u,  40u},
        {3810u,  50u},
        {3870u,  60u},
        {3940u,  70u},
        {4010u,  80u},
        {4090u,  90u},
        {4180u, 100u},
    };
    constexpr size_t kCount = sizeof(kCurve) / sizeof(kCurve[0]);

    if (voltage_mv <= kCurve[0].mv) {
        return 0u;
    }
    if (voltage_mv >= kCurve[kCount - 1u].mv) {
        return 100u;
    }

    for (size_t i = 1u; i < kCount; ++i) {
        if (voltage_mv <= kCurve[i].mv) {
            const uint32_t v0   = kCurve[i - 1u].mv;
            const uint32_t v1   = kCurve[i].mv;
            const uint32_t s0   = kCurve[i - 1u].soc;
            const uint32_t s1   = kCurve[i].soc;
            const uint32_t span = v1 - v0;
            const uint32_t num  = (static_cast<uint32_t>(voltage_mv) - v0) * (s1 - s0);
            const uint32_t soc  = s0 + (num + span / 2u) / span;
            return static_cast<uint8_t>(soc > 100u ? 100u : soc);
        }
    }
    return 100u;
}

// ============================================================================
// CompositeBatterySource Lifecycle & Safe Boot Auto-Detect
// ============================================================================

CompositeBatterySource::~CompositeBatterySource() noexcept {
    deinit();
}

void CompositeBatterySource::deinit() noexcept {
    if (i2c_dev_ != nullptr) {
        (void)i2c_master_bus_rm_device(i2c_dev_);
        i2c_dev_ = nullptr;
    }
    if (adc_cali_ != nullptr) {
#if ADC_CALI_SCHEME_CURVE_FITTING_SUPPORTED
        if (adc_cali_curve_fitting_) {
            (void)adc_cali_delete_scheme_curve_fitting(adc_cali_);
        }
#endif
#if ADC_CALI_SCHEME_LINE_FITTING_SUPPORTED
        if (!adc_cali_curve_fitting_) {
            (void)adc_cali_delete_scheme_line_fitting(adc_cali_);
        }
#endif
        adc_cali_               = nullptr;
        adc_cali_curve_fitting_ = false;
    }
    if (adc_handle_ != nullptr) {
        (void)adc_oneshot_del_unit(adc_handle_);
        adc_handle_ = nullptr;
    }
    io_expander_    = nullptr;
    backend_        = BatteryBackend::PowerStateOnly;
    has_last_valid_ = false;
    last_valid_ms_  = 0u;
}

void CompositeBatterySource::init(i2c_master_bus_handle_t i2c_bus,
                                  IoExpander* io_expander,
                                  int adc_gpio,
                                  int divider_x100) noexcept {
    deinit();

    // 1. Probe ONLY safe non-CH422G I2C fuel gauges (0x55 BQ27441, 0x0B LC709203F).
    //    NEVER touch 0x20..0x3F (CH422G address range!).
    if (i2c_bus != nullptr) {
        if (probe_and_init_bq27441(i2c_bus)) {
            backend_ = BatteryBackend::Bq27441;
            return;
        }
        if (probe_and_init_lc709203f(i2c_bus)) {
            backend_ = BatteryBackend::Lc709203f;
            return;
        }
    }

    // 2. CH32V003 onboard battery ADC (Waveshare ESP32-S3-Touch-LCD-7B @ 0x24 reg 0x06)
    if constexpr (board::active::kHasCh32v003BatteryAdc) {
        if (probe_and_init_ch32v003_adc(io_expander)) {
            backend_ = BatteryBackend::Ch32v003Adc;
            return;
        }
    }

    // 3. Opt-in Kconfig VBAT resistor-divider ADC (disabled by default on stock Waveshare PCB)
    if (adc_gpio >= 0 && init_adc_divider(adc_gpio, divider_x100)) {
        backend_ = BatteryBackend::AdcDivider;
        return;
    }

    // 4. Honest fallback: no sensor present -> never fake battery percentage!
    backend_ = BatteryBackend::PowerStateOnly;
    ESP_LOGI(kTag,
             "No external I2C fuel gauge (0x55/0x0B) or VBAT ADC configured; "
             "using PowerStateOnlySource (honest nullopt SOC)");
}

// ============================================================================
// BQ27441 @ 0x55
// ============================================================================

bool CompositeBatterySource::bq27441_read_u16(uint8_t cmd, uint16_t& out) const noexcept {
    if (i2c_dev_ == nullptr) {
        return false;
    }
    uint8_t rx[2]{};
    const esp_err_t err = i2c_master_transmit_receive(
        i2c_dev_, &cmd, 1u, rx, sizeof(rx), board::active::kI2cTimeoutMs);
    // Honor TI BQ27441 bus-free time t_BUF >= 66 us between consecutive transactions.
    esp_rom_delay_us(70u);
    if (err != ESP_OK) {
        return false;
    }
    out = static_cast<uint16_t>(static_cast<uint16_t>(rx[0]) |
                                (static_cast<uint16_t>(rx[1]) << 8u));
    return true;
}

bool CompositeBatterySource::probe_and_init_bq27441(i2c_master_bus_handle_t i2c_bus) noexcept {
    namespace b = board::active;
    if (!openplaten::Ch422gShadow::is_safe_probe_addr(b::kAddrBq27441)) {
        return false;
    }
    if (i2c_master_probe(i2c_bus, b::kAddrBq27441, b::kI2cTimeoutMs) != ESP_OK) {
        return false;
    }

    i2c_device_config_t dev_cfg{};
    dev_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
    dev_cfg.device_address  = b::kAddrBq27441;
    dev_cfg.scl_speed_hz    = b::kI2cProbeClockHz;  // 100 kHz for robust external wiring

    if (i2c_master_bus_add_device(i2c_bus, &dev_cfg, &i2c_dev_) != ESP_OK) {
        i2c_dev_ = nullptr;
        return false;
    }

    uint16_t v_mv = 0u;
    uint16_t soc  = 0u;
    if (!bq27441_read_u16(kBq27441RegVoltage, v_mv) ||
        !bq27441_read_u16(kBq27441RegStateOfCharge, soc) ||
        soc > 100u) {
        ESP_LOGW(kTag, "I2C 0x%02X ACKed but failed BQ27441 register sanity check (v=%u, soc=%u)",
                 b::kAddrBq27441, static_cast<unsigned>(v_mv), static_cast<unsigned>(soc));
        (void)i2c_master_bus_rm_device(i2c_dev_);
        i2c_dev_ = nullptr;
        return false;
    }

    ESP_LOGI(kTag, "Battery fuel gauge detected: BQ27441 @ 0x%02X (%u mV, %u%%)",
             b::kAddrBq27441, static_cast<unsigned>(v_mv), static_cast<unsigned>(soc));
    return true;
}

bool CompositeBatterySource::sample_bq27441(PowerTelemetry& out) const noexcept {
    uint16_t v_mv     = 0u;
    uint16_t raw_curr = 0u;
    uint16_t raw_soc  = 0u;
    if (!bq27441_read_u16(kBq27441RegVoltage, v_mv) ||
        !bq27441_read_u16(kBq27441RegAverageCurrent, raw_curr) ||
        !bq27441_read_u16(kBq27441RegStateOfCharge, raw_soc)) {
        return false;
    }

    const int16_t avg_curr_ma = static_cast<int16_t>(raw_curr);
    const bool usb_active     = usb_serial_jtag_is_connected();
    const bool bat_present    = (v_mv >= 1500u && v_mv <= 5500u);
    const bool is_charging    = (avg_curr_ma > 10);

    out                    = PowerTelemetry{};
    out.usb_bus_active     = usb_active;
    out.battery_present    = bat_present;
    out.measurement_source = MeasurementSource::FuelGaugeI2c;
    out.sample_age_ms      = 0u;

    if (bat_present) {
        out.voltage_mv      = v_mv;
        out.current_ma      = static_cast<int32_t>(avg_curr_ma);
        out.state_of_charge = static_cast<uint8_t>(raw_soc > 100u ? 100u : raw_soc);
        out.charging        = is_charging;
        if (usb_active || is_charging) {
            out.external_power = true;
        } else if (avg_curr_ma < -10) {
            out.external_power = false;
        }
    }
    return true;
}

// ============================================================================
// LC709203F @ 0x0B (SMBus Word Write/Read with CRC-8 PEC)
// ============================================================================

bool CompositeBatterySource::lc709203f_write_u16(uint8_t reg, uint16_t val) const noexcept {
    if (i2c_dev_ == nullptr) {
        return false;
    }
    const uint8_t lo = static_cast<uint8_t>(val & 0xFFu);
    const uint8_t hi = static_cast<uint8_t>((val >> 8u) & 0xFFu);
    const std::array<uint8_t, 4> crc_input = {
        static_cast<uint8_t>(board::active::kAddrLc709203f << 1u),
        reg,
        lo,
        hi,
    };
    const uint8_t pec = smbus_crc8(crc_input);
    const uint8_t tx[4] = {reg, lo, hi, pec};
    return i2c_master_transmit(i2c_dev_, tx, sizeof(tx), board::active::kI2cTimeoutMs) == ESP_OK;
}

bool CompositeBatterySource::lc709203f_read_u16(uint8_t reg, uint16_t& out) const noexcept {
    if (i2c_dev_ == nullptr) {
        return false;
    }
    uint8_t rx[3]{};  // [lo, hi, pec]
    const esp_err_t err = i2c_master_transmit_receive(
        i2c_dev_, &reg, 1u, rx, sizeof(rx), board::active::kI2cTimeoutMs);
    if (err != ESP_OK) {
        return false;
    }
    const std::array<uint8_t, 5> crc_input = {
        static_cast<uint8_t>(board::active::kAddrLc709203f << 1u),
        reg,
        static_cast<uint8_t>((board::active::kAddrLc709203f << 1u) | 0x01u),
        rx[0],
        rx[1],
    };
    if (smbus_crc8(crc_input) != rx[2]) {
        return false;
    }
    out = static_cast<uint16_t>(static_cast<uint16_t>(rx[0]) |
                                (static_cast<uint16_t>(rx[1]) << 8u));
    return true;
}

bool CompositeBatterySource::probe_and_init_lc709203f(i2c_master_bus_handle_t i2c_bus) noexcept {
    namespace b = board::active;
    if (!openplaten::Ch422gShadow::is_safe_probe_addr(b::kAddrLc709203f)) {
        return false;
    }
    if (i2c_master_probe(i2c_bus, b::kAddrLc709203f, b::kI2cTimeoutMs) != ESP_OK) {
        // A sleeping or POR LC709203F may NACK the first I2C address phase while waking its
        // I2C interface; wait 2 ms and retry once before concluding it is absent.
        esp_rom_delay_us(2000u);
        if (i2c_master_probe(i2c_bus, b::kAddrLc709203f, b::kI2cTimeoutMs) != ESP_OK) {
            return false;
        }
    }

    i2c_device_config_t dev_cfg{};
    dev_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
    dev_cfg.device_address  = b::kAddrLc709203f;
    dev_cfg.scl_speed_hz    = b::kI2cProbeClockHz;  // 100 kHz (LC709203F SMBus safe)

    if (i2c_master_bus_add_device(i2c_bus, &dev_cfg, &i2c_dev_) != ESP_OK) {
        i2c_dev_ = nullptr;
        return false;
    }

    // Wake LC709203F into Operational Power Mode (0x15 = 0x0001 with CRC-8 PEC).
    // Retry once in case the first write only woke the IC from deep sleep.
    if (!lc709203f_write_u16(kLc709203fRegPowerMode, kLc709203fModeActive)) {
        (void)lc709203f_write_u16(kLc709203fRegPowerMode, kLc709203fModeActive);
    }

    uint16_t v_mv = 0u;
    uint16_t ite  = 0u;
    if (!lc709203f_read_u16(kLc709203fRegCellVoltage, v_mv) ||
        !lc709203f_read_u16(kLc709203fRegIte, ite) ||
        ite > 1000u) {
        ESP_LOGW(kTag, "I2C 0x%02X ACKed but failed LC709203F PEC/register check (v=%u, ite=%u)",
                 b::kAddrLc709203f, static_cast<unsigned>(v_mv), static_cast<unsigned>(ite));
        (void)i2c_master_bus_rm_device(i2c_dev_);
        i2c_dev_ = nullptr;
        return false;
    }

    const uint8_t soc_pct = static_cast<uint8_t>((ite + 5u) / 10u);
    ESP_LOGI(kTag, "Battery fuel gauge detected: LC709203F @ 0x%02X (%u mV, %u%%)",
             b::kAddrLc709203f, static_cast<unsigned>(v_mv), static_cast<unsigned>(soc_pct));
    return true;
}

bool CompositeBatterySource::sample_lc709203f(PowerTelemetry& out) const noexcept {
    uint16_t v_mv = 0u;
    uint16_t ite  = 0u;
    if (!lc709203f_read_u16(kLc709203fRegCellVoltage, v_mv) ||
        !lc709203f_read_u16(kLc709203fRegIte, ite)) {
        return false;
    }

    const bool bat_present = (v_mv >= 1500u && v_mv <= 5500u);
    const uint32_t soc_u32 = (static_cast<uint32_t>(ite) + 5u) / 10u;

    out                    = PowerTelemetry{};
    out.usb_bus_active     = usb_serial_jtag_is_connected();
    out.battery_present    = bat_present;
    out.external_power     = std::nullopt;
    out.charging           = std::nullopt;  // LC709203F has no current sense register
    out.current_ma         = std::nullopt;
    out.measurement_source = MeasurementSource::FuelGaugeI2c;
    out.sample_age_ms      = 0u;

    if (bat_present) {
        out.voltage_mv      = v_mv;
        out.state_of_charge = static_cast<uint8_t>(soc_u32 > 100u ? 100u : soc_u32);
    }
    return true;
}

// ============================================================================
// CH32V003 Onboard Battery ADC (LCD-7B @ 0x24 reg 0x06, 10-bit 3.3V ref 3:1)
// ============================================================================

bool CompositeBatterySource::probe_and_init_ch32v003_adc(IoExpander* io_expander) noexcept {
    if (io_expander == nullptr || !io_expander->is_initialized()) {
        return false;
    }
    uint16_t raw = 0u;
    if (io_expander->read_adc_raw(raw) != ESP_OK) {
        ESP_LOGW(kTag, "CH32V003 battery ADC probe read failed; falling back");
        return false;
    }
    io_expander_ = io_expander;

    PowerTelemetry probe_sample{};
    if (sample_ch32v003_adc(probe_sample)) {
        if (probe_sample.state_of_charge.has_value()) {
            ESP_LOGI(kTag,
                     "CH32V003 onboard battery ADC enabled (%u mV, %u%%)",
                     static_cast<unsigned>(probe_sample.voltage_mv.value_or(0u)),
                     static_cast<unsigned>(*probe_sample.state_of_charge));
        } else {
            ESP_LOGI(kTag,
                     "CH32V003 onboard battery ADC enabled (%u mV, no battery in 2.5..4.5V range)",
                     static_cast<unsigned>(probe_sample.voltage_mv.value_or(0u)));
        }
    }
    return true;
}

bool CompositeBatterySource::sample_ch32v003_adc(PowerTelemetry& out) const noexcept {
    if (io_expander_ == nullptr || !io_expander_->is_initialized()) {
        return false;
    }

    uint32_t raw_sum = 0u;
    int valid_reads  = 0;
    for (int i = 0; i < kCh32AdcAvgSamples; ++i) {
        uint16_t raw = 0u;
        if (io_expander_->read_adc_raw(raw) == ESP_OK) {
            if (raw > 1023u) {
                raw = 1023u;
            }
            raw_sum += raw;
            ++valid_reads;
        }
    }
    if (valid_reads == 0) {
        return false;
    }

    const uint32_t avg_raw =
        (raw_sum + static_cast<uint32_t>(valid_reads) / 2u) / static_cast<uint32_t>(valid_reads);
    const uint16_t voltage_mv = static_cast<uint16_t>((avg_raw * 9900u) / 1023u);

    out                    = PowerTelemetry{};
    out.usb_bus_active     = usb_serial_jtag_is_connected();
    out.external_power     = std::nullopt;
    out.charging           = std::nullopt;  // Voltage ADC alone cannot measure charge current
    out.current_ma         = std::nullopt;
    out.measurement_source = MeasurementSource::AdcDivider;
    out.sample_age_ms      = 0u;
    out.battery_present    = (voltage_mv >= 2500u);
    out.voltage_mv         = voltage_mv;
    if (voltage_mv >= 2500u && voltage_mv <= 4500u) {
        out.state_of_charge = liion_1s_mv_to_soc_pct(voltage_mv);
    } else {
        out.state_of_charge = std::nullopt;
    }
    return true;
}

// ============================================================================
// Opt-in Calibrated VBAT ADC Divider (`CONFIG_OPENPLATEN_BAT_ADC_GPIO >= 0`)
// ============================================================================

bool CompositeBatterySource::init_adc_divider(int adc_gpio, int divider_x100) noexcept {
    if (adc_gpio < 0) {
        return false;
    }
    if (divider_x100 < 100 || divider_x100 > 1000) {
        ESP_LOGW(kTag, "Invalid VBAT ADC divider ratio x100=%d (expected 100..1000); clamping to 300",
                 divider_x100);
        divider_x100 = 300;
    }

    if (is_board_reserved_gpio(adc_gpio)) {
        ESP_LOGE(kTag,
                 "Rejecting CONFIG_OPENPLATEN_BAT_ADC_GPIO=%d: pin is reserved by board peripherals "
                 "(RGB/I2C/Touch/USB/SD/CAN); GPIO6 (AD) is the free ADC1 pin on Waveshare LCD-5/5B",
                 adc_gpio);
        return false;
    }

    if (adc_oneshot_io_to_channel(adc_gpio, &adc_unit_, &adc_chan_) != ESP_OK) {
        ESP_LOGW(kTag, "CONFIG_OPENPLATEN_BAT_ADC_GPIO=%d is not a valid ESP32-S3 ADC pin", adc_gpio);
        return false;
    }
    if (adc_unit_ != ADC_UNIT_1) {
        ESP_LOGE(kTag,
                 "Rejecting CONFIG_OPENPLATEN_BAT_ADC_GPIO=%d: resolves to ADC2 (conflicts with Wi-Fi); "
                 "only ADC1 pins (e.g. GPIO6 / AD) are permitted",
                 adc_gpio);
        return false;
    }

    adc_oneshot_unit_init_cfg_t unit_cfg{};
    unit_cfg.unit_id  = adc_unit_;
    unit_cfg.clk_src  = ADC_RTC_CLK_SRC_DEFAULT;
    unit_cfg.ulp_mode = ADC_ULP_MODE_DISABLE;
    if (adc_oneshot_new_unit(&unit_cfg, &adc_handle_) != ESP_OK) {
        ESP_LOGW(kTag, "adc_oneshot_new_unit failed for GPIO%d", adc_gpio);
        adc_handle_ = nullptr;
        return false;
    }

    adc_oneshot_chan_cfg_t chan_cfg{};
    chan_cfg.atten    = ADC_ATTEN_DB_12;
    chan_cfg.bitwidth = ADC_BITWIDTH_DEFAULT;
    if (adc_oneshot_config_channel(adc_handle_, adc_chan_, &chan_cfg) != ESP_OK) {
        ESP_LOGW(kTag, "adc_oneshot_config_channel failed for GPIO%d", adc_gpio);
        (void)adc_oneshot_del_unit(adc_handle_);
        adc_handle_ = nullptr;
        return false;
    }

    bool calibrated = false;
#if ADC_CALI_SCHEME_CURVE_FITTING_SUPPORTED
    {
        adc_cali_curve_fitting_config_t cali_cfg{};
        cali_cfg.unit_id  = adc_unit_;
        cali_cfg.chan     = adc_chan_;
        cali_cfg.atten    = ADC_ATTEN_DB_12;
        cali_cfg.bitwidth = ADC_BITWIDTH_DEFAULT;
        if (adc_cali_create_scheme_curve_fitting(&cali_cfg, &adc_cali_) == ESP_OK) {
            calibrated              = true;
            adc_cali_curve_fitting_ = true;
        }
    }
#endif
#if ADC_CALI_SCHEME_LINE_FITTING_SUPPORTED
    if (!calibrated) {
        adc_cali_line_fitting_config_t cali_cfg{};
        cali_cfg.unit_id  = adc_unit_;
        cali_cfg.atten    = ADC_ATTEN_DB_12;
        cali_cfg.bitwidth = ADC_BITWIDTH_DEFAULT;
        if (adc_cali_create_scheme_line_fitting(&cali_cfg, &adc_cali_) == ESP_OK) {
            calibrated              = true;
            adc_cali_curve_fitting_ = false;
        }
    }
#endif
    if (!calibrated) {
        ESP_LOGW(kTag, "ADC eFuse calibration unavailable for GPIO%d; using linear raw fallback",
                 adc_gpio);
    }

    adc_divider_x100_ = divider_x100;

    PowerTelemetry probe_sample{};
    if (sample_adc_divider(probe_sample) && probe_sample.voltage_mv.has_value()) {
        ESP_LOGI(kTag,
                 "VBAT ADC divider enabled on GPIO%d (ratio=%.2f:1, cali=%s, initial=%u mV / %u%%)",
                 adc_gpio,
                 static_cast<double>(divider_x100) / 100.0,
                 calibrated ? "yes" : "raw",
                 static_cast<unsigned>(*probe_sample.voltage_mv),
                 static_cast<unsigned>(probe_sample.state_of_charge.value_or(0u)));
    } else {
        ESP_LOGI(kTag,
                 "VBAT ADC divider enabled on GPIO%d (ratio=%.2f:1, cali=%s, no battery voltage detected yet)",
                 adc_gpio,
                 static_cast<double>(divider_x100) / 100.0,
                 calibrated ? "yes" : "raw");
    }
    return true;
}

bool CompositeBatterySource::sample_adc_divider(PowerTelemetry& out) const noexcept {
    if (adc_handle_ == nullptr) {
        return false;
    }

    int64_t raw_sum = 0;
    int valid_reads = 0;
    for (int i = 0; i < kAdcAvgSamples; ++i) {
        int raw = 0;
        if (adc_oneshot_read(adc_handle_, adc_chan_, &raw) == ESP_OK) {
            raw_sum += raw;
            ++valid_reads;
        }
    }
    if (valid_reads == 0) {
        return false;
    }
    const int avg_raw = static_cast<int>((raw_sum + valid_reads / 2) / valid_reads);

    int pin_mv = 0;
    if (adc_cali_ != nullptr) {
        if (adc_cali_raw_to_voltage(adc_cali_, avg_raw, &pin_mv) != ESP_OK) {
            return false;
        }
    } else {
        // Fallback linear approximation for 12-bit ADC @ 12 dB attenuation (~3100 mV full scale)
        pin_mv = (avg_raw * 3100) / 4095;
    }
    if (pin_mv < 0) {
        pin_mv = 0;
    }

    const uint32_t vbat_mv =
        (static_cast<uint32_t>(pin_mv) * static_cast<uint32_t>(adc_divider_x100_) + 50u) / 100u;

    out                    = PowerTelemetry{};
    out.usb_bus_active     = usb_serial_jtag_is_connected();
    out.external_power     = std::nullopt;
    out.charging           = std::nullopt;  // Voltage divider alone cannot measure charge current
    out.current_ma         = std::nullopt;
    out.measurement_source = MeasurementSource::AdcDivider;
    out.sample_age_ms      = 0u;

    if (vbat_mv >= 2000u && vbat_mv <= 5000u) {
        const uint16_t clamped_mv = static_cast<uint16_t>(vbat_mv);
        out.battery_present       = true;
        out.voltage_mv            = clamped_mv;
        out.state_of_charge       = liion_1s_mv_to_soc_pct(clamped_mv);
    } else {
        out.battery_present = false;
        out.voltage_mv      = std::nullopt;
        out.state_of_charge = std::nullopt;
    }
    return true;
}

// ============================================================================
// Unified Sample Dispatch
// ============================================================================

PowerTelemetry CompositeBatterySource::sample(uint64_t now_ms) noexcept {
    if (backend_ == BatteryBackend::PowerStateOnly) {
        return fallback_.sample(now_ms);
    }

    PowerTelemetry fresh{};
    bool ok = false;
    switch (backend_) {
        case BatteryBackend::Bq27441:
            ok = sample_bq27441(fresh);
            break;
        case BatteryBackend::Lc709203f:
            ok = sample_lc709203f(fresh);
            break;
        case BatteryBackend::AdcDivider:
            ok = sample_adc_divider(fresh);
            break;
        case BatteryBackend::Ch32v003Adc:
            ok = sample_ch32v003_adc(fresh);
            break;
        case BatteryBackend::PowerStateOnly:
            break;
    }

    if (ok) {
        last_valid_     = fresh;
        last_valid_ms_  = now_ms;
        has_last_valid_ = true;
        return fresh;
    }

    // Transient bus read error: return recent cached reading with accurate sample_age_ms,
    // or fall back honestly to PowerStateOnlySource once stale.
    if (has_last_valid_ && now_ms >= last_valid_ms_ && (now_ms - last_valid_ms_) < kMaxStaleCacheMs) {
        PowerTelemetry cached = last_valid_;
        cached.usb_bus_active = usb_serial_jtag_is_connected();
        cached.sample_age_ms  = static_cast<uint32_t>(now_ms - last_valid_ms_);
        return cached;
    }
    return fallback_.sample(now_ms);
}

}  // namespace openplaten::hal
