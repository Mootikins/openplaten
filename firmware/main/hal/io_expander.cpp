#include "hal/io_expander.hpp"

#include "esp_log.h"
#include "esp_timer.h"
#include "freertos/task.h"

#include "board_profile.hpp"

namespace openplaten::hal {

namespace {

constexpr const char* kTag = "openplaten_ioexp";

// Single-source-of-truth CH32V003 constants sourced strictly from the 7B board profile.
struct Ch32v003Cfg {
#if OPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600
    static constexpr uint8_t kAddr       = board::active::kAddrCh32v003;
    static constexpr uint8_t kRegMode    = board::active::kRegMode;
    static constexpr uint8_t kRegOutput  = board::active::kRegOutput;
    static constexpr uint8_t kRegInput   = board::active::kRegInput;
    static constexpr uint8_t kRegPwm     = board::active::kRegPwm;
    static constexpr uint8_t kRegAdc     = board::active::kRegAdc;
    static constexpr uint8_t kExioUsbSel   = board::active::kExioUsbSel;
    static constexpr uint8_t kExioLcdVddEn = board::active::kExioLcdVddEn;
#else
    static constexpr uint8_t kAddr         = 0u;
    static constexpr uint8_t kRegMode      = 0u;
    static constexpr uint8_t kRegOutput    = 0u;
    static constexpr uint8_t kRegInput     = 0u;
    static constexpr uint8_t kRegPwm       = 0u;
    static constexpr uint8_t kRegAdc       = 0u;
    static constexpr uint8_t kExioUsbSel   = 0u;
    static constexpr uint8_t kExioLcdVddEn = 0u;
#endif
};

static_assert(board::active::kUsesCh32v003Expander ==
                  (OPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600 != 0),
              "Ch32v003Cfg selector must match active board profile");

constexpr uint8_t kCh32InitModeByte = 0xFFu;  // All EXIO pins configured as outputs
// Match Waveshare IO_EXTENSION_Init() (all pins HIGH by default, especially EXIO6 LCD_VDD_EN/VCOM),
// clearing ONLY EXIO2 (LCD_BL=0 until LVGL starts) and EXIO5 (USB_SEL=0 so native USB works).
constexpr uint8_t kCh32InitOutByte = static_cast<uint8_t>(
    0xFFu &
    ~static_cast<uint8_t>((1u << board::active::kExioLcdBl) |
                          (1u << Ch32v003Cfg::kExioUsbSel)));

#if OPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600
static_assert((kCh32InitOutByte & (1u << Ch32v003Cfg::kExioUsbSel)) == 0u,
              "CH32V003 startup default must drive EXIO5 (USB_SEL)=0 so native USB works");
static_assert((kCh32InitOutByte & (1u << board::active::kExioLcdBl)) == 0u,
              "CH32V003 startup default must keep EXIO2 (LCD_BL)=0 at boot");
static_assert((kCh32InitOutByte & (1u << Ch32v003Cfg::kExioLcdVddEn)) != 0u,
              "CH32V003 startup default MUST drive EXIO6 (LCD_VDD_EN / VCOM)=1");
#endif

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

    esp_err_t err = ESP_OK;
    if constexpr (b::kUsesCh32v003Expander) {
        i2c_device_config_t dev_cfg{};
        dev_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
        dev_cfg.device_address  = Ch32v003Cfg::kAddr;
        dev_cfg.scl_speed_hz    = b::kI2cClockHz;

        err = i2c_master_bus_add_device(bus, &dev_cfg, &dev_ch32v003_);
        if (err != ESP_OK) {
            ESP_LOGE(kTag, "Failed to register CH32V003 (0x%02X): %s",
                     Ch32v003Cfg::kAddr, esp_err_to_name(err));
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
                // 1. All EXIO pins output (reg 0x02 = 0xFF)
                err = write_mode_locked(kCh32InitModeByte);
                if (err != ESP_OK) {
                    ESP_LOGE(kTag, "CH32V003 initial MODE (0x%02X=0x%02X) failed: %s",
                             Ch32v003Cfg::kRegMode, kCh32InitModeByte, esp_err_to_name(err));
                } else {
                    // 2. Shadow defaults (0xDB): EXIO6(LCD_VDD_EN)=1, TP_RST=1, LCD_RST=1, SD_CS=1, LCD_BL=0, USB_SEL=0
                    (void)shadow_.update_mask(kCh32InitOutByte,
                                              static_cast<uint8_t>(~kCh32InitOutByte));
                    err = write_io_locked(shadow_.out_byte());
                    if (err != ESP_OK) {
                        ESP_LOGE(kTag, "CH32V003 initial OUT (0x%02X=0x%02X) failed: %s",
                                 Ch32v003Cfg::kRegOutput, shadow_.out_byte(), esp_err_to_name(err));
                    } else {
                        // 3. Hardware backlight PWM ready at 100% (inverted: 0 = full brightness)
                        last_pwm_byte_ = 0u;
                        err = write_ch32_reg_verified_locked(Ch32v003Cfg::kRegPwm, last_pwm_byte_);
                        if (err != ESP_OK) {
                            ESP_LOGE(kTag, "CH32V003 initial PWM (0x%02X=0x00) failed: %s",
                                     Ch32v003Cfg::kRegPwm, esp_err_to_name(err));
                        }
                    }
                }
            }
        }

        if (err != ESP_OK) {
            deinit();
            return err;
        }

        initialized_ = true;
        ESP_LOGI(kTag,
                 "CH32V003 @ 0x%02X initialized (MODE=0x%02X, OUT=0x%02X: LCD_VDD_EN=1, SD_CS=1, LCD_BL=0, USB_SEL=0, PWM=0x%02X)",
                 Ch32v003Cfg::kAddr, kCh32InitModeByte, shadow_.out_byte(), last_pwm_byte_);
        return ESP_OK;
    } else {
        i2c_device_config_t set_cfg{};
        set_cfg.dev_addr_length = I2C_ADDR_BIT_LEN_7;
        set_cfg.device_address  = Ch422gShadow::kAddrWrSet;
        set_cfg.scl_speed_hz    = b::kI2cClockHz;

        err = i2c_master_bus_add_device(bus, &set_cfg, &dev_wr_set_);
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
}

void IoExpander::deinit() noexcept {
    initialized_        = false;
    last_ch32_write_us_ = 0;
    last_pwm_byte_      = 0u;
    if (dev_ch32v003_ != nullptr) {
        i2c_master_bus_rm_device(dev_ch32v003_);
        dev_ch32v003_ = nullptr;
    }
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

esp_err_t IoExpander::write_ch32_reg_locked(uint8_t reg, uint8_t value) noexcept {
    // Stock CH32V003 firmware on Waveshare 7B corrupts register writes if two I2C writes
    // arrive within ~15 ms (Waveshare Issue #8 / ESPHome #23642). Always pace writes.
    constexpr int64_t kMinCh32WriteGapUs = 16'000;
    if (last_ch32_write_us_ > 0) {
        const int64_t elapsed_us = esp_timer_get_time() - last_ch32_write_us_;
        if (elapsed_us >= 0 && elapsed_us < kMinCh32WriteGapUs) {
            const uint32_t wait_ms =
                static_cast<uint32_t>((kMinCh32WriteGapUs - elapsed_us + 999) / 1000);
            vTaskDelay(pdMS_TO_TICKS(wait_ms > 0u ? wait_ms : 1u));
        }
    }
    const uint8_t tx[2] = {reg, value};
    const esp_err_t err =
        i2c_master_transmit(dev_ch32v003_, tx, sizeof(tx), board::active::kI2cTimeoutMs);
    last_ch32_write_us_ = esp_timer_get_time();
    return err;
}

esp_err_t IoExpander::read_ch32_reg_locked(uint8_t reg, uint8_t& out_value) noexcept {
    const esp_err_t err = i2c_master_transmit_receive(
        dev_ch32v003_, &reg, 1u, &out_value, 1u, board::active::kI2cTimeoutMs);
    return err;
}

esp_err_t IoExpander::write_ch32_reg_verified_locked(uint8_t reg, uint8_t value) noexcept {
    constexpr int kMaxAttempts = 4;
    esp_err_t last_err = ESP_FAIL;
    for (int attempt = 0; attempt < kMaxAttempts; ++attempt) {
        last_err = write_ch32_reg_locked(reg, value);
        if (last_err != ESP_OK) {
            continue;
        }
        // Small settle before read-back verification (only regs 0x02/0x03/0x05 are readable latches)
        vTaskDelay(pdMS_TO_TICKS(5));
        uint8_t readback = 0u;
        if (read_ch32_reg_locked(reg, readback) == ESP_OK) {
            if (readback == value) {
                return ESP_OK;
            }
            ESP_LOGW(kTag, "CH32V003 reg 0x%02X mismatch (wrote 0x%02X, read 0x%02X), retry %d/%d",
                     reg, value, readback, attempt + 1, kMaxAttempts);
        } else {
            // If read-back isn't supported for this register, accept the paced write.
            return ESP_OK;
        }
    }
    return last_err;
}

esp_err_t IoExpander::write_mode_locked(uint8_t mode_byte) noexcept {
    if constexpr (board::active::kUsesCh32v003Expander) {
        return write_ch32_reg_verified_locked(Ch32v003Cfg::kRegMode, mode_byte);
    } else {
        return i2c_master_transmit(dev_wr_set_, &mode_byte, 1, board::active::kI2cTimeoutMs);
    }
}

esp_err_t IoExpander::write_io_locked(uint8_t out_byte) noexcept {
    if constexpr (board::active::kUsesCh32v003Expander) {
        return write_ch32_reg_verified_locked(Ch32v003Cfg::kRegOutput, out_byte);
    } else {
        return i2c_master_transmit(dev_wr_io_, &out_byte, 1, board::active::kI2cTimeoutMs);
    }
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
    if constexpr (board::active::kUsesCh32v003Expander) {
        if (!initialized_) {
            return ESP_ERR_INVALID_STATE;
        }
        if (!on) {
            return set_pin(board::active::kExioLcdBl, false);
        }

        ScopedMutex guard(mutex_);
        if (!guard.locked()) {
            return ESP_ERR_TIMEOUT;
        }

        // Re-apply last PWM brightness level before enabling EXIO2 to avoid any flash.
        esp_err_t err = write_ch32_reg_verified_locked(Ch32v003Cfg::kRegPwm, last_pwm_byte_);
        if (err != ESP_OK) {
            return err;
        }

        const uint8_t prev = shadow_.out_byte();
        const auto updated = shadow_.set_pin(board::active::kExioLcdBl, true);
        if (!updated.has_value()) {
            return ESP_ERR_INVALID_ARG;
        }

        err = write_io_locked(*updated);
        if (err != ESP_OK) {
            (void)shadow_.update_mask(prev, static_cast<uint8_t>(~prev));
            return err;
        }
        return ESP_OK;
    } else {
        return set_pin(board::active::kExioLcdBl, on);
    }
}

esp_err_t IoExpander::set_backlight_brightness_pct(uint8_t pct) noexcept {
    if constexpr (board::active::kUsesCh32v003Expander) {
        if (!initialized_) {
            return ESP_ERR_INVALID_STATE;
        }
        if (pct == 0u) {
            return set_backlight(false);
        }

        // Inverted hardware PWM duty: 100% -> raw_pct=0 -> 0, 10% -> raw_pct=90 -> 229.
        // Clamp raw_pct <= 97 so the backlight never glitches off while EXIO2 is enabled.
        const uint8_t clamped = (pct > 100u) ? 100u : pct;
        uint32_t raw_pct      = 100u - static_cast<uint32_t>(clamped);
        if (raw_pct > 97u) {
            raw_pct = 97u;
        }
        const uint8_t pwm_byte = static_cast<uint8_t>((raw_pct * 255u) / 100u);

        ScopedMutex guard(mutex_);
        if (!guard.locked()) {
            return ESP_ERR_TIMEOUT;
        }

        esp_err_t err = write_ch32_reg_verified_locked(Ch32v003Cfg::kRegPwm, pwm_byte);
        if (err != ESP_OK) {
            return err;
        }
        last_pwm_byte_ = pwm_byte;

        const uint8_t prev = shadow_.out_byte();
        const auto updated = shadow_.set_pin(board::active::kExioLcdBl, true);
        if (!updated.has_value()) {
            return ESP_ERR_INVALID_ARG;
        }

        if (*updated != prev) {
            err = write_io_locked(*updated);
            if (err != ESP_OK) {
                (void)shadow_.update_mask(prev, static_cast<uint8_t>(~prev));
                return err;
            }
        }
        return ESP_OK;
    } else {
        return set_backlight(pct > 0u);
    }
}

esp_err_t IoExpander::read_adc_raw(uint16_t& out_raw) noexcept {
    if constexpr (board::active::kUsesCh32v003Expander) {
        if (!initialized_) {
            return ESP_ERR_INVALID_STATE;
        }

        ScopedMutex guard(mutex_);
        if (!guard.locked()) {
            return ESP_ERR_TIMEOUT;
        }

        const uint8_t reg = Ch32v003Cfg::kRegAdc;
        uint8_t buf[2]{};
        const esp_err_t err = i2c_master_transmit_receive(
            dev_ch32v003_, &reg, 1u, buf, sizeof(buf), board::active::kI2cTimeoutMs);
        if (err != ESP_OK) {
            return err;
        }
        out_raw = static_cast<uint16_t>(static_cast<uint16_t>(buf[0]) |
                                        (static_cast<uint16_t>(buf[1]) << 8u));
        return ESP_OK;
    } else {
        (void)out_raw;
        return ESP_ERR_NOT_SUPPORTED;
    }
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
