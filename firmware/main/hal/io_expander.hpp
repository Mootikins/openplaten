#pragma once

#include <cstdint>

#include "driver/gpio.h"
#include "driver/i2c_master.h"
#include "esp_err.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"

#include "openplaten/state_machines.hpp"

namespace openplaten::hal {

/// Single-owner IDF 5.5 `driver/i2c_master.h` driver for the board I/O expander:
///  - CH422G on LCD-5 / LCD-5B (`0x24` WR_SET, `0x38` WR_IO; write-only)
///  - CH32V003 on LCD-7B (`0x24` register-addressed I/O, PWM backlight, battery ADC)
///
/// Enforces:
///  - Exclusive ownership of the expander's I2C device handle(s)
///  - FreeRTOS mutex around every read-modify-write against `shadow_`
///  - Explicit startup defaults (SD_CS deselected, LCD_BL off; USB_SEL=0 on 7B)
class IoExpander {
public:
    IoExpander() noexcept = default;
    ~IoExpander() noexcept;

    IoExpander(const IoExpander&)            = delete;
    IoExpander& operator=(const IoExpander&) = delete;

    /// Attach expander device(s) onto the shared IDF 5.5 i2c_master bus and program
    /// safe startup defaults (SD deselected, backlight OFF, USB_SEL=0 on 7B).
    [[nodiscard]] esp_err_t init(i2c_master_bus_handle_t bus) noexcept;

    /// Cleanly release device handles and mutex.
    void deinit() noexcept;

    /// Atomically update a single EXIO pin (0..7) through the shadow register.
    [[nodiscard]] esp_err_t set_pin(uint8_t exio_bit, bool high) noexcept;

    /// Convenience wrappers for board control signals.
    [[nodiscard]] esp_err_t set_backlight(bool on) noexcept;
    /// Set backlight brightness percentage (0 = OFF, 1..100 = ON).
    /// On CH32V003 (LCD-7B), writes inverted hardware PWM (raw_pct clamped <= 97) and EXIO2.
    /// On CH422G (LCD-5/5B), maps `pct > 0` directly to binary `set_backlight(pct > 0)`.
    [[nodiscard]] esp_err_t set_backlight_brightness_pct(uint8_t pct) noexcept;
    /// Read raw 10-bit battery ADC sample from CH32V003 register 0x06 (little-endian).
    /// Returns `ESP_ERR_NOT_SUPPORTED` on CH422G boards.
    [[nodiscard]] esp_err_t read_adc_raw(uint16_t& out_raw) noexcept;
    [[nodiscard]] esp_err_t set_lcd_reset(bool high) noexcept;
    [[nodiscard]] esp_err_t set_tp_reset(bool high) noexcept;
    [[nodiscard]] esp_err_t set_sd_cs(bool selected) noexcept;

    /// Execute the GT911 reset + address-latch sequence using GPIO4 (TP_IRQ) and EXIO1 (TP_RST):
    ///   - select_alt_0x14 == false -> latches 0x5D (GPIO4 driven LOW during TP_RST rise)
    ///   - select_alt_0x14 == true  -> latches 0x14 (GPIO4 driven HIGH during TP_RST rise)
    /// Returns GPIO4 to input mode after GT911 finishes latching.
    [[nodiscard]] esp_err_t reset_gt911_with_address_latch(gpio_num_t tp_irq_gpio,
                                                           bool select_alt_0x14 = false) noexcept;

    /// Execute a clean LCD hardware reset pulse on EXIO3 (LCD_RST) while keeping BL off.
    [[nodiscard]] esp_err_t reset_lcd_panel() noexcept;

    [[nodiscard]] uint8_t shadow_output() const noexcept;
    [[nodiscard]] bool is_initialized() const noexcept { return initialized_; }

private:
    [[nodiscard]] esp_err_t write_mode_locked(uint8_t mode_byte) noexcept;
    [[nodiscard]] esp_err_t write_io_locked(uint8_t out_byte) noexcept;
    [[nodiscard]] esp_err_t write_ch32_reg_locked(uint8_t reg, uint8_t value) noexcept;
    [[nodiscard]] esp_err_t read_ch32_reg_locked(uint8_t reg, uint8_t& out_value) noexcept;
    [[nodiscard]] esp_err_t write_ch32_reg_verified_locked(uint8_t reg, uint8_t value) noexcept;

    i2c_master_dev_handle_t dev_ch32v003_ = nullptr;
    i2c_master_dev_handle_t dev_wr_set_   = nullptr;
    i2c_master_dev_handle_t dev_wr_io_    = nullptr;
    mutable SemaphoreHandle_t mutex_      = nullptr;
    StaticSemaphore_t mutex_storage_{};
    Ch422gShadow shadow_{};
    int64_t last_ch32_write_us_           = 0;     // Enforces >=15 ms gap (Waveshare 7B Issue #8)
    uint8_t last_pwm_byte_                = 0u;    // Inverted CH32V003 PWM duty (0 = 100% brightness)
    bool initialized_                     = false;
};

}  // namespace openplaten::hal
