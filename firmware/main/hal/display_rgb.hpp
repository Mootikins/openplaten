#pragma once

#include <atomic>
#include <cstddef>
#include <cstdint>

#include "esp_err.h"
#include "esp_lcd_panel_ops.h"
#include "esp_lcd_panel_rgb.h"

#include "board_profile.hpp"

namespace cyd::hal {

static_assert(std::atomic<uint32_t>::is_always_lock_free,
              "DisplayRgb ISR atomic counters must be lock-free on ESP32-S3");
static_assert(board::active::kLcdVRes % board::active::kBounceBufferLines == 0u &&
                  (board::active::kLcdVRes / board::active::kBounceBufferLines) % 2u == 0u,
              "Active board bounce buffer geometry invalid for ESP-IDF RGB panel");

/// Compile-time Phase 0B render mode benchmark toggle:
///   1 = DIRECT mode (2 PSRAM framebuffers owned by RGB driver + avoid_tearing)
///   0 = PARTIAL mode (1 PSRAM framebuffer owned by RGB driver; benchmark on 1024x600!)
#ifndef CYD_DISPLAY_MODE_DIRECT
#define CYD_DISPLAY_MODE_DIRECT 1
#endif

enum class DisplayRenderMode : uint8_t {
    Partial1Fb = 0,
    Direct2Fb  = 1,
};

struct DisplayRgbConfig {
    uint32_t pclk_hz       = board::active::kLcdPclkDefaultHz;
    int      pinned_core   = board::active::kCoreDisplayUi;  // Core 1 owns RGB ISR + LVGL exclusively
    DisplayRenderMode mode =
#if CYD_DISPLAY_MODE_DIRECT
        DisplayRenderMode::Direct2Fb;
#else
        DisplayRenderMode::Partial1Fb;
#endif
};

/// 16-bit Parallel RGB565 Panel Driver (active board profile: 1024x600 LCD-5B or 800x480 LCD-5).
///
/// Key architecture invariants (ARCHITECTURE.md Section 3.3):
///  - Initialized from a task pinned to `cfg.pinned_core` so RGB DMA interrupts
///    bind to that core.
///  - Uses `fb_in_psram = 1` + internal DMA SRAM bounce buffers (`board::active::kBounceBufferSizePx`)
///    allocated BEFORE Wi-Fi / networking starts.
///  - Tracks frame count and bounce/underrun anomalies via IRAM-safe atomics.
class DisplayRgb {
public:
    DisplayRgb() noexcept = default;
    ~DisplayRgb() noexcept;

    DisplayRgb(const DisplayRgb&)            = delete;
    DisplayRgb& operator=(const DisplayRgb&) = delete;

    /// Initialize panel on `cfg.pinned_core`. Must be called BEFORE Wi-Fi/TLS init.
    [[nodiscard]] esp_err_t init_pinned(const DisplayRgbConfig& cfg = {}) noexcept;

    void deinit() noexcept;

    /// Fill active framebuffer with a solid RGB565 color (Phase 0A/0B smoke & stress test).
    [[nodiscard]] esp_err_t fill_solid_rgb565(uint16_t color, size_t fb_index = 0) noexcept;

    /// Render a moving color-bar pattern into framebuffer `fb_index` (Phase 0B soak test).
    [[nodiscard]] esp_err_t render_test_pattern(uint32_t frame_tick, size_t fb_index = 0) noexcept;

    /// Trigger an RGB panel restart if bounce-buffer underrun recovery is required.
    [[nodiscard]] esp_err_t restart() noexcept;

    [[nodiscard]] esp_lcd_panel_handle_t panel_handle() const noexcept { return panel_; }
    [[nodiscard]] size_t num_framebuffers() const noexcept { return num_fbs_; }
    [[nodiscard]] DisplayRenderMode mode() const noexcept { return cfg_.mode; }
    [[nodiscard]] uint32_t frame_count() const noexcept {
        return frame_count_.load(std::memory_order_relaxed);
    }
    [[nodiscard]] uint32_t underrun_count() const noexcept {
        return underrun_count_.load(std::memory_order_relaxed);
    }
    [[nodiscard]] bool is_initialized() const noexcept { return panel_ != nullptr; }

private:
    static bool IRAM_ATTR on_bounce_frame_finish_isr(esp_lcd_panel_handle_t panel,
                                                     const esp_lcd_rgb_panel_event_data_t* edata,
                                                     void* user_ctx);
    static void init_task_trampoline(void* arg);

    [[nodiscard]] esp_err_t init_on_current_core() noexcept;

    DisplayRgbConfig cfg_{};
    esp_lcd_panel_handle_t panel_ = nullptr;
    void* fbs_[2]                 = {nullptr, nullptr};
    size_t num_fbs_               = 0;

    std::atomic<uint32_t> frame_count_{0};
    std::atomic<uint32_t> underrun_count_{0};
    int64_t last_frame_us_      = 0;
    int64_t stall_threshold_us_ = 150'000;
};

}  // namespace cyd::hal
