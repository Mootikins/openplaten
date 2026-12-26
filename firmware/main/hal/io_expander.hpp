#pragma once

#include <cstdint>

#include "driver/gpio.h"
#include "driver/i2c_master.h"
#include "esp_err.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"

#include "openplaten/state_machines.hpp"

namespace openplaten::hal {

/// Single-owner IDF 5.5 `driver/i2c_master.h` driver for the CH422G I/O expander.
///
/// Enforces:
///  - Exclusive ownership of CH422G write-only registers (`0x24` WR_SET, `0x38` WR_IO)
///  - FreeRTOS mutex around every read-modify-write against `openplaten::Ch422gShadow`
///  - Explicit startup defaults (SD_CS deselected, LCD_BL off, EXIO5 untouched)
class IoExpander {
public:
    IoExpander() noexcept = default;
    ~IoExpander() noexcept;

    IoExpander(const IoExpander&)            = delete;
    IoExpander& operator=(const IoExpander&) = delete;

    /// Attach CH422G devices onto the shared IDF 5.5 i2c_master bus and program
    /// safe startup defaults (SD deselected, backlight OFF).
    [[nodiscard]] esp_err_t init(i2c_master_bus_handle_t bus) noexcept;

    /// Cleanly release device handles and mutex.
    void deinit() noexcept;

    /// Atomically update a single EXIO pin (0..7) through the shadow register.
    [[nodiscard]] esp_err_t set_pin(uint8_t exio_bit, bool high) noexcept;

    /// Convenience wrappers for reference LCD-5 Rev 1.2 signals.
    [[nodiscard]] esp_err_t set_backlight(bool on) noexcept;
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

    i2c_master_dev_handle_t dev_wr_set_ = nullptr;
    i2c_master_dev_handle_t dev_wr_io_  = nullptr;
    mutable SemaphoreHandle_t mutex_    = nullptr;
    StaticSemaphore_t mutex_storage_{};
    Ch422gShadow shadow_{};
    bool initialized_ = false;
};

}  // namespace openplaten::hal
