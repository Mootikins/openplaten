#include "hal/touch_gt911.hpp"

#include "esp_lcd_io_i2c.h"
#include "esp_lcd_touch_gt911.h"
#include "esp_log.h"

#include "board_profile.hpp"

namespace openplaten::hal {

namespace {
constexpr const char* kTag = "openplaten_gt911";
}  // namespace

TouchGt911::~TouchGt911() noexcept {
    deinit();
}

esp_err_t TouchGt911::try_init_at(i2c_master_bus_handle_t bus, uint8_t addr7) noexcept {
    namespace b = board::active;

    esp_lcd_panel_io_i2c_config_t io_cfg{};
    io_cfg.dev_addr                    = addr7;
    io_cfg.on_color_trans_done         = nullptr;
    io_cfg.user_ctx                    = nullptr;
    io_cfg.control_phase_bytes         = 1;
    io_cfg.dc_bit_offset               = 0;
    io_cfg.lcd_cmd_bits                = 16;
    io_cfg.lcd_param_bits              = 0;
    io_cfg.flags.disable_control_phase = 1;
    io_cfg.scl_speed_hz                = b::kI2cClockHz;

    esp_err_t err = esp_lcd_new_panel_io_i2c(bus, &io_cfg, &io_);
    if (err != ESP_OK) {
        ESP_LOGW(kTag, "esp_lcd_new_panel_io_i2c(0x%02X) failed: %s", addr7, esp_err_to_name(err));
        io_ = nullptr;
        return err;
    }

    esp_lcd_touch_config_t tp_cfg{};
    tp_cfg.x_max           = b::kLcdHRes;
    tp_cfg.y_max           = b::kLcdVRes;
    tp_cfg.rst_gpio_num    = GPIO_NUM_NC;  // Already reset & latched by CH422G
    tp_cfg.int_gpio_num    = GPIO_NUM_NC;  // Polled cleanly by esp_lvgl_port on Core 1
    tp_cfg.levels.reset    = 0;
    tp_cfg.levels.interrupt = 0;
    tp_cfg.flags.swap_xy   = 0;
    tp_cfg.flags.mirror_x  = 0;
    tp_cfg.flags.mirror_y  = 0;

    err = esp_lcd_touch_new_i2c_gt911(io_, &tp_cfg, &tp_);
    if (err != ESP_OK) {
        ESP_LOGW(kTag, "esp_lcd_touch_new_i2c_gt911(0x%02X) failed: %s", addr7, esp_err_to_name(err));
        esp_lcd_panel_io_del(io_);
        io_ = nullptr;
        tp_ = nullptr;
        return err;
    }

    active_addr_ = addr7;
    ESP_LOGI(kTag, "GT911 initialized @ 0x%02X (%ux%u, polling mode)",
             addr7, static_cast<unsigned>(b::kLcdHRes), static_cast<unsigned>(b::kLcdVRes));
    return ESP_OK;
}

esp_err_t TouchGt911::init(i2c_master_bus_handle_t bus) noexcept {
    namespace b = board::active;

    if (bus == nullptr) {
        return ESP_ERR_INVALID_ARG;
    }
    if (tp_ != nullptr) {
        return ESP_OK;
    }

    esp_err_t err = try_init_at(bus, b::kAddrGt911Primary);
    if (err != ESP_OK) {
        err = try_init_at(bus, b::kAddrGt911Alt);
    }
    return err;
}

void TouchGt911::deinit() noexcept {
    if (tp_ != nullptr) {
        esp_lcd_touch_del(tp_);
        tp_ = nullptr;
    }
    if (io_ != nullptr) {
        esp_lcd_panel_io_del(io_);
        io_ = nullptr;
    }
    active_addr_ = 0;
}

}  // namespace openplaten::hal
