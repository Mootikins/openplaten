#include "hal/io_expander.hpp"

#include "esp_log.h"
#include "freertos/task.h"

#include "board_profile.hpp"

namespace openplaten::hal {

namespace {

constexpr const char* kTag = "openplaten_ioexp";

class ScopedMutex {
public:
    explicit ScopedMutex(SemaphoreHandle_t mtx, TickType_t wait_ticks = portMAX_DELAY) noexcept
        : mtx_(mtx), locked_(mtx != nullptr && xSemaphoreTake(mtx, wait_ticks) == pdTRUE) {}

    ~ScopedMutex() noexcept {
        if (locked_) {
            xSemaphoreGive(mtx_);
        }
    }

    ScopedMutex(const ScopedMutex&)            = delete;
    ScopedMutex& operator=(const ScopedMutex&) = delete;

    [[nodiscard]] bool locked() const noexcept { return locked_; }

private:
    SemaphoreHandle_t mtx_;
    bool locked_;
};

/// RAII guard guaranteeing GT911 TP_IRQ GPIO is ALWAYS restored to floating input
/// even if an I2C or GPIO call fails mid-reset.
class GpioInputRestoreGuard {
public:
    explicit GpioInputRestoreGuard(gpio_num_t pin) noexcept : pin_(pin) {}

    ~GpioInputRestoreGuard() noexcept {
        if (armed_) {
            restore_now();
        }
    }

    GpioInputRestoreGuard(const GpioInputRestoreGuard&)            = delete;
    GpioInputRestoreGuard& operator=(const GpioInputRestoreGuard&) = delete;

    esp_err_t restore_now() noexcept {
        armed_ = false;
        gpio_config_t in_cfg{};
        in_cfg.pin_bit_mask = (1ULL << static_cast<uint32_t>(pin_));
        in_cfg.mode         = GPIO_MODE_INPUT;
        in_cfg.pull_up_en   = GPIO_PULLUP_DISABLE;
        in_cfg.pull_down_en = GPIO_PULLDOWN_DISABLE;
        in_cfg.intr_type    = GPIO_INTR_DISABLE;
        return gpio_config(&in_cfg);
    }

private:
    gpio_num_t pin_;
    bool armed_ = true;
};

}  // namespace

IoExpander::~IoExpander() noexcept {
    deinit();
}

esp_err_t IoExpander::init(i2c_master_bus_handle_t bus) noexcept {
    namespace b = board::active;

    if (bus == nullptr) {
        return ESP_ERR_INVALID_ARG;
    }
    if (initialized_) {
        return ESP_OK;
    }

    mutex_ = xSemaphoreCreateMutexStatic(&mutex_storage_);
    if (mutex_ == nullptr) {
        return ESP_ERR_NO_MEM;
    }

    i2c_device_config_t set_cfg{};
    set_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
    set_cfg.device_address  = Ch422gShadow::kAddrWrSet;
    set_cfg.scl_speed_hz    = b::kI2cClockHz;

    esp_err_t err = i2c_master_bus_add_device(bus, &set_cfg, &dev_wr_set_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "Failed to register CH422G WR_SET (0x%02X): %s",
                 Ch422gShadow::kAddrWrSet, esp_err_to_name(err));
        deinit();
        return err;
    }

    i2c_device_config_t io_cfg{};
    io_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
    io_cfg.device_address  = Ch422gShadow::kAddrWrIo;
    io_cfg.scl_speed_hz    = b::kI2cClockHz;

    err = i2c_master_bus_add_device(bus, &io_cfg, &dev_wr_io_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "Failed to register CH422G WR_IO (0x%02X): %s",
                 Ch422gShadow::kAddrWrIo, esp_err_to_name(err));
        deinit();
        return err;
    }

    // Confine ScopedMutex to an inner scope so it ALWAYS unlocks & destroys BEFORE
    // deinit() can delete mutex_ on any error path.
    {
        ScopedMutex guard(mutex_);
        if (!guard.locked()) {
            err = ESP_ERR_TIMEOUT;
        } else {
            // CH422G is NOT reset by ESP32 EN pin: force explicit startup shadow state immediately.
            shadow_.reset_defaults();

            // Write output latch first (SD deselected, BL off), then enable push-pull outputs.
            err = write_io_locked(shadow_.out_byte());
            if (err != ESP_OK) {
                ESP_LOGE(kTag, "CH422G initial WR_IO (0x%02X) failed: %s",
                         shadow_.out_byte(), esp_err_to_name(err));
            } else {
                err = write_mode_locked(shadow_.mode_byte());
                if (err != ESP_OK) {
                    ESP_LOGE(kTag, "CH422G initial WR_SET (0x%02X) failed: %s",
                             shadow_.mode_byte(), esp_err_to_name(err));
                }
            }
        }
    }

    if (err != ESP_OK) {
        deinit();
        return err;
    }

    initialized_ = true;
    ESP_LOGI(kTag, "CH422G initialized (WR_SET=0x%02X, WR_IO=0x%02X: SD_CS=1, LCD_BL=0)",
             shadow_.mode_byte(), shadow_.out_byte());
    return ESP_OK;
}

void IoExpander::deinit() noexcept {
    initialized_ = false;
    if (dev_wr_io_ != nullptr) {
        i2c_master_bus_rm_device(dev_wr_io_);
        dev_wr_io_ = nullptr;
    }
    if (dev_wr_set_ != nullptr) {
        i2c_master_bus_rm_device(dev_wr_set_);
        dev_wr_set_ = nullptr;
    }
    if (mutex_ != nullptr) {
        vSemaphoreDelete(mutex_);
        mutex_ = nullptr;
    }
}

uint8_t IoExpander::shadow_output() const noexcept {
    ScopedMutex guard(mutex_);
    return shadow_.out_byte();
}

esp_err_t IoExpander::write_mode_locked(uint8_t mode_byte) noexcept {
    return i2c_master_transmit(dev_wr_set_, &mode_byte, 1, board::active::kI2cTimeoutMs);
}

esp_err_t IoExpander::write_io_locked(uint8_t out_byte) noexcept {
    return i2c_master_transmit(dev_wr_io_, &out_byte, 1, board::active::kI2cTimeoutMs);
}

esp_err_t IoExpander::set_pin(uint8_t exio_bit, bool high) noexcept {
    if (!initialized_) {
        return ESP_ERR_INVALID_STATE;
    }

    ScopedMutex guard(mutex_);
    if (!guard.locked()) {
        return ESP_ERR_TIMEOUT;
    }

    const uint8_t prev = shadow_.out_byte();
    const auto updated = shadow_.set_pin(exio_bit, high);
    if (!updated.has_value()) {
        return ESP_ERR_INVALID_ARG;
    }

    const esp_err_t err = write_io_locked(*updated);
    if (err != ESP_OK) {
        // Restore shadow on bus failure to avoid diverging from hardware intent.
        (void)shadow_.update_mask(prev, static_cast<uint8_t>(~prev));
        return err;
    }
    return ESP_OK;
}

esp_err_t IoExpander::set_backlight(bool on) noexcept {
    return set_pin(board::active::kExioLcdBl, on);
}

esp_err_t IoExpander::set_lcd_reset(bool high) noexcept {
    return set_pin(board::active::kExioLcdRst, high);
}

esp_err_t IoExpander::set_tp_reset(bool high) noexcept {
    return set_pin(board::active::kExioTpRst, high);
}

esp_err_t IoExpander::set_sd_cs(bool selected) noexcept {
    // SD_CS is active-low: selected=true drives EXIO4 LOW, selected=false drives HIGH.
    return set_pin(board::active::kExioSdCs, !selected);
}

esp_err_t IoExpander::reset_gt911_with_address_latch(gpio_num_t tp_irq_gpio,
                                                     bool select_alt_0x14) noexcept {
    namespace b = board::active;

    if (!initialized_) {
        return ESP_ERR_INVALID_STATE;
    }

    // Step 1: Pull TP_RST (EXIO1) LOW first so GT911 releases INT before we drive GPIO4.
    esp_err_t err = set_tp_reset(false);
    if (err != ESP_OK) {
        return err;
    }

    // Guard guarantees GPIO4 is ALWAYS restored to floating input on any error path.
    GpioInputRestoreGuard irq_guard(tp_irq_gpio);

    // Step 2: Preload output level BEFORE enabling GPIO_MODE_OUTPUT (glitch-free).
    err = gpio_set_level(tp_irq_gpio, select_alt_0x14 ? 1 : 0);
    if (err != ESP_OK) {
        return err;
    }

    gpio_config_t out_cfg{};
    out_cfg.pin_bit_mask = (1ULL << static_cast<uint32_t>(tp_irq_gpio));
    out_cfg.mode         = GPIO_MODE_OUTPUT;
    out_cfg.pull_up_en   = GPIO_PULLUP_DISABLE;
    out_cfg.pull_down_en = GPIO_PULLDOWN_DISABLE;
    out_cfg.intr_type    = GPIO_INTR_DISABLE;

    err = gpio_config(&out_cfg);
    if (err != ESP_OK) {
        return err;
    }
    vTaskDelay(pdMS_TO_TICKS(b::kGt911RstLowMs));

    // Step 3: Release TP_RST (EXIO1) HIGH while holding GPIO4 steady to latch I2C address.
    err = set_tp_reset(true);
    if (err != ESP_OK) {
        return err;
    }
    vTaskDelay(pdMS_TO_TICKS(b::kGt911LatchHoldMs));

    // Step 4: Return GPIO4 to floating input (ready for interrupt / wake verification).
    err = irq_guard.restore_now();
    if (err != ESP_OK) {
        return err;
    }

    vTaskDelay(pdMS_TO_TICKS(b::kGt911BootWaitMs));
    ESP_LOGI(kTag, "GT911 reset+latch complete (target addr=0x%02X, TP_IRQ=GPIO%d)",
             select_alt_0x14 ? b::kAddrGt911Alt : b::kAddrGt911Primary,
             static_cast<int>(tp_irq_gpio));
    return ESP_OK;
}

esp_err_t IoExpander::reset_lcd_panel() noexcept {
    if (!initialized_) {
        return ESP_ERR_INVALID_STATE;
    }
    esp_err_t err = set_backlight(false);
    if (err != ESP_OK) return err;
    err = set_lcd_reset(false);
    if (err != ESP_OK) return err;
    vTaskDelay(pdMS_TO_TICKS(20));
    err = set_lcd_reset(true);
    if (err != ESP_OK) return err;
    vTaskDelay(pdMS_TO_TICKS(20));
    return ESP_OK;
}

}  // namespace openplaten::hal
