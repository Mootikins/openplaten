#include "ui/lvgl_scene.hpp"

#include <cstdio>
#include <cstring>

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_lvgl_port.h"
#include "esp_timer.h"

#include "board_profile.hpp"

namespace cyd::ui {

namespace {

constexpr const char* kTag = "cyd_ui";

// Polished dark hardware palette (1024x600 DeskOS deck)
constexpr uint32_t kColBgRoot       = 0x060B14u;
constexpr uint32_t kColBgChrome     = 0x0B1220u;
constexpr uint32_t kColBgCard       = 0x0F172Au;
constexpr uint32_t kColBorderSubtle = 0x1E293Bu;
constexpr uint32_t kColBorderAccent = 0x38BDF8u;
constexpr uint32_t kColTextPrimary  = 0xF8FAFCu;
constexpr uint32_t kColTextMuted    = 0x94A3B8u;
constexpr uint32_t kColStatusWait   = 0xF59E0Bu;
constexpr uint32_t kColStatusOk     = 0x10B981u;
constexpr uint32_t kColTabActive    = 0x1D4ED8u;
constexpr uint32_t kColTabInactive  = 0x1E293Bu;

constexpr int32_t kChromeHeightPx   = 48;
constexpr int32_t kGridPadPx        = 12;
constexpr int32_t kGridGapPx        = 10;
constexpr uint64_t kSliderThrottleMs = 20u;

uint64_t now_ms() noexcept {
    return static_cast<uint64_t>(esp_timer_get_time() / 1000LL);
}

/// Slightly brighten a 24-bit RGB color for optimistic pressed button styling.
uint32_t brighten_rgb24(uint32_t rgb, int delta) noexcept {
    const auto clamp8 = [](int v) noexcept -> uint32_t {
        if (v < 0) return 0u;
        if (v > 255) return 255u;
        return static_cast<uint32_t>(v);
    };
    const int r = static_cast<int>((rgb >> 16u) & 0xFFu) + delta;
    const int g = static_cast<int>((rgb >> 8u) & 0xFFu) + delta;
    const int b = static_cast<int>(rgb & 0xFFu) + delta;
    return (clamp8(r) << 16u) | (clamp8(g) << 8u) | clamp8(b);
}

void copy_cstr(char* dst, size_t dst_cap, std::string_view src) noexcept {
    if (dst_cap == 0u) return;
    const size_t n = src.size() < (dst_cap - 1u) ? src.size() : (dst_cap - 1u);
    if (n > 0u) {
        std::memcpy(dst, src.data(), n);
    }
    dst[n] = '\0';
}

int32_t calc_percent(int32_t val, int32_t min_v, int32_t max_v) noexcept {
    if (max_v <= min_v) return 0;
    const int64_t num = static_cast<int64_t>(val - min_v) * 100LL;
    const int64_t den = static_cast<int64_t>(max_v - min_v);
    int64_t pct       = (num + den / 2LL) / den;
    if (pct < 0) pct = 0;
    if (pct > 100) pct = 100;
    return static_cast<int32_t>(pct);
}

}  // namespace

// ============================================================================
// Direct LVGL 9 Display Callbacks (IRAM-Safe VSYNC via DisplayRgb)
// ============================================================================

void LvglSceneUi::disp_flush_cb(lv_display_t* disp, const lv_area_t* area, uint8_t* px_map) {
    auto* self = static_cast<LvglSceneUi*>(lv_display_get_user_data(disp));
    if (self == nullptr || self->display_ == nullptr || !self->display_->is_initialized()) {
        lv_display_flush_ready(disp);
        return;
    }

    if (self->display_->num_framebuffers() >= 2u) {
        // 2-FB DIRECT mode: finish PSRAM cache writeback + cur_fb_index flip FIRST, then
        // arm the IRAM-safe bounce-frame-complete ISR and wait for the next VSYNC so LVGL
        // never draws into the live scanning buffer prematurely (zero tearing).
        if (lv_display_flush_is_last(disp)) {
            (void)esp_lcd_panel_draw_bitmap(
                self->display_->panel_handle(),
                0,
                0,
                lv_display_get_horizontal_resolution(disp),
                lv_display_get_vertical_resolution(disp),
                px_map);
            self->display_->arm_and_wait_vsync(120u);
        }
    } else {
        // 1-FB PARTIAL mode: copy dirty area into single PSRAM framebuffer.
        (void)esp_lcd_panel_draw_bitmap(
            self->display_->panel_handle(),
            area->x1,
            area->y1,
            area->x2 + 1,
            area->y2 + 1,
            px_map);
    }

    lv_display_flush_ready(disp);
}

void LvglSceneUi::disp_invalidate_cb(lv_event_t* /*e*/) {
    (void)lvgl_port_task_wake(LVGL_PORT_EVENT_DISPLAY, nullptr);
}

void LvglSceneUi::touch_read_wrapper_cb(lv_indev_t* indev, lv_indev_data_t* data) {
    auto* self = static_cast<LvglSceneUi*>(lv_indev_get_user_data(indev));
    if (self == nullptr || self->orig_touch_read_cb_ == nullptr) {
        data->state = LV_INDEV_STATE_RELEASED;
        return;
    }

    self->orig_touch_read_cb_(indev, data);

    if (data->state == LV_INDEV_STATE_PRESSED) {
        // Check display_blanked_ and latch suppressing_wake_touch_ BEFORE calling
        // record_touch_now() so Core 0 cannot clear display_blanked_ mid-race!
        if (self->display_blanked_.load(std::memory_order_acquire)) {
            self->suppressing_wake_touch_ = true;
        }
        self->record_touch_now();
        if (self->suppressing_wake_touch_) {
            // Consume first wake touch so underlying buttons/sliders never fire!
            data->state = LV_INDEV_STATE_RELEASED;
        }
    } else {
        self->suppressing_wake_touch_ = false;
    }
}

// ============================================================================
// Initialization (Core 1 LVGL Port + Direct RGB Display + GT911 Touch)
// ============================================================================

LvglSceneUi::~LvglSceneUi() noexcept {
    deinit();
}

void LvglSceneUi::deinit() noexcept {
    if (!initialized_) {
        return;
    }
    lvgl_port_lock(0);
    unpin_all_rendered_assets_locked();
    for (int attempt = 0; attempt < 5 && deferred_unpin_count_ > 0u; ++attempt) {
        flush_deferred_unpins_locked(pdMS_TO_TICKS(50));
    }
    if (grid_panel_ != nullptr) {
        lv_obj_clean(grid_panel_);
    }
    rendered_widget_count_ = 0;
    if (drain_timer_ != nullptr) {
        lv_timer_delete(drain_timer_);
        drain_timer_ = nullptr;
    }
    if (clock_timer_ != nullptr) {
        lv_timer_delete(clock_timer_);
        clock_timer_ = nullptr;
    }
    if (toast_timer_ != nullptr) {
        lv_timer_delete(toast_timer_);
        toast_timer_ = nullptr;
    }
    if (disp_ != nullptr) {
        lv_display_delete(disp_);
        disp_ = nullptr;
    }
    if (partial_draw_buf_ != nullptr) {
        heap_caps_free(partial_draw_buf_);
        partial_draw_buf_ = nullptr;
    }
    lvgl_port_unlock();
    initialized_ = false;
}

esp_err_t LvglSceneUi::init(hal::DisplayRgb* display,
                            esp_lcd_touch_handle_t touch_handle,
                            TransactionalSceneReceiver* scene_rx,
                            SemaphoreHandle_t scene_mutex,
                            RefCountedAssetCache* asset_cache,
                            SemaphoreHandle_t asset_mutex,
                            std::string_view device_id) noexcept {
    namespace b = board::active;

    if (display == nullptr || !display->is_initialized() ||
        scene_rx == nullptr || scene_mutex == nullptr) {
        return ESP_ERR_INVALID_ARG;
    }
    if (initialized_) {
        return ESP_OK;
    }

    display_     = display;
    scene_rx_    = scene_rx;
    scene_mutex_ = scene_mutex;
    asset_cache_ = asset_cache;
    asset_mutex_ = asset_mutex;
    (void)device_id_.assign(device_id);

    notif_queue_       = xQueueCreate(16, sizeof(UiNotification));
    input_queue_       = xQueueCreate(32, sizeof(UiInputItem));
    render_done_queue_ = xQueueCreate(8, sizeof(SceneRenderResult));
    if (notif_queue_ == nullptr || input_queue_ == nullptr || render_done_queue_ == nullptr) {
        ESP_LOGE(kTag, "Failed to create UI FreeRTOS queues");
        return ESP_ERR_NO_MEM;
    }

    // 1. Initialize esp_lvgl_port pinned exclusively to Core 1
    lvgl_port_cfg_t lvgl_cfg = ESP_LVGL_PORT_INIT_CONFIG();
    lvgl_cfg.task_priority     = 4;
    lvgl_cfg.task_stack        = 8192;
    lvgl_cfg.task_affinity     = b::kCoreDisplayUi;
    lvgl_cfg.task_max_sleep_ms = 50;
    lvgl_cfg.timer_period_ms   = 5;

    esp_err_t err = lvgl_port_init(&lvgl_cfg);
    if (err != ESP_OK) {
        ESP_LOGE(kTag, "lvgl_port_init failed: %s", esp_err_to_name(err));
        return err;
    }

    // 2. Directly register the LVGL 9 display (bypassing lvgl_port_add_disp_rgb so
    //    DisplayRgb's IRAM_ATTR bounce ISR stays registered under CONFIG_LCD_RGB_ISR_IRAM_SAFE=y).
    lvgl_port_lock(0);
    disp_ = lv_display_create(b::kLcdHRes, b::kLcdVRes);
    if (disp_ == nullptr) {
        lvgl_port_unlock();
        ESP_LOGE(kTag, "lv_display_create failed");
        return ESP_ERR_NO_MEM;
    }
    lv_display_set_user_data(disp_, this);
    lv_display_set_color_format(disp_, LV_COLOR_FORMAT_RGB565);

    if (display_->num_framebuffers() >= 2u) {
        void* fb0 = display_->framebuffer(0u);
        void* fb1 = display_->framebuffer(1u);
        const uint32_t fb_bytes =
            static_cast<uint32_t>(b::kLcdHRes) * static_cast<uint32_t>(b::kLcdVRes) *
            static_cast<uint32_t>(sizeof(uint16_t));
        lv_display_set_buffers(disp_, fb0, fb1, fb_bytes, LV_DISPLAY_RENDER_MODE_DIRECT);
    } else {
        const uint32_t partial_bytes =
            static_cast<uint32_t>(b::kLcdHRes) * 40u * static_cast<uint32_t>(sizeof(uint16_t));
        partial_draw_buf_ = heap_caps_aligned_alloc(4u, partial_bytes, MALLOC_CAP_SPIRAM);
        if (partial_draw_buf_ == nullptr) {
            lv_display_delete(disp_);
            disp_ = nullptr;
            lvgl_port_unlock();
            ESP_LOGE(kTag, "Failed to allocate PSRAM partial draw buffer");
            return ESP_ERR_NO_MEM;
        }
        lv_display_set_buffers(
            disp_, partial_draw_buf_, nullptr, partial_bytes, LV_DISPLAY_RENDER_MODE_PARTIAL);
    }

    lv_display_set_flush_cb(disp_, &LvglSceneUi::disp_flush_cb);
    lv_display_add_event_cb(disp_, &LvglSceneUi::disp_invalidate_cb, LV_EVENT_INVALIDATE_AREA, nullptr);
    lv_display_add_event_cb(disp_, &LvglSceneUi::disp_invalidate_cb, LV_EVENT_REFR_REQUEST, nullptr);
    lvgl_port_unlock();

    // 3. Attach GT911 touch controller if available
    if (touch_handle != nullptr) {
        lvgl_port_touch_cfg_t touch_cfg{};
        touch_cfg.disp    = disp_;
        touch_cfg.handle  = touch_handle;
        touch_cfg.scale.x = 1.0f;
        touch_cfg.scale.y = 1.0f;
        indev_ = lvgl_port_add_touch(&touch_cfg);
        if (indev_ == nullptr) {
            ESP_LOGW(kTag, "lvgl_port_add_touch returned NULL (touch disabled)");
        } else {
            lvgl_port_lock(0);
            lv_indev_set_long_press_time(indev_, 500u);
            orig_touch_read_cb_ = lv_indev_get_read_cb(indev_);
            if (orig_touch_read_cb_ != nullptr) {
                lv_indev_set_user_data(indev_, this);
                lv_indev_set_read_cb(indev_, &LvglSceneUi::touch_read_wrapper_cb);
            }
            lvgl_port_unlock();
        }
    }

    // 4. Build initial Standby UI and arm Core 1 queue-drain + 1s clock timers
    lvgl_port_lock(0);
    build_base_chrome_locked();
    build_standby_locked();
    drain_timer_ = lv_timer_create(&LvglSceneUi::drain_timer_cb, 16u, this);
    clock_timer_ = lv_timer_create(&LvglSceneUi::clock_timer_cb, 1000u, this);
    lvgl_port_unlock();

    (void)lvgl_port_task_wake(LVGL_PORT_EVENT_DISPLAY, nullptr);

    initialized_ = true;
    ESP_LOGI(kTag, "LVGL 9.3 interactive scene renderer active on Core %d (%ux%u %s, touch=%s)",
             b::kCoreDisplayUi,
             static_cast<unsigned>(b::kLcdHRes),
             static_cast<unsigned>(b::kLcdVRes),
             display_->num_framebuffers() >= 2u ? "DIRECT-2FB" : "PARTIAL-1FB",
             indev_ != nullptr ? "GT911" : "none");
    return ESP_OK;
}

// ============================================================================
// Core 0 Queue Producers / Consumers (Zero LVGL Lock Calls!)
// ============================================================================

void LvglSceneUi::notify_render_scene(uint64_t rev) noexcept {
    if (rev > 0u) {
        // Clear any coalesced pre-commit SwitchTab so an older scene's WidgetPatch
        // cannot override the newly committed scene's active_tab_index.
        pending_hub_tab_switch_.store(-1, std::memory_order_release);
        pending_render_rev_.store(rev, std::memory_order_release);
    }
}

void LvglSceneUi::notify_dirty_widgets(uint64_t rev) noexcept {
    if (rev > 0u) {
        pending_dirty_rev_.store(rev, std::memory_order_release);
    }
}

void LvglSceneUi::notify_switch_tab(uint8_t tab_index) noexcept {
    if (tab_index < kMaxTabsPerScene) {
        pending_hub_tab_switch_.store(static_cast<int8_t>(tab_index), std::memory_order_release);
    }
}

void LvglSceneUi::notify_toast(std::string_view message, uint32_t duration_ms) noexcept {
    if (notif_queue_ == nullptr) return;
    UiNotification n{};
    n.kind        = UiNotifKind::ShowToast;
    n.duration_ms = duration_ms;
    copy_cstr(n.text, sizeof(n.text), message);
    (void)xQueueSend(notif_queue_, &n, 0);
}

void LvglSceneUi::notify_status(bool connected,
                                ActiveTransportCode active_transport,
                                bool usb_active,
                                bool wifi_connected,
                                std::string_view device_id,
                                uint64_t utc_epoch_secs) noexcept {
    if (notif_queue_ == nullptr) return;
    UiNotification n{};
    n.kind             = UiNotifKind::UpdateStatus;
    n.connected        = connected;
    n.active_transport = active_transport;
    n.usb_active       = usb_active;
    n.wifi_connected   = wifi_connected;
    n.utc_epoch_secs   = utc_epoch_secs;
    copy_cstr(n.text, sizeof(n.text), device_id);
    (void)xQueueSend(notif_queue_, &n, 0);
}

bool LvglSceneUi::poll_input_event(UiInputItem& out) noexcept {
    if (input_queue_ == nullptr) return false;
    return xQueueReceive(input_queue_, &out, 0) == pdTRUE;
}

bool LvglSceneUi::poll_render_done(SceneRenderResult& out) noexcept {
    if (render_done_queue_ == nullptr) return false;
    return xQueueReceive(render_done_queue_, &out, 0) == pdTRUE;
}

// ============================================================================
// Core 1 UI Builders & Event Handlers
// ============================================================================

void LvglSceneUi::record_touch_now() noexcept {
    last_touch_ms_.store(now_ms(), std::memory_order_relaxed);
}

void LvglSceneUi::enqueue_input(std::string_view widget_id,
                                InputKind kind,
                                bool has_value,
                                int32_t value) noexcept {
    if (input_queue_ == nullptr || widget_id.empty()) return;
    // Preserve headroom for discrete Press/Release/SliderEnd/TabSelect events during fast drags.
    if (kind == InputKind::SliderMove && uxQueueSpacesAvailable(input_queue_) <= 4u) {
        return;
    }
    UiInputItem item{};
    item.scene_rev = rendered_rev_;
    item.kind      = kind;
    item.has_value = has_value;
    item.value     = value;
    copy_cstr(item.widget_id, sizeof(item.widget_id), widget_id);
    (void)xQueueSend(input_queue_, &item, 0);
}

void LvglSceneUi::build_base_chrome_locked() noexcept {
    namespace b = board::active;

    root_scr_ = lv_screen_active();
    lv_obj_clean(root_scr_);
    lv_obj_remove_flag(root_scr_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_style_bg_color(root_scr_, lv_color_hex(kColBgRoot), 0);
    lv_obj_set_style_bg_opa(root_scr_, LV_OPA_COVER, 0);
    lv_obj_set_style_pad_all(root_scr_, 0, 0);
    lv_obj_set_style_border_width(root_scr_, 0, 0);

    // --- Top Chrome Bar (1024x48) ---
    chrome_bar_ = lv_obj_create(root_scr_);
    lv_obj_remove_flag(chrome_bar_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(chrome_bar_, 0, 0);
    lv_obj_set_size(chrome_bar_, b::kLcdHRes, kChromeHeightPx);
    lv_obj_set_style_bg_color(chrome_bar_, lv_color_hex(kColBgChrome), 0);
    lv_obj_set_style_bg_opa(chrome_bar_, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(chrome_bar_, 0, 0);
    lv_obj_set_style_border_width(chrome_bar_, 1, 0);
    lv_obj_set_style_border_side(chrome_bar_, LV_BORDER_SIDE_BOTTOM, 0);
    lv_obj_set_style_border_color(chrome_bar_, lv_color_hex(kColBorderSubtle), 0);
    lv_obj_set_style_pad_hor(chrome_bar_, 14, 0);
    lv_obj_set_style_pad_ver(chrome_bar_, 0, 0);

    // Left: Brand + live status pill
    lv_obj_t* brand = lv_label_create(chrome_bar_);
    lv_label_set_text(brand, "cyd-deck");
    lv_obj_set_style_text_font(brand, &lv_font_montserrat_20, 0);
    lv_obj_set_style_text_color(brand, lv_color_hex(kColTextPrimary), 0);
    lv_obj_align(brand, LV_ALIGN_LEFT_MID, 0, 0);

    status_pill_ = lv_obj_create(chrome_bar_);
    lv_obj_remove_flag(status_pill_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(status_pill_, LV_SIZE_CONTENT, 28);
    lv_obj_set_style_bg_color(status_pill_, lv_color_hex(0x2B2110u), 0);
    lv_obj_set_style_bg_opa(status_pill_, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(status_pill_, 1, 0);
    lv_obj_set_style_border_color(status_pill_, lv_color_hex(kColStatusWait), 0);
    lv_obj_set_style_radius(status_pill_, 14, 0);
    lv_obj_set_style_pad_hor(status_pill_, 12, 0);
    lv_obj_set_style_pad_ver(status_pill_, 3, 0);
    lv_obj_align(status_pill_, LV_ALIGN_LEFT_MID, 114, 0);

    status_label_ = lv_label_create(status_pill_);
    lv_label_set_text(status_label_, "Waiting for Hub · USB");
    lv_obj_set_style_text_font(status_label_, &lv_font_montserrat_14, 0);
    lv_obj_set_style_text_color(status_label_, lv_color_hex(kColStatusWait), 0);
    lv_obj_center(status_label_);

    // Center: Interactive Tab Strip (populated when scene has >1 tabs)
    tab_strip_ = lv_obj_create(chrome_bar_);
    lv_obj_remove_flag(tab_strip_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(tab_strip_, LV_SIZE_CONTENT, 34);
    lv_obj_set_style_bg_opa(tab_strip_, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(tab_strip_, 0, 0);
    lv_obj_set_style_pad_all(tab_strip_, 0, 0);
    lv_obj_set_style_pad_column(tab_strip_, 8, 0);
    lv_obj_set_flex_flow(tab_strip_, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(tab_strip_, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_align(tab_strip_, LV_ALIGN_CENTER, 30, 0);

    // Right: Live Clock + Device ID
    chrome_clock_label_ = lv_label_create(chrome_bar_);
    lv_label_set_text(chrome_clock_label_, "--:--:--");
    lv_obj_set_style_text_font(chrome_clock_label_, &lv_font_montserrat_16, 0);
    lv_obj_set_style_text_color(chrome_clock_label_, lv_color_hex(kColTextPrimary), 0);
    lv_obj_align(chrome_clock_label_, LV_ALIGN_RIGHT_MID, 0, 0);

    chrome_devid_label_ = lv_label_create(chrome_bar_);
    char dev_cstr[kMaxDeviceIdLen + 1]{};
    copy_cstr(dev_cstr, sizeof(dev_cstr), device_id_.view());
    lv_label_set_text(chrome_devid_label_, dev_cstr);
    lv_obj_set_style_text_font(chrome_devid_label_, &lv_font_montserrat_14, 0);
    lv_obj_set_style_text_color(chrome_devid_label_, lv_color_hex(kColTextMuted), 0);
    lv_obj_align(chrome_devid_label_, LV_ALIGN_RIGHT_MID, -94, 0);

    // --- Dynamic Scene Grid Panel (1024x552, hidden until first scene commits) ---
    grid_panel_ = lv_obj_create(root_scr_);
    lv_obj_remove_flag(grid_panel_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(grid_panel_, 0, kChromeHeightPx);
    lv_obj_set_size(grid_panel_, b::kLcdHRes, b::kLcdVRes - kChromeHeightPx);
    lv_obj_set_style_bg_color(grid_panel_, lv_color_hex(kColBgRoot), 0);
    lv_obj_set_style_bg_opa(grid_panel_, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(grid_panel_, 0, 0);
    lv_obj_set_style_radius(grid_panel_, 0, 0);
    lv_obj_set_style_pad_all(grid_panel_, 0, 0);
    lv_obj_add_flag(grid_panel_, LV_OBJ_FLAG_HIDDEN);

    // --- Floating Bottom Toast Pill (hidden until ShowToast arrives) ---
    toast_pill_ = lv_obj_create(root_scr_);
    lv_obj_remove_flag(toast_pill_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_remove_flag(toast_pill_, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_size(toast_pill_, LV_SIZE_CONTENT, LV_SIZE_CONTENT);
    lv_obj_set_style_bg_color(toast_pill_, lv_color_hex(0x1E293Bu), 0);
    lv_obj_set_style_bg_opa(toast_pill_, LV_OPA_90, 0);
    lv_obj_set_style_border_width(toast_pill_, 1, 0);
    lv_obj_set_style_border_color(toast_pill_, lv_color_hex(kColBorderAccent), 0);
    lv_obj_set_style_radius(toast_pill_, 20, 0);
    lv_obj_set_style_pad_hor(toast_pill_, 22, 0);
    lv_obj_set_style_pad_ver(toast_pill_, 10, 0);
    lv_obj_align(toast_pill_, LV_ALIGN_BOTTOM_MID, 0, -18);
    lv_obj_add_flag(toast_pill_, LV_OBJ_FLAG_HIDDEN);

    toast_label_ = lv_label_create(toast_pill_);
    lv_label_set_text(toast_label_, "");
    lv_obj_set_style_text_font(toast_label_, &lv_font_montserrat_16, 0);
    lv_obj_set_style_text_color(toast_label_, lv_color_hex(kColTextPrimary), 0);
    lv_obj_center(toast_label_);
}

void LvglSceneUi::build_standby_locked() noexcept {
    namespace b = board::active;

    standby_panel_ = lv_obj_create(root_scr_);
    lv_obj_remove_flag(standby_panel_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(standby_panel_, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_pos(standby_panel_, 0, kChromeHeightPx);
    lv_obj_set_size(standby_panel_, b::kLcdHRes, b::kLcdVRes - kChromeHeightPx);
    lv_obj_set_style_bg_color(standby_panel_, lv_color_hex(kColBgRoot), 0);
    lv_obj_set_style_bg_opa(standby_panel_, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(standby_panel_, 0, 0);
    lv_obj_set_style_radius(standby_panel_, 0, 0);
    lv_obj_add_event_cb(standby_panel_, &LvglSceneUi::standby_touch_cb, LV_EVENT_PRESSED, this);

    lv_obj_t* card = lv_obj_create(standby_panel_);
    lv_obj_remove_flag(card, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(card, LV_OBJ_FLAG_EVENT_BUBBLE);
    lv_obj_set_size(card, 560, 270);
    lv_obj_set_style_bg_color(card, lv_color_hex(kColBgCard), 0);
    lv_obj_set_style_bg_opa(card, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(card, 1, 0);
    lv_obj_set_style_border_color(card, lv_color_hex(kColBorderSubtle), 0);
    lv_obj_set_style_radius(card, 18, 0);
    lv_obj_set_style_pad_all(card, 26, 0);
    lv_obj_set_flex_flow(card, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_flex_align(card, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_set_style_pad_row(card, 12, 0);
    lv_obj_center(card);

    lv_obj_t* title = lv_label_create(card);
    lv_label_set_text(title, "cyd-deck");
    lv_obj_set_style_text_font(title, &lv_font_montserrat_32, 0);
    lv_obj_set_style_text_color(title, lv_color_hex(kColTextPrimary), 0);

    lv_obj_t* sub = lv_label_create(card);
    lv_label_set_text_fmt(sub, "%ux%u · USB Ready",
                          static_cast<unsigned>(b::kLcdHRes),
                          static_cast<unsigned>(b::kLcdVRes));
    lv_obj_set_style_text_font(sub, &lv_font_montserrat_20, 0);
    lv_obj_set_style_text_color(sub, lv_color_hex(kColBorderAccent), 0);

    standby_devid_label_ = lv_label_create(card);
    char dev_cstr[kMaxDeviceIdLen + 1]{};
    copy_cstr(dev_cstr, sizeof(dev_cstr), device_id_.view());
    lv_label_set_text_fmt(standby_devid_label_, "Device ID: %s", dev_cstr);
    lv_obj_set_style_text_font(standby_devid_label_, &lv_font_montserrat_16, 0);
    lv_obj_set_style_text_color(standby_devid_label_, lv_color_hex(kColTextMuted), 0);

    lv_obj_t* touch_pill = lv_obj_create(card);
    lv_obj_remove_flag(touch_pill, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(touch_pill, LV_OBJ_FLAG_EVENT_BUBBLE);
    lv_obj_set_size(touch_pill, LV_SIZE_CONTENT, LV_SIZE_CONTENT);
    lv_obj_set_style_bg_color(touch_pill, lv_color_hex(0x132238u), 0);
    lv_obj_set_style_bg_opa(touch_pill, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(touch_pill, 1, 0);
    lv_obj_set_style_border_color(touch_pill, lv_color_hex(0x2563EBu), 0);
    lv_obj_set_style_radius(touch_pill, 14, 0);
    lv_obj_set_style_pad_hor(touch_pill, 18, 0);
    lv_obj_set_style_pad_ver(touch_pill, 8, 0);

    standby_touch_label_ = lv_label_create(touch_pill);
    lv_label_set_text(standby_touch_label_, "Tap anywhere to test GT911 touch (taps: 0)");
    lv_obj_set_style_text_font(standby_touch_label_, &lv_font_montserrat_14, 0);
    lv_obj_set_style_text_color(standby_touch_label_, lv_color_hex(kColTextPrimary), 0);
    lv_obj_center(standby_touch_label_);

    // Ensure toast always stays above standby & grid layers
    lv_obj_move_foreground(toast_pill_);
}

void LvglSceneUi::standby_touch_cb(lv_event_t* e) {
    auto* self = static_cast<LvglSceneUi*>(lv_event_get_user_data(e));
    if (self == nullptr) return;
    self->record_touch_now();
    ++self->standby_tap_count_;

    lv_point_t pt{0, 0};
    lv_indev_t* indev = lv_indev_active();
    if (indev != nullptr) {
        lv_indev_get_point(indev, &pt);
    }
    if (self->standby_touch_label_ != nullptr) {
        lv_label_set_text_fmt(self->standby_touch_label_,
                              "GT911 Touch OK · taps: %lu · (%ld, %ld)",
                              static_cast<unsigned long>(self->standby_tap_count_),
                              static_cast<long>(pt.x),
                              static_cast<long>(pt.y));
    }
}

void LvglSceneUi::tab_button_cb(lv_event_t* e) {
    auto* ctx = static_cast<TabButtonCtx*>(lv_event_get_user_data(e));
    if (ctx == nullptr || ctx->self == nullptr) return;
    LvglSceneUi* self = ctx->self;
    self->record_touch_now();

    if (ctx->tab_index == self->active_tab_index_) {
        return;
    }

    // Defer tab strip & grid rebuild to drain_timer_cb so we never destroy the clicked
    // tab button synchronously inside its own LV_EVENT_CLICKED callback.
    self->pending_tab_switch_ = static_cast<int8_t>(ctx->tab_index);
}

void LvglSceneUi::widget_button_cb(lv_event_t* e) {
    auto* ctx = static_cast<WidgetEventCtx*>(lv_event_get_user_data(e));
    if (ctx == nullptr || ctx->self == nullptr) return;
    LvglSceneUi* self = ctx->self;
    if (ctx->widget_index >= self->rendered_widget_count_) return;

    RenderedWidget& rw         = self->rendered_widgets_[ctx->widget_index];
    const lv_event_code_t code = lv_event_get_code(e);
    // Use current_target (the card container) rather than bubbled child target (e.g. MediaCard text_col).
    lv_obj_t* card_obj         = lv_event_get_current_target_obj(e);
    const bool is_disabled     = (card_obj != nullptr && lv_obj_has_state(card_obj, LV_STATE_DISABLED));

    if (code == LV_EVENT_PRESSED) {
        if (is_disabled) return;
        self->record_touch_now();
        rw.active_press = true;
        self->enqueue_input(rw.id.view(), InputKind::Press);
    } else if (code == LV_EVENT_LONG_PRESSED) {
        if (is_disabled || !rw.active_press) return;
        self->record_touch_now();
        self->enqueue_input(rw.id.view(), InputKind::LongPress);
    } else if (code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST) {
        self->record_touch_now();
        if (rw.active_press) {
            rw.active_press = false;
            self->enqueue_input(rw.id.view(), InputKind::Release);
        }
    }
}

void LvglSceneUi::widget_slider_cb(lv_event_t* e) {
    auto* ctx = static_cast<WidgetEventCtx*>(lv_event_get_user_data(e));
    if (ctx == nullptr || ctx->self == nullptr) return;
    LvglSceneUi* self = ctx->self;
    if (ctx->widget_index >= self->rendered_widget_count_) return;

    RenderedWidget& rw = self->rendered_widgets_[ctx->widget_index];
    if (rw.control == nullptr) return;

    const lv_event_code_t code = lv_event_get_code(e);
    const bool is_disabled     = lv_obj_has_state(rw.control, LV_STATE_DISABLED) ||
                                 (rw.card != nullptr && lv_obj_has_state(rw.card, LV_STATE_DISABLED));
    const int32_t val          = lv_slider_get_value(rw.control);

    if (code == LV_EVENT_PRESSED) {
        if (is_disabled) return;
        self->record_touch_now();
        rw.dragging          = true;
        rw.user_moved_slider = false;
        rw.deferred_slider_val.reset();
    } else if (code == LV_EVENT_VALUE_CHANGED) {
        if (is_disabled) return;
        self->record_touch_now();
        rw.user_moved_slider = true;
        rw.deferred_slider_val.reset();
        const int32_t pct = calc_percent(val, rw.min_val, rw.max_val);
        if (rw.sub_label != nullptr && pct != rw.last_shown_pct) {
            rw.last_shown_pct = pct;
            lv_label_set_text_fmt(rw.sub_label, "%ld%%", static_cast<long>(pct));
        }
        const uint64_t t = now_ms();
        if (t >= rw.last_emit_ms && (t - rw.last_emit_ms) >= kSliderThrottleMs) {
            rw.last_emit_ms = t;
            self->enqueue_input(rw.id.view(), InputKind::SliderMove, true, val);
        }
    } else if (code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST) {
        self->record_touch_now();
        if (rw.dragging) {
            const bool moved  = rw.user_moved_slider;
            rw.dragging       = false;
            rw.user_moved_slider = false;
            rw.last_emit_ms   = now_ms();
            if (!moved && rw.deferred_slider_val.has_value()) {
                // User released without dragging; apply any non-polled Hub patch that arrived mid-press.
                const int32_t target_val = *rw.deferred_slider_val;
                rw.deferred_slider_val.reset();
                if (lv_slider_get_value(rw.control) != target_val) {
                    lv_slider_set_value(rw.control, target_val, LV_ANIM_OFF);
                }
                const int32_t pct = calc_percent(target_val, rw.min_val, rw.max_val);
                if (rw.sub_label != nullptr && pct != rw.last_shown_pct) {
                    rw.last_shown_pct = pct;
                    lv_label_set_text_fmt(rw.sub_label, "%ld%%", static_cast<long>(pct));
                }
            } else {
                rw.deferred_slider_val.reset();
                const int32_t pct = calc_percent(val, rw.min_val, rw.max_val);
                if (rw.sub_label != nullptr && pct != rw.last_shown_pct) {
                    rw.last_shown_pct = pct;
                    lv_label_set_text_fmt(rw.sub_label, "%ld%%", static_cast<long>(pct));
                }
                // Guaranteed final value delivery on release (ARCHITECTURE.md §4.3)
                self->enqueue_input(rw.id.view(), InputKind::SliderEnd, true, val);
            }
        } else if (rw.deferred_slider_val.has_value()) {
            const int32_t target_val = *rw.deferred_slider_val;
            rw.deferred_slider_val.reset();
            if (lv_slider_get_value(rw.control) != target_val) {
                lv_slider_set_value(rw.control, target_val, LV_ANIM_OFF);
            }
            const int32_t pct = calc_percent(target_val, rw.min_val, rw.max_val);
            if (rw.sub_label != nullptr && pct != rw.last_shown_pct) {
                rw.last_shown_pct = pct;
                lv_label_set_text_fmt(rw.sub_label, "%ld%%", static_cast<long>(pct));
            }
        }
    }
}

void LvglSceneUi::emit_synthetic_releases_locked() noexcept {
    for (size_t i = 0; i < rendered_widget_count_; ++i) {
        RenderedWidget& rw = rendered_widgets_[i];
        if (rw.active_press) {
            rw.active_press = false;
            enqueue_input(rw.id.view(), InputKind::Release);
        }
        if (rw.dragging) {
            rw.dragging          = false;
            rw.user_moved_slider = false;
            rw.deferred_slider_val.reset();
            const int32_t val = (rw.control != nullptr) ? lv_slider_get_value(rw.control) : rw.min_val;
            enqueue_input(rw.id.view(), InputKind::SliderEnd, true, val);
        }
    }
}

void LvglSceneUi::flush_deferred_unpins_locked(TickType_t lock_wait) noexcept {
    if (deferred_unpin_count_ == 0u || asset_cache_ == nullptr || asset_mutex_ == nullptr) {
        return;
    }
    if (xSemaphoreTake(asset_mutex_, lock_wait) == pdTRUE) {
        for (size_t i = 0; i < deferred_unpin_count_; ++i) {
            (void)asset_cache_->unpin(deferred_unpins_[i]);
        }
        deferred_unpin_count_ = 0u;
        xSemaphoreGive(asset_mutex_);
    }
}

void LvglSceneUi::unpin_widget_asset_locked(RenderedWidget& rw) noexcept {
    // Always detach the LVGL image source & drop cached descriptor BEFORE unpinning PSRAM bytes!
    if (rw.image_obj != nullptr) {
        lv_image_set_src(rw.image_obj, nullptr);
        lv_image_cache_drop(&rw.image_dsc);
        lv_obj_add_flag(rw.image_obj, LV_OBJ_FLAG_HIDDEN);
    } else if (rw.has_pinned_asset) {
        lv_image_cache_drop(&rw.image_dsc);
    }
    rw.image_dsc = lv_image_dsc_t{};

    if (rw.has_pinned_asset &&
        rw.pinned_slot != kInvalidAssetSlot &&
        asset_cache_ != nullptr &&
        asset_mutex_ != nullptr) {
        // Bounded wait prevents ever stalling Core 1; if busy, defer unpin to next 16ms tick.
        if (xSemaphoreTake(asset_mutex_, pdMS_TO_TICKS(20)) == pdTRUE) {
            for (size_t i = 0; i < deferred_unpin_count_; ++i) {
                (void)asset_cache_->unpin(deferred_unpins_[i]);
            }
            deferred_unpin_count_ = 0u;
            (void)asset_cache_->unpin(rw.pinned_slot);
            xSemaphoreGive(asset_mutex_);
        } else if (deferred_unpin_count_ < deferred_unpins_.size()) {
            deferred_unpins_[deferred_unpin_count_++] = rw.pinned_slot;
        }
    }
    rw.pinned_slot      = kInvalidAssetSlot;
    rw.has_pinned_asset = false;
    rw.pinned_hash16.fill(0u);
}

void LvglSceneUi::unpin_all_rendered_assets_locked() noexcept {
    for (size_t i = 0; i < rendered_widget_count_; ++i) {
        unpin_widget_asset_locked(rendered_widgets_[i]);
    }
    flush_deferred_unpins_locked(pdMS_TO_TICKS(20));
}

void LvglSceneUi::sync_widget_image_locked(
    RenderedWidget& rw,
    const std::optional<std::array<uint8_t, 16>>& target_hash) noexcept {
    if (rw.image_obj == nullptr || asset_cache_ == nullptr || asset_mutex_ == nullptr) {
        return;
    }

    auto is_all_zero_hash16 = [](const std::array<uint8_t, 16>& h) noexcept -> bool {
        uint8_t acc = 0u;
        for (uint8_t b : h) {
            acc |= b;
        }
        return acc == 0u;
    };

    if (!target_hash.has_value() || is_all_zero_hash16(*target_hash)) {
        unpin_widget_asset_locked(rw);
        return;
    }

    // Already pinned and bound to this exact hash16: idempotent (never double-pin!).
    if (rw.has_pinned_asset &&
        std::memcmp(rw.pinned_hash16.data(), target_hash->data(), 16u) == 0) {
        return;
    }

    // Pin the new asset slot first and parse its validated 12-byte LVGL v9.3 header.
    std::optional<uint8_t> new_slot;
    ParsedLvglImageHeader hdr{};
    const uint8_t* pixel_data = nullptr;

    if (xSemaphoreTake(asset_mutex_, pdMS_TO_TICKS(20)) == pdTRUE) {
        new_slot = asset_cache_->pin(*target_hash);
        if (new_slot.has_value()) {
            const std::span<const uint8_t> bytes = asset_cache_->slot_bytes(*new_slot);
            if (parse_lvgl_v9_header(bytes, hdr) &&
                (hdr.cf == kLvglCfRgb565 || hdr.cf == kLvglCfRgb565A8)) {
                pixel_data = bytes.data() + kLvglImageHeaderSize;
            } else {
                (void)asset_cache_->unpin(*new_slot);
                new_slot.reset();
            }
        }
        xSemaphoreGive(asset_mutex_);
    }

    // If the new asset is not cached yet, retain the existing pinned image visible until
    // AssetPutCommit triggers a refresh (avoids a blank flash during live artwork swaps!).
    if (!new_slot.has_value() || pixel_data == nullptr) {
        return;
    }

    // Detach & unpin the previous asset cleanly before switching to the new descriptor.
    unpin_widget_asset_locked(rw);

    rw.image_dsc                   = lv_image_dsc_t{};
    rw.image_dsc.header.magic      = LV_IMAGE_HEADER_MAGIC;  // 0x19
    rw.image_dsc.header.cf         = hdr.cf;                 // 0x12 RGB565 or 0x14 RGB565A8
    rw.image_dsc.header.flags      = hdr.flags;
    rw.image_dsc.header.w          = hdr.width;
    rw.image_dsc.header.h          = hdr.height;
    rw.image_dsc.header.stride     = hdr.stride;
    rw.image_dsc.header.reserved_2 = 0u;
    rw.image_dsc.data_size         = hdr.data_size;
    rw.image_dsc.data              = pixel_data;

    rw.pinned_slot      = *new_slot;
    rw.pinned_hash16    = *target_hash;
    rw.has_pinned_asset = true;

    lv_image_set_src(rw.image_obj, &rw.image_dsc);
    lv_obj_remove_flag(rw.image_obj, LV_OBJ_FLAG_HIDDEN);
}

void LvglSceneUi::apply_widget_enabled_locked(RenderedWidget& rw, bool enabled) noexcept {
    const bool is_clickable_card =
        (rw.kind == WireWidgetKind::Button || rw.kind == WireWidgetKind::MediaCard);
    if (rw.card != nullptr) {
        if (enabled) {
            lv_obj_remove_state(rw.card, LV_STATE_DISABLED);
            if (is_clickable_card) {
                lv_obj_add_flag(rw.card, LV_OBJ_FLAG_CLICKABLE);
            }
        } else {
            lv_obj_add_state(rw.card, LV_STATE_DISABLED);
            lv_obj_remove_flag(rw.card, LV_OBJ_FLAG_CLICKABLE);
            if (rw.active_press) {
                rw.active_press = false;
                enqueue_input(rw.id.view(), InputKind::Release);
            }
        }
    }
    if (rw.kind == WireWidgetKind::Slider && rw.control != nullptr) {
        if (enabled) {
            lv_obj_remove_state(rw.control, LV_STATE_DISABLED);
            lv_obj_add_flag(rw.control, LV_OBJ_FLAG_CLICKABLE);
        } else {
            lv_obj_add_state(rw.control, LV_STATE_DISABLED);
            lv_obj_remove_flag(rw.control, LV_OBJ_FLAG_CLICKABLE);
            if (rw.dragging) {
                rw.dragging          = false;
                rw.user_moved_slider = false;
                rw.deferred_slider_val.reset();
                enqueue_input(rw.id.view(), InputKind::SliderEnd, true, lv_slider_get_value(rw.control));
            }
        }
    }
}

void LvglSceneUi::render_committed_scene_locked(uint64_t expected_rev,
                                                bool emit_render_done,
                                                bool preserve_active_tab) noexcept {
    namespace b = board::active;

    bool ok             = false;
    uint64_t actual_rev = expected_rev;

    if (xSemaphoreTake(scene_mutex_, pdMS_TO_TICKS(100)) == pdTRUE) {
        const WireSceneDocument* doc = scene_rx_->active_scene();
        if (doc != nullptr && !doc->tabs.empty()) {
            actual_rev                 = doc->revision;
            const bool is_first_render = (rendered_rev_ == 0u);
            if (emit_render_done && !preserve_active_tab) {
                if (doc->active_tab_index.has_value() &&
                    *doc->active_tab_index < doc->tabs.size() &&
                    (is_first_render ||
                     active_tab_index_ >= doc->tabs.size() ||
                     doc->active_tab_index != last_scene_startup_tab_)) {
                    active_tab_index_ = *doc->active_tab_index;
                }
                last_scene_startup_tab_ = doc->active_tab_index;
            }
            if (active_tab_index_ >= doc->tabs.size()) {
                active_tab_index_ = 0;
            }

            // Apply scene long-press threshold to GT911 indev
            if (indev_ != nullptr && doc->long_press_ms > 0u) {
                const uint16_t lp_ms = doc->long_press_ms > 5000u
                                           ? 5000u
                                           : static_cast<uint16_t>(doc->long_press_ms);
                lv_indev_set_long_press_time(indev_, lp_ms);
            }

            // Rebuild center tab strip (visible when > 1 tabs)
            lv_obj_clean(tab_strip_);
            tab_btn_count_ = 0;
            if (doc->tabs.size() > 1u) {
                for (size_t ti = 0; ti < doc->tabs.size() && ti < kMaxTabsPerScene; ++ti) {
                    const WireTab& tab = doc->tabs[ti];
                    lv_obj_t* btn      = lv_button_create(tab_strip_);
                    lv_obj_set_size(btn, LV_SIZE_CONTENT, 30);
                    const bool is_cur = (ti == active_tab_index_);
                    lv_obj_set_style_bg_color(btn, lv_color_hex(is_cur ? kColTabActive : kColTabInactive), 0);
                    lv_obj_set_style_bg_opa(btn, LV_OPA_COVER, 0);
                    lv_obj_set_style_radius(btn, 12, 0);
                    lv_obj_set_style_border_width(btn, is_cur ? 1 : 0, 0);
                    lv_obj_set_style_border_color(btn, lv_color_hex(kColBorderAccent), 0);
                    lv_obj_set_style_pad_hor(btn, 14, 0);
                    lv_obj_set_style_pad_ver(btn, 4, 0);

                    tab_ctxs_[ti] = TabButtonCtx{this, static_cast<uint8_t>(ti)};
                    tab_btns_[ti] = btn;
                    ++tab_btn_count_;
                    lv_obj_add_event_cb(btn, &LvglSceneUi::tab_button_cb, LV_EVENT_CLICKED, &tab_ctxs_[ti]);

                    lv_obj_t* lbl = lv_label_create(btn);
                    char title_buf[kMaxWidgetIdLen + 1]{};
                    copy_cstr(title_buf, sizeof(title_buf), tab.title.view());
                    lv_label_set_text(lbl, title_buf);
                    lv_obj_set_style_text_font(lbl, &lv_font_montserrat_14, 0);
                    lv_obj_set_style_text_color(lbl, lv_color_hex(kColTextPrimary), 0);
                    lv_obj_center(lbl);
                }
            }

            // Emit synthetic Release / SliderEnd and unpin ALL previous assets BEFORE
            // destroying old LVGL widget objects (prevents dangling image pointers & pin leaks).
            emit_synthetic_releases_locked();
            unpin_all_rendered_assets_locked();

            // Rebuild dynamic grid for active tab
            lv_obj_clean(grid_panel_);
            rendered_widget_count_ = 0;

            const WireTab& tab      = doc->tabs[active_tab_index_];
            const int32_t grid_w    = static_cast<int32_t>(b::kLcdHRes);
            const int32_t grid_h    = static_cast<int32_t>(b::kLcdVRes) - kChromeHeightPx;
            const int32_t cols      = static_cast<int32_t>(tab.cols);
            const int32_t rows      = static_cast<int32_t>(tab.rows);
            const int32_t usable_w  = grid_w - 2 * kGridPadPx - (cols - 1) * kGridGapPx;
            const int32_t usable_h  = grid_h - 2 * kGridPadPx - (rows - 1) * kGridGapPx;
            const int32_t cell_w    = usable_w / cols;
            const int32_t cell_h    = usable_h / rows;

            for (size_t wi = 0; wi < tab.widgets.size() && wi < kMaxWidgetsPerTab; ++wi) {
                const WireWidget& w = tab.widgets[wi];
                const int32_t x = kGridPadPx + static_cast<int32_t>(w.col) * (cell_w + kGridGapPx);
                const int32_t y = kGridPadPx + static_cast<int32_t>(w.row) * (cell_h + kGridGapPx);
                const int32_t cw = static_cast<int32_t>(w.col_span) * cell_w +
                                   (static_cast<int32_t>(w.col_span) - 1) * kGridGapPx;
                const int32_t ch = static_cast<int32_t>(w.row_span) * cell_h +
                                   (static_cast<int32_t>(w.row_span) - 1) * kGridGapPx;

                RenderedWidget& rw = rendered_widgets_[rendered_widget_count_];
                rw                 = RenderedWidget{};
                rw.id              = w.id;
                rw.kind            = w.kind;
                rw.min_val         = w.min_value.value_or(0);
                rw.max_val         = w.max_value.value_or(1000);
                widget_ctxs_[rendered_widget_count_] =
                    WidgetEventCtx{this, static_cast<uint8_t>(rendered_widget_count_)};

                char lbl_buf[kMaxLabelLen + 1]{};
                copy_cstr(lbl_buf, sizeof(lbl_buf), w.label.view());
                char sub_buf[kMaxLabelLen + 1]{};
                if (w.sublabel.has_value()) {
                    copy_cstr(sub_buf, sizeof(sub_buf), w.sublabel->view());
                }

                lv_obj_t* card = lv_obj_create(grid_panel_);
                lv_obj_remove_flag(card, LV_OBJ_FLAG_SCROLLABLE);
                lv_obj_set_pos(card, x, y);
                lv_obj_set_size(card, cw, ch);
                lv_obj_set_style_bg_color(card, lv_color_hex(w.bg_rgb), 0);
                lv_obj_set_style_bg_opa(card, LV_OPA_COVER, 0);
                lv_obj_set_style_radius(card, 14, 0);
                lv_obj_set_style_border_width(card, w.active ? 2 : 1, 0);
                lv_obj_set_style_border_color(
                    card,
                    lv_color_hex(w.active ? kColBorderAccent : brighten_rgb24(w.bg_rgb, 24)),
                    0);
                lv_obj_set_style_pad_all(card, 10, 0);
                if (!w.visible) {
                    lv_obj_add_flag(card, LV_OBJ_FLAG_HIDDEN);
                }
                rw.card = card;

                switch (w.kind) {
                    case WireWidgetKind::Button: {
                        lv_obj_add_flag(card, LV_OBJ_FLAG_CLICKABLE);
                        lv_obj_set_style_bg_color(
                            card, lv_color_hex(brighten_rgb24(w.bg_rgb, 28)), LV_STATE_PRESSED);
                        lv_obj_set_style_border_color(
                            card, lv_color_hex(kColBorderAccent), LV_STATE_PRESSED);
                        lv_obj_set_flex_flow(card, LV_FLEX_FLOW_COLUMN);
                        lv_obj_set_flex_align(card, LV_FLEX_ALIGN_CENTER,
                                              LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
                        lv_obj_set_style_pad_row(card, 6, 0);

                        lv_obj_t* img = lv_image_create(card);
                        lv_obj_add_flag(img, LV_OBJ_FLAG_HIDDEN);
                        lv_obj_add_flag(img, LV_OBJ_FLAG_EVENT_BUBBLE);
                        lv_obj_set_style_radius(img, 8, 0);
                        lv_obj_set_style_clip_corner(img, true, 0);
                        rw.image_obj = img;
                        sync_widget_image_locked(rw, w.img_hash16);

                        lv_obj_t* lbl = lv_label_create(card);
                        lv_label_set_text(lbl, lbl_buf);
                        lv_label_set_long_mode(lbl, LV_LABEL_LONG_MODE_DOTS);
                        lv_obj_set_width(lbl, cw - 24);
                        lv_obj_set_style_text_align(lbl, LV_TEXT_ALIGN_CENTER, 0);
                        lv_obj_set_style_text_font(lbl, &lv_font_montserrat_20, 0);
                        lv_obj_set_style_text_color(lbl, lv_color_hex(w.fg_rgb), 0);
                        rw.primary_label = lbl;

                        lv_obj_t* sub = lv_label_create(card);
                        lv_label_set_text(sub, sub_buf);
                        lv_label_set_long_mode(sub, LV_LABEL_LONG_MODE_DOTS);
                        lv_obj_set_width(sub, cw - 24);
                        lv_obj_set_style_text_align(sub, LV_TEXT_ALIGN_CENTER, 0);
                        lv_obj_set_style_text_font(sub, &lv_font_montserrat_14, 0);
                        lv_obj_set_style_text_color(sub, lv_color_hex(kColTextMuted), 0);
                        if (!w.sublabel.has_value() || w.sublabel->empty()) {
                            lv_obj_add_flag(sub, LV_OBJ_FLAG_HIDDEN);
                        }
                        rw.sub_label = sub;

                        auto* wctx = &widget_ctxs_[rendered_widget_count_];
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_PRESSED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_LONG_PRESSED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_RELEASED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_PRESS_LOST, wctx);
                        break;
                    }
                    case WireWidgetKind::Slider: {
                        const bool is_vertical = (w.row_span > w.col_span) || (ch > cw);
                        const bool compact_hor = (!is_vertical && ch < 110);
                        const int32_t init_val = w.initial_value.value_or(rw.min_val);
                        const int32_t init_pct = calc_percent(init_val, rw.min_val, rw.max_val);
                        rw.last_shown_pct      = init_pct;

                        lv_obj_t* lbl = lv_label_create(card);
                        lv_label_set_text(lbl, lbl_buf);
                        lv_label_set_long_mode(lbl, LV_LABEL_LONG_MODE_DOTS);
                        lv_obj_set_style_text_font(lbl, &lv_font_montserrat_16, 0);
                        lv_obj_set_style_text_color(lbl, lv_color_hex(w.fg_rgb), 0);
                        if (compact_hor) {
                            lv_obj_set_width(lbl, (cw - 76) > 40 ? (cw - 76) : 40);
                            lv_obj_set_style_text_align(lbl, LV_TEXT_ALIGN_LEFT, 0);
                            lv_obj_align(lbl, LV_ALIGN_TOP_LEFT, 4, 2);
                        } else {
                            lv_obj_set_width(lbl, lv_pct(100));
                            lv_obj_set_style_text_align(lbl, LV_TEXT_ALIGN_CENTER, 0);
                            lv_obj_align(lbl, LV_ALIGN_TOP_MID, 0, 2);
                        }
                        rw.primary_label = lbl;

                        // Fixed width (lv_pct(100)) + centered alignment prevents any card
                        // relayout or bounding-box churn as "%ld%%" changes during drags.
                        lv_obj_t* val_lbl = lv_label_create(card);
                        lv_obj_set_width(val_lbl, lv_pct(100));
                        lv_label_set_text_fmt(val_lbl, "%ld%%", static_cast<long>(init_pct));
                        lv_obj_set_style_text_font(val_lbl, &lv_font_montserrat_16, 0);
                        lv_obj_set_style_text_color(val_lbl, lv_color_hex(kColBorderAccent), 0);
                        if (compact_hor) {
                            lv_obj_set_style_text_align(val_lbl, LV_TEXT_ALIGN_RIGHT, 0);
                            lv_obj_align(val_lbl, LV_ALIGN_TOP_MID, -4, 2);
                        } else {
                            lv_obj_set_style_text_align(val_lbl, LV_TEXT_ALIGN_CENTER, 0);
                            lv_obj_align(val_lbl, LV_ALIGN_BOTTOM_MID, 0, -2);
                        }
                        rw.sub_label = val_lbl;

                        lv_obj_t* slider = lv_slider_create(card);
                        lv_slider_set_range(slider, rw.min_val, rw.max_val);
                        lv_slider_set_value(slider, init_val, LV_ANIM_OFF);
                        if (is_vertical) {
                            const int32_t track_h = (ch - 88) > 48 ? (ch - 88) : 48;
                            lv_obj_set_size(slider, 22, track_h);
                            lv_obj_align(slider, LV_ALIGN_CENTER, 0, 0);
                        } else {
                            const int32_t track_w = (cw - 48) > 64 ? (cw - 48) : 64;
                            lv_obj_set_size(slider, track_w, 20);
                            lv_obj_align(slider,
                                         compact_hor ? LV_ALIGN_BOTTOM_MID : LV_ALIGN_CENTER,
                                         0, compact_hor ? -14 : 0);
                        }
                        lv_obj_set_ext_click_area(slider, 18);
                        lv_obj_set_style_bg_color(slider, lv_color_hex(0x1E293Bu), LV_PART_MAIN);
                        lv_obj_set_style_bg_color(slider, lv_color_hex(kColBorderAccent), LV_PART_INDICATOR);
                        lv_obj_set_style_bg_color(slider, lv_color_hex(kColTextPrimary), LV_PART_KNOB);
                        lv_obj_set_style_pad_all(slider, 6, LV_PART_KNOB);
                        auto* wctx = &widget_ctxs_[rendered_widget_count_];
                        lv_obj_add_event_cb(slider, &LvglSceneUi::widget_slider_cb, LV_EVENT_PRESSED, wctx);
                        lv_obj_add_event_cb(slider, &LvglSceneUi::widget_slider_cb, LV_EVENT_VALUE_CHANGED, wctx);
                        lv_obj_add_event_cb(slider, &LvglSceneUi::widget_slider_cb, LV_EVENT_RELEASED, wctx);
                        lv_obj_add_event_cb(slider, &LvglSceneUi::widget_slider_cb, LV_EVENT_PRESS_LOST, wctx);
                        rw.control = slider;
                        break;
                    }
                    case WireWidgetKind::Gauge: {
                        const int32_t init_val = w.initial_value.value_or(rw.min_val);

                        lv_obj_t* lbl = lv_label_create(card);
                        lv_label_set_text(lbl, lbl_buf);
                        lv_obj_set_style_text_font(lbl, &lv_font_montserrat_16, 0);
                        lv_obj_set_style_text_color(lbl, lv_color_hex(w.fg_rgb), 0);
                        lv_obj_align(lbl, LV_ALIGN_TOP_LEFT, 4, 2);
                        rw.primary_label = lbl;

                        lv_obj_t* val_lbl = lv_label_create(card);
                        if (w.sublabel.has_value() && !w.sublabel->empty()) {
                            lv_label_set_text(val_lbl, sub_buf);
                        } else {
                            lv_label_set_text_fmt(
                                val_lbl, "%ld%%",
                                static_cast<long>(calc_percent(init_val, rw.min_val, rw.max_val)));
                        }
                        lv_obj_set_style_text_font(val_lbl, &lv_font_montserrat_20, 0);
                        lv_obj_set_style_text_color(val_lbl, lv_color_hex(kColBorderAccent), 0);
                        lv_obj_align(val_lbl, LV_ALIGN_TOP_RIGHT, -4, 0);
                        rw.sub_label = val_lbl;

                        lv_obj_t* bar = lv_bar_create(card);
                        lv_bar_set_range(bar, rw.min_val, rw.max_val);
                        lv_bar_set_value(bar, init_val, LV_ANIM_OFF);
                        const int32_t bar_w = (cw - 32) > 48 ? (cw - 32) : 48;
                        lv_obj_set_size(bar, bar_w, 18);
                        lv_obj_align(bar, LV_ALIGN_BOTTOM_MID, 0, -10);
                        lv_obj_set_style_bg_color(bar, lv_color_hex(0x1E293Bu), LV_PART_MAIN);
                        lv_obj_set_style_bg_color(bar, lv_color_hex(w.fg_rgb), LV_PART_INDICATOR);
                        lv_obj_set_style_radius(bar, 9, LV_PART_MAIN);
                        lv_obj_set_style_radius(bar, 9, LV_PART_INDICATOR);
                        rw.control = bar;
                        break;
                    }
                    case WireWidgetKind::Clock: {
                        lv_obj_set_flex_flow(card, LV_FLEX_FLOW_COLUMN);
                        lv_obj_set_flex_align(card, LV_FLEX_ALIGN_CENTER,
                                              LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
                        lv_obj_set_style_pad_row(card, 6, 0);

                        lv_obj_t* cap = lv_label_create(card);
                        lv_label_set_text(cap, lbl_buf[0] != '\0' ? lbl_buf : "UTC Clock");
                        lv_obj_set_style_text_font(cap, &lv_font_montserrat_14, 0);
                        lv_obj_set_style_text_color(cap, lv_color_hex(kColTextMuted), 0);
                        rw.primary_label = cap;

                        lv_obj_t* time_lbl = lv_label_create(card);
                        char hms[16]{};
                        format_clock_hms(hms, sizeof(hms));
                        lv_label_set_text(time_lbl, hms);
                        lv_obj_set_style_text_font(time_lbl, &lv_font_montserrat_32, 0);
                        lv_obj_set_style_text_color(time_lbl, lv_color_hex(w.fg_rgb), 0);
                        rw.sub_label = time_lbl;
                        break;
                    }
                    case WireWidgetKind::MediaCard: {
                        const bool spacious_media = (cw >= 360 && ch >= 200);
                        lv_obj_add_flag(card, LV_OBJ_FLAG_CLICKABLE);
                        lv_obj_set_style_pad_all(card, spacious_media ? 16 : 10, 0);
                        lv_obj_set_style_border_width(card, w.active ? 3 : 1, 0);
                        lv_obj_set_style_bg_color(
                            card, lv_color_hex(brighten_rgb24(w.bg_rgb, 24)), LV_STATE_PRESSED);
                        lv_obj_set_style_border_color(
                            card, lv_color_hex(kColBorderAccent), LV_STATE_PRESSED);
                        lv_obj_set_flex_flow(card, LV_FLEX_FLOW_ROW);
                        lv_obj_set_flex_align(card, LV_FLEX_ALIGN_START,
                                              LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
                        lv_obj_set_style_pad_column(card, spacious_media ? 16 : 12, 0);

                        // Adaptive album art box (up to 96x96 on 2x2 / 3x2 cells, aspect-preserved)
                        int32_t art_px          = ch - (spacious_media ? 44 : 24);
                        const int32_t max_art_w = cw / 3;
                        if (art_px > max_art_w) art_px = max_art_w;
                        if (art_px > 96) art_px = 96;
                        if (art_px < 48) art_px = 48;

                        lv_obj_t* art = lv_image_create(card);
                        lv_obj_set_size(art, art_px, art_px);
                        lv_image_set_inner_align(art, LV_IMAGE_ALIGN_CONTAIN);
                        lv_obj_add_flag(art, LV_OBJ_FLAG_HIDDEN);
                        lv_obj_add_flag(art, LV_OBJ_FLAG_EVENT_BUBBLE);
                        lv_obj_set_style_radius(art, 10, 0);
                        lv_obj_set_style_clip_corner(art, true, 0);
                        rw.image_obj = art;
                        sync_widget_image_locked(rw, w.img_hash16);

                        // Right-aligned title / artist column with clean wrap + ellipsis
                        lv_obj_t* text_col = lv_obj_create(card);
                        lv_obj_remove_flag(text_col, LV_OBJ_FLAG_SCROLLABLE);
                        lv_obj_add_flag(text_col, LV_OBJ_FLAG_EVENT_BUBBLE);
                        lv_obj_set_style_bg_opa(text_col, LV_OPA_TRANSP, 0);
                        lv_obj_set_style_border_width(text_col, 0, 0);
                        lv_obj_set_style_pad_all(text_col, 0, 0);
                        lv_obj_set_flex_grow(text_col, 1);
                        lv_obj_set_height(text_col, LV_SIZE_CONTENT);
                        lv_obj_set_style_max_height(text_col, ch - (spacious_media ? 32 : 20), 0);
                        lv_obj_set_flex_flow(text_col, LV_FLEX_FLOW_COLUMN);
                        lv_obj_set_flex_align(text_col, LV_FLEX_ALIGN_CENTER,
                                              LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER);
                        lv_obj_set_style_pad_row(text_col, spacious_media ? 8 : 4, 0);

                        lv_obj_t* title_lbl = lv_label_create(text_col);
                        lv_label_set_text(title_lbl, lbl_buf);
                        lv_label_set_long_mode(title_lbl, LV_LABEL_LONG_MODE_DOTS);
                        lv_obj_set_width(title_lbl, lv_pct(100));
                        lv_obj_set_style_max_height(title_lbl, spacious_media ? 64 : 48, 0);
                        lv_obj_set_style_text_align(title_lbl, LV_TEXT_ALIGN_LEFT, 0);
                        lv_obj_set_style_text_font(
                            title_lbl,
                            spacious_media ? &lv_font_montserrat_24 : &lv_font_montserrat_20,
                            0);
                        lv_obj_set_style_text_color(title_lbl, lv_color_hex(w.fg_rgb), 0);
                        rw.primary_label = title_lbl;

                        lv_obj_t* artist_lbl = lv_label_create(text_col);
                        lv_label_set_text(artist_lbl, sub_buf);
                        lv_label_set_long_mode(artist_lbl, LV_LABEL_LONG_MODE_DOTS);
                        lv_obj_set_width(artist_lbl, lv_pct(100));
                        lv_obj_set_style_max_height(artist_lbl, spacious_media ? 44 : 24, 0);
                        lv_obj_set_style_text_align(artist_lbl, LV_TEXT_ALIGN_LEFT, 0);
                        lv_obj_set_style_text_font(
                            artist_lbl,
                            spacious_media ? &lv_font_montserrat_16 : &lv_font_montserrat_14,
                            0);
                        lv_obj_set_style_text_color(artist_lbl, lv_color_hex(kColTextMuted), 0);
                        if (!w.sublabel.has_value() || w.sublabel->empty()) {
                            lv_obj_add_flag(artist_lbl, LV_OBJ_FLAG_HIDDEN);
                        }
                        rw.sub_label = artist_lbl;

                        auto* wctx = &widget_ctxs_[rendered_widget_count_];
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_PRESSED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_LONG_PRESSED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_RELEASED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_PRESS_LOST, wctx);
                        break;
                    }
                }

                apply_widget_enabled_locked(rw, w.enabled);
                ++rendered_widget_count_;
            }

            rendered_rev_ = actual_rev;
            lv_obj_add_flag(standby_panel_, LV_OBJ_FLAG_HIDDEN);
            lv_obj_remove_flag(grid_panel_, LV_OBJ_FLAG_HIDDEN);
            lv_obj_move_foreground(toast_pill_);
            ok = true;
        }
        xSemaphoreGive(scene_mutex_);
    }

    if (emit_render_done && render_done_queue_ != nullptr) {
        SceneRenderResult res{actual_rev, ok};
        (void)xQueueSend(render_done_queue_, &res, 0);
    }
}

void LvglSceneUi::apply_dirty_widgets_locked(uint64_t expected_rev) noexcept {
    if (expected_rev != rendered_rev_ || rendered_widget_count_ == 0u) {
        return;
    }

    if (xSemaphoreTake(scene_mutex_, pdMS_TO_TICKS(50)) != pdTRUE) {
        return;
    }

    const WireSceneDocument* doc = scene_rx_->active_scene();
    if (doc != nullptr && doc->revision == rendered_rev_) {
        for (size_t i = 0; i < rendered_widget_count_; ++i) {
            RenderedWidget& rw = rendered_widgets_[i];
            const WireWidget* w = doc->find_widget(rw.id.view());
            if (w == nullptr || rw.card == nullptr) continue;

            // Visibility & enabled state (applies to both card and slider control)
            if (w->visible) {
                lv_obj_remove_flag(rw.card, LV_OBJ_FLAG_HIDDEN);
            } else {
                lv_obj_add_flag(rw.card, LV_OBJ_FLAG_HIDDEN);
            }
            apply_widget_enabled_locked(rw, w->enabled);

            // Colors & active highlight border
            lv_obj_set_style_bg_color(rw.card, lv_color_hex(w->bg_rgb), 0);
            if (rw.kind == WireWidgetKind::Button || rw.kind == WireWidgetKind::MediaCard) {
                lv_obj_set_style_bg_color(
                    rw.card, lv_color_hex(brighten_rgb24(w->bg_rgb, 28)), LV_STATE_PRESSED);
                // Live img_hash16 swap: pins new asset & unpins previous asset cleanly!
                sync_widget_image_locked(rw, w->img_hash16);
            }
            const int32_t active_border_w = (rw.kind == WireWidgetKind::MediaCard) ? 3 : 2;
            lv_obj_set_style_border_width(rw.card, w->active ? active_border_w : 1, 0);
            lv_obj_set_style_border_color(
                rw.card,
                lv_color_hex(w->active ? kColBorderAccent : brighten_rgb24(w->bg_rgb, 24)),
                0);

            if (rw.primary_label != nullptr && rw.kind != WireWidgetKind::Clock) {
                char lbl_buf[kMaxLabelLen + 1]{};
                copy_cstr(lbl_buf, sizeof(lbl_buf), w->label.view());
                lv_label_set_text(rw.primary_label, lbl_buf);
                lv_obj_set_style_text_color(rw.primary_label, lv_color_hex(w->fg_rgb), 0);
            }

            if ((rw.kind == WireWidgetKind::Button || rw.kind == WireWidgetKind::MediaCard) &&
                rw.sub_label != nullptr) {
                if (w->sublabel.has_value() && !w->sublabel->empty()) {
                    char sub_buf[kMaxLabelLen + 1]{};
                    copy_cstr(sub_buf, sizeof(sub_buf), w->sublabel->view());
                    lv_label_set_text(rw.sub_label, sub_buf);
                    lv_obj_remove_flag(rw.sub_label, LV_OBJ_FLAG_HIDDEN);
                } else {
                    lv_obj_add_flag(rw.sub_label, LV_OBJ_FLAG_HIDDEN);
                }
            } else if (rw.kind == WireWidgetKind::Slider && rw.control != nullptr) {
                // Reconcile Hub authoritative value only when user is NOT actively dragging/pressed;
                // if holding, stash the incoming value so a press without drag still receives it.
                const bool user_holding =
                    rw.dragging || lv_obj_has_state(rw.control, LV_STATE_PRESSED);
                if (w->initial_value.has_value()) {
                    const int32_t target_val = *w->initial_value;
                    if (user_holding) {
                        rw.deferred_slider_val = target_val;
                    } else {
                        rw.deferred_slider_val.reset();
                        if (lv_slider_get_value(rw.control) != target_val) {
                            lv_slider_set_value(rw.control, target_val, LV_ANIM_OFF);
                        }
                        const int32_t pct = calc_percent(target_val, rw.min_val, rw.max_val);
                        if (rw.sub_label != nullptr && pct != rw.last_shown_pct) {
                            rw.last_shown_pct = pct;
                            lv_label_set_text_fmt(rw.sub_label, "%ld%%", static_cast<long>(pct));
                        }
                    }
                }
            } else if (rw.kind == WireWidgetKind::Gauge && rw.control != nullptr) {
                lv_obj_set_style_bg_color(rw.control, lv_color_hex(w->fg_rgb), LV_PART_INDICATOR);
                if (w->initial_value.has_value()) {
                    lv_bar_set_value(rw.control, *w->initial_value, LV_ANIM_OFF);
                }
                if (rw.sub_label != nullptr) {
                    if (w->sublabel.has_value() && !w->sublabel->empty()) {
                        char sub_buf[kMaxLabelLen + 1]{};
                        copy_cstr(sub_buf, sizeof(sub_buf), w->sublabel->view());
                        lv_label_set_text(rw.sub_label, sub_buf);
                    } else if (w->initial_value.has_value()) {
                        lv_label_set_text_fmt(
                            rw.sub_label, "%ld%%",
                            static_cast<long>(calc_percent(*w->initial_value, rw.min_val, rw.max_val)));
                    }
                }
            }
        }
    }

    xSemaphoreGive(scene_mutex_);
}

void LvglSceneUi::show_toast_locked(const char* text, uint32_t duration_ms) noexcept {
    if (toast_pill_ == nullptr || toast_label_ == nullptr) return;
    lv_label_set_text(toast_label_, text);
    lv_obj_remove_flag(toast_pill_, LV_OBJ_FLAG_HIDDEN);
    lv_obj_move_foreground(toast_pill_);

    uint32_t ms = duration_ms;
    if (ms < 250u) ms = 250u;
    if (ms > 10000u) ms = 10000u;

    if (toast_timer_ != nullptr) {
        lv_timer_delete(toast_timer_);
        toast_timer_ = nullptr;
    }
    toast_timer_ = lv_timer_create(&LvglSceneUi::toast_hide_timer_cb, ms, this);
    if (toast_timer_ != nullptr) {
        lv_timer_set_repeat_count(toast_timer_, 1);
    }
}

void LvglSceneUi::toast_hide_timer_cb(lv_timer_t* timer) {
    auto* self = static_cast<LvglSceneUi*>(lv_timer_get_user_data(timer));
    if (self == nullptr) return;
    if (self->toast_pill_ != nullptr) {
        lv_obj_add_flag(self->toast_pill_, LV_OBJ_FLAG_HIDDEN);
    }
    self->toast_timer_ = nullptr;
}

void LvglSceneUi::update_status_locked(const UiNotification& notif) noexcept {
    if (notif.text[0] != '\0') {
        (void)device_id_.assign(notif.text);
        if (chrome_devid_label_ != nullptr) {
            lv_label_set_text(chrome_devid_label_, notif.text);
        }
        if (standby_devid_label_ != nullptr) {
            lv_label_set_text_fmt(standby_devid_label_, "Device ID: %s", notif.text);
        }
    }

    if (notif.utc_epoch_secs > 0u) {
        synced_utc_secs_ = notif.utc_epoch_secs;
        synced_mono_ms_  = now_ms();
        has_utc_sync_    = true;
        update_clocks_locked();
    }

    if (status_pill_ != nullptr && status_label_ != nullptr) {
        if (notif.connected) {
            const char* xport_str =
                (notif.active_transport == ActiveTransportCode::Wifi) ? "Connected · Wi-Fi"
                                                                      : "Connected · USB";
            lv_label_set_text(status_label_, xport_str);
            lv_obj_set_style_text_color(status_label_, lv_color_hex(kColStatusOk), 0);
            lv_obj_set_style_border_color(status_pill_, lv_color_hex(kColStatusOk), 0);
            lv_obj_set_style_bg_color(status_pill_, lv_color_hex(0x0B2920u), 0);
        } else {
            const char* wait_str = "Offline · Standby";
            if (notif.usb_active && notif.wifi_connected) {
                wait_str = "Waiting for Hub · USB/Wi-Fi";
            } else if (notif.usb_active) {
                wait_str = "Waiting for Hub · USB";
            } else if (notif.wifi_connected) {
                wait_str = "Waiting for Hub · Wi-Fi";
            }
            lv_label_set_text(status_label_, wait_str);
            lv_obj_set_style_text_color(status_label_, lv_color_hex(kColStatusWait), 0);
            lv_obj_set_style_border_color(status_pill_, lv_color_hex(kColStatusWait), 0);
            lv_obj_set_style_bg_color(status_pill_, lv_color_hex(0x2B2110u), 0);
        }
    }
}

void LvglSceneUi::format_clock_hms(char* out, size_t out_len) const noexcept {
    if (!has_utc_sync_) {
        std::snprintf(out, out_len, "--:--:--");
        return;
    }
    const uint64_t elapsed_s = (now_ms() >= synced_mono_ms_)
                                   ? ((now_ms() - synced_mono_ms_) / 1000ull)
                                   : 0ull;
    const uint64_t total_s   = synced_utc_secs_ + elapsed_s;
    const unsigned hh        = static_cast<unsigned>((total_s / 3600ull) % 24ull);
    const unsigned mm        = static_cast<unsigned>((total_s / 60ull) % 60ull);
    const unsigned ss        = static_cast<unsigned>(total_s % 60ull);
    std::snprintf(out, out_len, "%02u:%02u:%02u", hh, mm, ss);
}

void LvglSceneUi::update_clocks_locked() noexcept {
    char hms[16]{};
    format_clock_hms(hms, sizeof(hms));

    if (chrome_clock_label_ != nullptr) {
        lv_label_set_text(chrome_clock_label_, hms);
    }
    for (size_t i = 0; i < rendered_widget_count_; ++i) {
        if (rendered_widgets_[i].kind == WireWidgetKind::Clock &&
            rendered_widgets_[i].sub_label != nullptr) {
            lv_label_set_text(rendered_widgets_[i].sub_label, hms);
        }
    }
}

void LvglSceneUi::drain_notifications_locked() noexcept {
    // 0. Flush any deferred asset unpins from previous busy ticks (bounded, non-blocking)
    flush_deferred_unpins_locked(pdMS_TO_TICKS(5));

    // 1. Drain bounded toast / status notifications
    if (notif_queue_ != nullptr) {
        UiNotification notif{};
        while (xQueueReceive(notif_queue_, &notif, 0) == pdTRUE) {
            switch (notif.kind) {
                case UiNotifKind::ShowToast:
                    show_toast_locked(notif.text, notif.duration_ms);
                    break;
                case UiNotifKind::UpdateStatus:
                    update_status_locked(notif);
                    break;
            }
        }
    }

    // 2. Claim coalescing scene-commit, dirty-widget & Hub SwitchTab flags (lossless under bursts)
    const uint64_t render_rev = pending_render_rev_.exchange(0u, std::memory_order_acq_rel);
    const uint64_t dirty_rev  = pending_dirty_rev_.exchange(0u, std::memory_order_acq_rel);
    const int8_t hub_tab      = pending_hub_tab_switch_.exchange(-1, std::memory_order_acq_rel);

    // 3. Process deferred tab switch (safe outside tab_button_cb & Core 0!)
    //    Local touch tap takes priority over Hub SwitchTab and emits InputKind::TabSelect;
    //    Hub-initiated SwitchTab switches UI cleanly without echoing TabSelect back.
    bool switched_tab    = false;
    bool emit_tab_select = false;
    FixedString<kMaxWidgetIdLen> switched_tab_id{};
    int8_t desired_tab = -1;
    if (pending_tab_switch_ >= 0) {
        desired_tab         = pending_tab_switch_;
        pending_tab_switch_ = -1;
        emit_tab_select     = true;
    } else if (hub_tab >= 0) {
        desired_tab     = hub_tab;
        emit_tab_select = false;
    }

    if (desired_tab >= 0) {
        const uint8_t target_tab = static_cast<uint8_t>(desired_tab);
        if (target_tab != active_tab_index_) {
            if (xSemaphoreTake(scene_mutex_, pdMS_TO_TICKS(50)) == pdTRUE) {
                const WireSceneDocument* doc = scene_rx_->active_scene();
                if (doc != nullptr && target_tab < doc->tabs.size()) {
                    switched_tab_id   = doc->tabs[target_tab].id;
                    active_tab_index_ = target_tab;
                    switched_tab      = true;
                }
                xSemaphoreGive(scene_mutex_);
            }
        }
    }

    if (render_rev > 0u) {
        render_committed_scene_locked(render_rev,
                                      /*emit_render_done=*/true,
                                      /*preserve_active_tab=*/switched_tab);
        if (switched_tab && emit_tab_select && !switched_tab_id.empty()) {
            enqueue_input(switched_tab_id.view(), InputKind::TabSelect);
        }
    } else if (switched_tab) {
        render_committed_scene_locked(rendered_rev_, /*emit_render_done=*/false);
        if (emit_tab_select && !switched_tab_id.empty()) {
            enqueue_input(switched_tab_id.view(), InputKind::TabSelect);
        }
    } else if (dirty_rev > 0u) {
        apply_dirty_widgets_locked(dirty_rev);
    }
}

void LvglSceneUi::drain_timer_cb(lv_timer_t* timer) {
    auto* self = static_cast<LvglSceneUi*>(lv_timer_get_user_data(timer));
    if (self != nullptr) {
        self->drain_notifications_locked();
    }
}

void LvglSceneUi::clock_timer_cb(lv_timer_t* timer) {
    auto* self = static_cast<LvglSceneUi*>(lv_timer_get_user_data(timer));
    if (self != nullptr) {
        self->update_clocks_locked();
    }
}

}  // namespace cyd::ui
