#pragma once

#include <cstdint>

#include "driver/i2c_master.h"
#include "esp_err.h"
#include "esp_lcd_panel_io.h"
#include "esp_lcd_touch.h"

namespace openplaten::hal {

/// GT911 Capacitive Touch HAL over ESP-IDF 5.5 `driver/i2c_master.h`.
///
/// Assumes CH422G IoExpander has already executed the GT911 reset + GPIO4
/// address-latch sequence before `init()` is called. Uses polling via
/// `esp_lvgl_port` (`int_gpio_num = GPIO_NUM_NC`) to avoid I2C/ISR contention.
class TouchGt911 {
public:
    TouchGt911() noexcept = default;
    ~TouchGt911() noexcept;

    TouchGt911(const TouchGt911&)            = delete;
    TouchGt911& operator=(const TouchGt911&) = delete;

    /// Attach GT911 on `0x5D` (falling back to `0x14` if primary fails).
    [[nodiscard]] esp_err_t init(i2c_master_bus_handle_t bus) noexcept;

    void deinit() noexcept;

    [[nodiscard]] esp_lcd_touch_handle_t handle() const noexcept { return tp_; }
    [[nodiscard]] uint8_t active_address() const noexcept { return active_addr_; }
    [[nodiscard]] bool is_initialized() const noexcept { return tp_ != nullptr; }

private:
    [[nodiscard]] esp_err_t try_init_at(i2c_master_bus_handle_t bus, uint8_t addr7) noexcept;

    esp_lcd_panel_io_handle_t io_ = nullptr;
    esp_lcd_touch_handle_t tp_    = nullptr;
    uint8_t active_addr_          = 0;
};

}  // namespace openplaten::hal
