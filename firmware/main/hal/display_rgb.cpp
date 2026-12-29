#include "hal/display_rgb.hpp"

#include <cstring>

#include "esp_attr.h"
#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"

#include "board_profile.hpp"

namespace openplaten::hal {

namespace {

constexpr const char* kTag = "openplaten_rgb";

struct PinnedInitContext {
    DisplayRgb* self      = nullptr;
    SemaphoreHandle_t done = nullptr;
    esp_err_t result      = ESP_FAIL;
};

}  // namespace

DisplayRgb::~DisplayRgb() noexcept {
    deinit();
}

bool IRAM_ATTR DisplayRgb::on_bounce_frame_finish_isr(
    esp_lcd_panel_handle_t /*panel*/,
    const esp_lcd_rgb_panel_event_data_t* /*edata*/,
    void* user_ctx) {
    auto* self = static_cast<DisplayRgb*>(user_ctx);
    if (self == nullptr) {
        return false;
    }

    const uint32_t n = self->frame_count_ + 1u;
    self->frame_count_ = n;

    // Detect severe frame-period stalls (> 2.5x expected frame period) as a proxy
    // for DMA/bounce-buffer underrun or bus starvation.
    const int64_t now_us = esp_timer_get_time();
    if (n > 2u && self->last_frame_us_ > 0) {
        const int64_t delta_us = now_us - self->last_frame_us_;
        if (delta_us > self->stall_threshold_us_) {
            self->underrun_count_ = self->underrun_count_ + 1u;
        }
    }
    self->last_frame_us_ = now_us;

    BaseType_t high_task_awoken = pdFALSE;
    if (self->gui_ready_sem_ != nullptr && self->vsync_sem_ != nullptr) {
        if (xSemaphoreTakeFromISR(self->gui_ready_sem_, &high_task_awoken) == pdTRUE) {
            BaseType_t woke2 = pdFALSE;
            xSemaphoreGiveFromISR(self->vsync_sem_, &woke2);
            if (woke2 == pdTRUE) {
                high_task_awoken = pdTRUE;
            }
        }
    }
    return (high_task_awoken == pdTRUE);
}

void DisplayRgb::arm_and_wait_vsync(uint32_t timeout_ms) noexcept {
    if (gui_ready_sem_ == nullptr || vsync_sem_ == nullptr) {
        return;
    }
    // 1. Drain any stale token before arming so we always await a fresh post-draw VSYNC.
    (void)xSemaphoreTake(vsync_sem_, 0);
    // 2. Arm the bounce-frame-complete ISR AFTER esp_lcd_panel_draw_bitmap() has completed
    //    PSRAM cache writeback and updated cur_fb_index (zero-tear handshake).
    (void)xSemaphoreGive(gui_ready_sem_);
    // 3. Wait for the ISR to consume gui_ready_sem_ and signal vsync_sem_.
    if (xSemaphoreTake(vsync_sem_, pdMS_TO_TICKS(timeout_ms)) != pdTRUE) {
        // Disarm on timeout so a late ISR cannot leave an unconsumed vsync_sem_ token.
        (void)xSemaphoreTake(gui_ready_sem_, 0);
    }
}

void DisplayRgb::init_task_trampoline(void* arg) {
    auto* ctx = static_cast<PinnedInitContext*>(arg);
    ctx->result = ctx->self->init_on_current_core();
    xSemaphoreGive(ctx->done);
    vTaskDelete(nullptr);
}

esp_err_t DisplayRgb::init_pinned(const DisplayRgbConfig& cfg) noexcept {
    if (panel_ != nullptr) {
        return ESP_OK;
    }
    cfg_ = cfg;

    // If already executing on the target core, initialize directly.
    if (xPortGetCoreID() == cfg_.pinned_core) {
        return init_on_current_core();
    }

    StaticSemaphore_t sem_buf{};
    SemaphoreHandle_t done = xSemaphoreCreateBinaryStatic(&sem_buf);
    if (done == nullptr) {
        return ESP_ERR_NO_MEM;
    }

    PinnedInitContext ctx{};
    ctx.self = this;
    ctx.done = done;

    const BaseType_t ok = xTaskCreatePinnedToCore(
        &DisplayRgb::init_task_trampoline,
        "rgb_init",
        4096,
        &ctx,
        configMAX_PRIORITIES - 2,
        nullptr,
        cfg_.pinned_core);

    if (ok != pdPASS) {
        vSemaphoreDelete(done);
        return ESP_ERR_NO_MEM;
    }

    xSemaphoreTake(done, portMAX_DELAY);
    vSemaphoreDelete(done);
    return ctx.result;
}

esp_err_t DisplayRgb::init_on_current_core() noexcept {
    namespace b = board::active;

    constexpr uint32_t kMinSafePclkHz = 12'000'000u;
    constexpr uint32_t kMaxSafePclkHz = 32'000'000u;
    if (cfg_.pclk_hz < kMinSafePclkHz || cfg_.pclk_hz > kMaxSafePclkHz) {
        ESP_LOGE(kTag, "Invalid LCD PCLK=%lu Hz (valid range: %lu..%lu Hz)",
                 static_cast<unsigned long>(cfg_.pclk_hz),
                 static_cast<unsigned long>(kMinSafePclkHz),
                 static_cast<unsigned long>(kMaxSafePclkHz));
        return ESP_ERR_INVALID_ARG;
    }

    num_fbs_ = (cfg_.mode == DisplayRenderMode::Direct2Fb) ? 2u : 1u;

    // Compute dynamic frame stall threshold (2.5x expected frame period for active board timings).
    const uint64_t h_total =
        static_cast<uint64_t>(b::kLcdHRes) + b::kLcdHsyncPulseWidth + b::kLcdHsyncBackPorch +
        b::kLcdHsyncFrontPorch;
    const uint64_t v_total =
        static_cast<uint64_t>(b::kLcdVRes) + b::kLcdVsyncPulseWidth + b::kLcdVsyncBackPorch +
        b::kLcdVsyncFrontPorch;
    const uint64_t frame_clocks = h_total * v_total;
    const uint64_t expected_frame_us =
        (cfg_.pclk_hz > 0u) ? ((frame_clocks * 1'000'000ull) / cfg_.pclk_hz) : 55'000ull;
    stall_threshold_us_ = static_cast<int64_t>((expected_frame_us * 5ull) / 2ull);

    ESP_LOGI(kTag,
             "Initializing RGB panel [%s] on Core %d: %ux%u RGB565, PCLK=%lu Hz, mode=%s (%u FB), "
             "bounce=%u px (%u B x2 internal DMA)",
             b::kBoardName,
             xPortGetCoreID(),
             static_cast<unsigned>(b::kLcdHRes),
             static_cast<unsigned>(b::kLcdVRes),
             static_cast<unsigned long>(cfg_.pclk_hz),
             (cfg_.mode == DisplayRenderMode::Direct2Fb) ? "DIRECT" : "PARTIAL",
             static_cast<unsigned>(num_fbs_),
             static_cast<unsigned>(b::kBounceBufferSizePx),
             static_cast<unsigned>(b::kBounceBufferSizePx * sizeof(uint16_t)));

    esp_lcd_rgb_panel_config_t panel_cfg{};
    panel_cfg.clk_src                = LCD_CLK_SRC_DEFAULT;
    panel_cfg.timings.pclk_hz        = cfg_.pclk_hz;
    panel_cfg.timings.h_res          = b::kLcdHRes;
    panel_cfg.timings.v_res          = b::kLcdVRes;
    panel_cfg.timings.hsync_pulse_width = b::kLcdHsyncPulseWidth;
    panel_cfg.timings.hsync_back_porch  = b::kLcdHsyncBackPorch;
    panel_cfg.timings.hsync_front_porch = b::kLcdHsyncFrontPorch;
    panel_cfg.timings.vsync_pulse_width = b::kLcdVsyncPulseWidth;
    panel_cfg.timings.vsync_back_porch  = b::kLcdVsyncBackPorch;
    panel_cfg.timings.vsync_front_porch = b::kLcdVsyncFrontPorch;
    panel_cfg.timings.flags.pclk_active_neg = b::kLcdPclkActiveNeg ? 1 : 0;

    panel_cfg.data_width             = b::kLcdBitsPerPixel;
    panel_cfg.bits_per_pixel         = b::kLcdBitsPerPixel;
    panel_cfg.num_fbs                = num_fbs_;
    panel_cfg.bounce_buffer_size_px  = b::kBounceBufferSizePx;
    panel_cfg.dma_burst_size         = 64;

    panel_cfg.hsync_gpio_num         = b::kPinLcdHsync;
    panel_cfg.vsync_gpio_num         = b::kPinLcdVsync;
    panel_cfg.de_gpio_num            = b::kPinLcdDe;
    panel_cfg.pclk_gpio_num          = b::kPinLcdPclk;
    panel_cfg.disp_gpio_num          = b::kPinLcdDisp;
    for (size_t i = 0; i < 16u; ++i) {
        panel_cfg.data_gpio_nums[i] = b::kLcdDataPins[i];
    }

    panel_cfg.flags.fb_in_psram      = 1;

    if (gui_ready_sem_ == nullptr) {
        gui_ready_sem_ = xSemaphoreCreateBinaryStatic(&gui_ready_sem_buf_);
        if (gui_ready_sem_ == nullptr) {
            ESP_LOGE(kTag, "Failed to create GUI-ready VSYNC semaphore");
            return ESP_ERR_NO_MEM;
        }
    }
    if (vsync_sem_ == nullptr) {
        vsync_sem_ = xSemaphoreCreateBinaryStatic(&vsync_sem_buf_);
        if (vsync_sem_ == nullptr) {
            vSemaphoreDelete(gui_ready_sem_);
            gui_ready_sem_ = nullptr;
            ESP_LOGE(kTag, "Failed to create VSYNC semaphore");
            return ESP_ERR_NO_MEM;
        }
    }

    esp_err_t err = esp_lcd_new_rgb_panel(&panel_cfg, &panel_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_lcd_new_rgb_panel failed: %s", esp_err_to_name(err));
        panel_ = nullptr;
        return err;
    }

    esp_lcd_rgb_panel_event_callbacks_t cbs{};
    cbs.on_frame_buf_complete = &DisplayRgb::on_bounce_frame_finish_isr;
    err = esp_lcd_rgb_panel_register_event_callbacks(panel_, &cbs, this);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "register_event_callbacks failed: %s", esp_err_to_name(err));
        deinit();
        return err;
    }

    err = esp_lcd_panel_reset(panel_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_lcd_panel_reset failed: %s", esp_err_to_name(err));
        deinit();
        return err;
    }

    err = esp_lcd_panel_init(panel_);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_lcd_panel_init failed: %s", esp_err_to_name(err));
        deinit();
        return err;
    }

    if (num_fbs_ == 2u) {
        err = esp_lcd_rgb_panel_get_frame_buffer(panel_, 2, &fbs_[0], &fbs_[1]);
    } else {
        err = esp_lcd_rgb_panel_get_frame_buffer(panel_, 1, &fbs_[0]);
    }
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "esp_lcd_rgb_panel_get_frame_buffer failed: %s", esp_err_to_name(err));
        deinit();
        return err;
    }

    ESP_LOGI(kTag, "RGB panel ready (fb0=%p, fb1=%p)", fbs_[0], fbs_[1]);
    return ESP_OK;
}

void DisplayRgb::deinit() noexcept {
    if (panel_ != nullptr) {
        esp_lcd_panel_del(panel_);
        panel_ = nullptr;
    }
    if (gui_ready_sem_ != nullptr) {
        vSemaphoreDelete(gui_ready_sem_);
        gui_ready_sem_ = nullptr;
    }
    if (vsync_sem_ != nullptr) {
        vSemaphoreDelete(vsync_sem_);
        vsync_sem_ = nullptr;
    }
    fbs_[0]        = nullptr;
    fbs_[1]        = nullptr;
    num_fbs_       = 0;
    last_frame_us_  = 0;
    frame_count_    = 0u;
    underrun_count_ = 0u;
}

esp_err_t DisplayRgb::fill_solid_rgb565(uint16_t color, size_t fb_index) noexcept {
    if (panel_ == nullptr || fb_index >= num_fbs_ || fbs_[fb_index] == nullptr) {
        return ESP_ERR_INVALID_STATE;
    }
    namespace b = board::active;
    auto* pixels = static_cast<uint16_t*>(fbs_[fb_index]);
    const size_t total_px = static_cast<size_t>(b::kLcdHRes) * b::kLcdVRes;
    for (size_t i = 0; i < total_px; ++i) {
        pixels[i] = color;
    }
    return ESP_OK;
}

esp_err_t DisplayRgb::render_test_pattern(uint32_t frame_tick, size_t fb_index) noexcept {
    if (panel_ == nullptr || fb_index >= num_fbs_ || fbs_[fb_index] == nullptr) {
        return ESP_ERR_INVALID_STATE;
    }
    namespace b = board::active;
    static constexpr uint16_t kPalette[8] = {
        0xF800u,  // Red
        0x07E0u,  // Green
        0x001Fu,  // Blue
        0xFFE0u,  // Yellow
        0x07FFu,  // Cyan
        0xF81Fu,  // Magenta
        0xFFFFu,  // White
        0x10A2u,  // Dark slate
    };

    auto* pixels = static_cast<uint16_t*>(fbs_[fb_index]);
    const uint32_t shift = (frame_tick * 4u) % b::kLcdHRes;
    for (uint16_t y = 0; y < b::kLcdVRes; ++y) {
        uint16_t* row = pixels + static_cast<size_t>(y) * b::kLcdHRes;
        const bool border = (y < 4u || y >= b::kLcdVRes - 4u);
        for (uint16_t x = 0; x < b::kLcdHRes; ++x) {
            if (border || x < 4u || x >= b::kLcdHRes - 4u) {
                row[x] = 0xFFFFu;  // 4px alignment frame to detect any RGB horizontal shift
            } else {
                const uint32_t idx = ((static_cast<uint32_t>(x) + shift) / 100u) & 7u;
                row[x] = kPalette[idx];
            }
        }
    }
    return ESP_OK;
}

esp_err_t DisplayRgb::restart() noexcept {
    if (panel_ == nullptr) {
        return ESP_ERR_INVALID_STATE;
    }
    return esp_lcd_rgb_panel_restart(panel_);
}

}  // namespace openplaten::hal
