#include "ui/lvgl_scene.hpp"

#include <algorithm>
#include <cstdio>
#include <cstring>
#include <limits>

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_lvgl_port.h"
#include "esp_timer.h"

#include "board_profile.hpp"

namespace openplaten::ui {

namespace {

constexpr const char* kTag = "openplaten_ui";

// Polished dark hardware palette (1024x600 DeskOS deck)
constexpr uint32_t kColBgRoot          = 0x060B14u;
constexpr uint32_t kColBgChrome        = 0x0B1220u;
constexpr uint32_t kColBgCard          = 0x0F172Au;
constexpr uint32_t kColBorderSubtle    = 0x1E293Bu;
constexpr uint32_t kColCompositeBorder = 0x29416Bu;
constexpr uint32_t kColSubBtnBg        = 0x1E293Bu;
constexpr uint32_t kColBorderAccent    = 0x38BDF8u;
constexpr uint32_t kColTextPrimary     = 0xF8FAFCu;
constexpr uint32_t kColTextMuted       = 0x94A3B8u;
constexpr uint32_t kColStatusWait      = 0xF59E0Bu;
constexpr uint32_t kColStatusOk        = 0x10B981u;
constexpr uint32_t kColTabActive       = 0x1D4ED8u;
constexpr uint32_t kColTabInactive     = 0x1E293Bu;

const lv_font_t* font_for_size(uint8_t font_size) noexcept {
    switch (font_size) {
        case 14u: return &lv_font_montserrat_14;
        case 20u: return &lv_font_montserrat_20;
        case 24u: return &lv_font_montserrat_24;
        case 32u: return &lv_font_montserrat_32;
        case 16u:
        default:  return &lv_font_montserrat_16;
    }
}

lv_flex_align_t flex_align_main(uint8_t align_main) noexcept {
    switch (align_main) {
        case 1u: return LV_FLEX_ALIGN_CENTER;
        case 2u: return LV_FLEX_ALIGN_END;
        case 3u: return LV_FLEX_ALIGN_SPACE_BETWEEN;
        case 4u: return LV_FLEX_ALIGN_SPACE_EVENLY;
        case 5u: return LV_FLEX_ALIGN_SPACE_AROUND;
        case 0u:
        default: return LV_FLEX_ALIGN_START;
    }
}

lv_flex_align_t flex_align_cross(uint8_t align_cross) noexcept {
    switch (align_cross) {
        case 1u: return LV_FLEX_ALIGN_START;
        case 2u: return LV_FLEX_ALIGN_END;
        case 3u: return LV_FLEX_ALIGN_START;  // Stretch: START on parent + lv_pct(100) on unsized children
        case 0u:
        default: return LV_FLEX_ALIGN_CENTER; // Legacy default
    }
}

lv_text_align_t text_align_from_wire(uint8_t text_align) noexcept {
    switch (text_align) {
        case 1u: return LV_TEXT_ALIGN_CENTER;
        case 2u: return LV_TEXT_ALIGN_RIGHT;
        case 0u:
        default: return LV_TEXT_ALIGN_LEFT;
    }
}

int32_t resolve_radius(uint8_t radius_px, int32_t default_radius) noexcept {
    if (radius_px == kRadiusDefault) return default_radius;
    if (radius_px >= kMaxRadiusPx) return LV_RADIUS_CIRCLE;
    return static_cast<int32_t>(radius_px);
}

int32_t resolve_pad_x(const WireNode& n, int32_t default_pad) noexcept {
    if (n.pad_x_px != kPadAxisDefault) return static_cast<int32_t>(n.pad_x_px);
    return default_pad;
}

int32_t resolve_pad_y(const WireNode& n, int32_t default_pad) noexcept {
    if (n.pad_y_px != kPadAxisDefault) return static_cast<int32_t>(n.pad_y_px);
    return default_pad;
}

void safe_widget_range(int32_t min_in, int32_t max_in, int32_t& out_min, int32_t& out_max) noexcept {
    if (max_in > min_in) {
        out_min = min_in;
        out_max = max_in;
    } else if (min_in < std::numeric_limits<int32_t>::max()) {
        out_min = min_in;
        out_max = min_in + 1;
    } else {
        out_min = std::numeric_limits<int32_t>::max() - 1;
        out_max = std::numeric_limits<int32_t>::max();
    }
}

bool is_obj_or_ancestor_disabled(const lv_obj_t* obj, const lv_obj_t* stop_at) noexcept {
    for (const lv_obj_t* cur = obj; cur != nullptr && cur != stop_at; cur = lv_obj_get_parent(cur)) {
        if (lv_obj_has_state(cur, LV_STATE_DISABLED)) {
            return true;
        }
    }
    return false;
}

/// Replace common typographic UTF-8 punctuation missing from `lv_font_montserrat_*`
/// (smart apostrophes/quotes, en/em dashes, ellipses, middle dot, NBSP) with supported glyphs.
size_t sanitize_lvgl_utf8(const char* src, char* dst, size_t cap) noexcept {
    if (dst == nullptr || cap == 0u) return 0u;
    if (src == nullptr) {
        dst[0] = '\0';
        return 0u;
    }
    size_t out = 0u;
    const auto emit_byte = [&](char c) noexcept {
        if (out + 1u < cap) {
            dst[out++] = c;
        }
    };
    const auto emit_str = [&](const char* s) noexcept {
        while (*s != '\0' && out + 1u < cap) {
            dst[out++] = *s++;
        }
    };

    const auto* p = reinterpret_cast<const uint8_t*>(src);
    while (*p != 0u && out + 1u < cap) {
        const uint8_t b0 = p[0];
        if (b0 < 0x80u) {
            emit_byte(static_cast<char>(b0));
            ++p;
            continue;
        }
        // 2-byte UTF-8 sequences
        if ((b0 & 0xE0u) == 0xC0u && p[1] != 0u) {
            const uint8_t b1 = p[1];
            const uint32_t cp = (static_cast<uint32_t>(b0 & 0x1Fu) << 6u) |
                                static_cast<uint32_t>(b1 & 0x3Fu);
            if (cp == 0x00A0u) {
                emit_byte(' ');
            } else if (cp == 0x00B4u || cp == 0x02BCu || cp == 0x02B9u || cp == 0x02BBu) {
                emit_byte('\'');
            } else if (cp == 0x00ABu || cp == 0x00BBu) {
                emit_byte('"');
            } else if (cp == 0x00B7u) {
                // U+2022 bullet (supported in Montserrat): E2 80 A2
                emit_str("\xE2\x80\xA2");
            } else if (cp == 0x00D7u) {
                emit_byte('x');
            } else if (cp == 0x00F7u) {
                emit_byte('/');
            } else if (cp != 0x00ADu) {
                if (out + 2u < cap) {
                    dst[out++] = static_cast<char>(b0);
                    dst[out++] = static_cast<char>(b1);
                }
            }
            p += 2;
            continue;
        }
        // 3-byte UTF-8 sequences (General Punctuation U+2000..U+206F, arrows, etc.)
        if ((b0 & 0xF0u) == 0xE0u && p[1] != 0u && p[2] != 0u) {
            const uint8_t b1 = p[1];
            const uint8_t b2 = p[2];
            const uint32_t cp = (static_cast<uint32_t>(b0 & 0x0Fu) << 12u) |
                                (static_cast<uint32_t>(b1 & 0x3Fu) << 6u) |
                                static_cast<uint32_t>(b2 & 0x3Fu);
            if (cp == 0x2018u || cp == 0x2019u || cp == 0x201Au || cp == 0x201Bu ||
                cp == 0x2032u || cp == 0xFF07u) {
                emit_byte('\'');
            } else if (cp == 0x201Cu || cp == 0x201Du || cp == 0x201Eu || cp == 0x201Fu ||
                       cp == 0x2033u || cp == 0xFF02u) {
                emit_byte('"');
            } else if ((cp >= 0x2010u && cp <= 0x2015u) || cp == 0x2212u) {
                emit_byte('-');
            } else if (cp == 0x2026u) {
                emit_str("...");
            } else if (cp == 0x2219u || cp == 0x30FBu) {
                emit_str("\xE2\x80\xA2");
            } else if ((cp >= 0x2000u && cp <= 0x200Au) || cp == 0x202Fu || cp == 0x205Fu ||
                       cp == 0x3000u) {
                emit_byte(' ');
            } else if ((cp >= 0x200Bu && cp <= 0x200Fu) || cp == 0xFEFFu) {
                // Drop zero-width invisibles
            } else if (cp == 0x2192u) {
                emit_str("->");
            } else if (cp == 0x2190u) {
                emit_str("<-");
            } else {
                if (out + 3u < cap) {
                    dst[out++] = static_cast<char>(b0);
                    dst[out++] = static_cast<char>(b1);
                    dst[out++] = static_cast<char>(b2);
                }
            }
            p += 3;
            continue;
        }
        emit_byte(static_cast<char>(b0));
        ++p;
    }
    dst[out] = '\0';
    return out;
}

void set_label_text_if_changed(lv_obj_t* lbl, const char* txt) noexcept {
    if (lbl == nullptr || txt == nullptr) return;
    char clean[256]{};
    sanitize_lvgl_utf8(txt, clean, sizeof(clean));
    const char* cur = lv_label_get_text(lbl);
    if (cur == nullptr || std::strcmp(cur, clean) != 0) {
        lv_label_set_text(lbl, clean);
    }
}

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

uint32_t scale_rgb24(uint32_t rgb, uint32_t num, uint32_t den) noexcept {
    if (den == 0u) return rgb;
    const uint32_t r = (((rgb >> 16u) & 0xFFu) * num) / den;
    const uint32_t g = (((rgb >> 8u) & 0xFFu) * num) / den;
    const uint32_t b = ((rgb & 0xFFu) * num) / den;
    return (r << 16u) | (g << 8u) | b;
}

void copy_cstr(char* dst, size_t dst_cap, std::string_view src) noexcept {
    if (dst_cap == 0u) return;
    const size_t n = src.size() < (dst_cap - 1u) ? src.size() : (dst_cap - 1u);
    if (n > 0u) {
        std::memcpy(dst, src.data(), n);
    }
    dst[n] = '\0';
}

void set_sanitized_label(lv_obj_t* lbl, std::string_view sv) noexcept {
    if (lbl == nullptr) return;
    char raw[128]{};
    char clean[256]{};
    copy_cstr(raw, sizeof(raw), sv);
    sanitize_lvgl_utf8(raw, clean, sizeof(clean));
    lv_label_set_text(lbl, clean);
}

void apply_card_border(lv_obj_t* card, const WireWidget& w) noexcept {
    const int32_t active_w = (w.kind == WireWidgetKind::MediaCard) ? 3 : 2;
    const int32_t idle_w   = (w.border_px != kBorderDefault)
                                 ? static_cast<int32_t>(w.border_px)
                                 : 1;
    const uint32_t default_idle_col =
        (w.kind == WireWidgetKind::Composite) ? kColCompositeBorder
                                              : brighten_rgb24(w.bg_rgb, 24);
    const uint32_t idle_col =
        (w.border_rgb != kBorderRgbDefault) ? w.border_rgb : default_idle_col;
    const int32_t eff_w    = w.active ? (idle_w > active_w ? idle_w : active_w) : idle_w;
    const uint32_t eff_col = w.active ? kColBorderAccent : idle_col;
    lv_obj_set_style_border_width(card, eff_w, 0);
    lv_obj_set_style_border_color(card, lv_color_hex(eff_col), 0);
}

void apply_subbtn_border(lv_obj_t* btn, const WireNode& n, uint32_t bg) noexcept {
    const int32_t idle_w = (n.border_px != kBorderDefault)
                               ? static_cast<int32_t>(n.border_px)
                               : 1;
    const uint32_t idle_col =
        (n.border_rgb != kBorderRgbDefault) ? n.border_rgb : brighten_rgb24(bg, 24);
    const int32_t eff_w    = n.active ? (idle_w > 2 ? idle_w : 2) : idle_w;
    const uint32_t eff_col = n.active ? kColBorderAccent : idle_col;
    lv_obj_set_style_border_width(btn, eff_w, 0);
    lv_obj_set_style_border_color(btn, lv_color_hex(eff_col), 0);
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
    dismiss_overlay_locked(nullptr);
    unpin_all_rendered_assets_locked();
    for (int attempt = 0; attempt < 5 && deferred_unpin_count_ > 0u; ++attempt) {
        flush_deferred_unpins_locked(pdMS_TO_TICKS(50));
    }
    if (grid_panel_ != nullptr) {
        lv_obj_clean(grid_panel_);
    }
    rendered_widget_count_  = 0;
    rendered_subnode_count_ = 0;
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

    notif_queue_          = xQueueCreate(16, sizeof(UiNotification));
    input_queue_          = xQueueCreate(32, sizeof(UiInputItem));
    overlay_select_queue_ = xQueueCreate(8, sizeof(OverlaySelect));
    render_done_queue_    = xQueueCreate(8, sizeof(SceneRenderResult));
    notify_mutex_         = xSemaphoreCreateMutexStatic(&notify_mutex_buf_);
    if (notif_queue_ == nullptr || input_queue_ == nullptr ||
        overlay_select_queue_ == nullptr || render_done_queue_ == nullptr ||
        notify_mutex_ == nullptr) {
        ESP_LOGE(kTag, "Failed to create UI FreeRTOS queues/mutex");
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

void LvglSceneUi::notify_show_overlay(const OverlayShow& overlay) noexcept {
    if (notify_mutex_ == nullptr ||
        overlay.overlay_id.empty() ||
        overlay.title.empty() ||
        overlay.item_count == 0u ||
        overlay.item_count > kMaxOverlayItems) {
        return;
    }
    if (xSemaphoreTake(notify_mutex_, pdMS_TO_TICKS(10)) == pdTRUE) {
        pending_overlay_                = overlay;
        pending_overlay_show_           = true;
        pending_overlay_dismiss_        = false;
        pending_overlay_dismiss_has_id_ = false;
        pending_overlay_dismiss_id_.len = 0;
        xSemaphoreGive(notify_mutex_);
    }
}

void LvglSceneUi::notify_dismiss_overlay(std::optional<std::string_view> overlay_id) noexcept {
    if (notify_mutex_ == nullptr) return;
    if (xSemaphoreTake(notify_mutex_, pdMS_TO_TICKS(10)) == pdTRUE) {
        if (pending_overlay_show_) {
            if (!overlay_id.has_value() || overlay_id->empty() ||
                *overlay_id == pending_overlay_.overlay_id.view()) {
                pending_overlay_show_ = false;
            }
        }
        pending_overlay_dismiss_        = true;
        pending_overlay_dismiss_has_id_ = overlay_id.has_value() && !overlay_id->empty();
        if (pending_overlay_dismiss_has_id_) {
            (void)pending_overlay_dismiss_id_.assign(*overlay_id);
        } else {
            pending_overlay_dismiss_id_.len = 0;
        }
        xSemaphoreGive(notify_mutex_);
    }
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

void LvglSceneUi::notify_clock_text(std::string_view text) noexcept {
    if (notify_mutex_ == nullptr || text.empty()) return;
    if (xSemaphoreTake(notify_mutex_, pdMS_TO_TICKS(5)) == pdTRUE) {
        copy_cstr(pending_clock_, sizeof(pending_clock_), text);
        pending_clock_dirty_ = true;
        xSemaphoreGive(notify_mutex_);
    }
}

void LvglSceneUi::notify_power_state(bool usb_bus_active,
                                     bool has_soc,
                                     uint8_t soc_pct,
                                     bool charging) noexcept {
    const uint8_t clamped_soc = (soc_pct > 100u) ? 100u : soc_pct;
    const uint32_t packed =
        (uint32_t{1} << 31u) |
        (usb_bus_active ? uint32_t{1} : uint32_t{0}) |
        (has_soc ? (uint32_t{1} << 1u) : uint32_t{0}) |
        (charging ? (uint32_t{1} << 2u) : uint32_t{0}) |
        (static_cast<uint32_t>(clamped_soc) << 8u);
    pending_power_state_.store(packed, std::memory_order_release);
}

void LvglSceneUi::notify_brightness_pct(uint8_t pct) noexcept {
    const uint8_t clamped = (pct < 10u) ? 10u : (pct > 100u ? 100u : pct);
    target_backlight_pct_.store(clamped, std::memory_order_release);
    pending_brightness_pct_.store(clamped, std::memory_order_release);
}

void LvglSceneUi::notify_idle_dim_pct(uint8_t pct) noexcept {
    const uint8_t clamped = (pct < 1u) ? 1u : (pct > 100u ? 100u : pct);
    idle_dim_pct_.store(clamped, std::memory_order_release);
}

bool LvglSceneUi::poll_input_event(UiInputItem& out) noexcept {
    if (input_queue_ == nullptr) return false;
    return xQueueReceive(input_queue_, &out, 0) == pdTRUE;
}

bool LvglSceneUi::poll_overlay_select(OverlaySelect& out) noexcept {
    if (overlay_select_queue_ == nullptr) return false;
    return xQueueReceive(overlay_select_queue_, &out, 0) == pdTRUE;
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

    // --- Top Chrome Bar (1024x48, explicit non-nested anchor regions so right cluster never clips) ---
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
    lv_obj_set_style_pad_all(chrome_bar_, 0, 0);

    lv_obj_t* brand = lv_label_create(chrome_bar_);
    lv_label_set_text(brand, "Platen");
    lv_obj_set_style_text_font(brand, &lv_font_montserrat_20, 0);
    lv_obj_set_style_text_color(brand, lv_color_hex(kColTextPrimary), 0);
    lv_obj_align(brand, LV_ALIGN_LEFT_MID, 14, 0);

    tab_strip_ = lv_obj_create(chrome_bar_);
    lv_obj_remove_flag(tab_strip_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(tab_strip_, b::kLcdHRes - 580, 34);
    lv_obj_align(tab_strip_, LV_ALIGN_LEFT_MID, 132, 0);
    lv_obj_set_style_bg_opa(tab_strip_, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(tab_strip_, 0, 0);
    lv_obj_set_style_pad_all(tab_strip_, 0, 0);
    lv_obj_set_style_pad_column(tab_strip_, 8, 0);
    lv_obj_set_flex_flow(tab_strip_, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(
        tab_strip_, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    // Right cluster: explicit fixed width anchored flush-right so LVGL never collapses it
    lv_obj_t* chrome_right = lv_obj_create(chrome_bar_);
    lv_obj_remove_flag(chrome_right, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(chrome_right, 520, 38);
    lv_obj_align(chrome_right, LV_ALIGN_RIGHT_MID, -14, 0);
    lv_obj_set_style_bg_opa(chrome_right, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(chrome_right, 0, 0);
    lv_obj_set_style_pad_all(chrome_right, 0, 0);
    lv_obj_set_style_pad_column(chrome_right, 10, 0);
    lv_obj_set_flex_flow(chrome_right, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(
        chrome_right, LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    chrome_clock_lbl_ = lv_label_create(chrome_right);
    lv_label_set_text(chrome_clock_lbl_, "--:--");
    lv_obj_set_style_text_font(chrome_clock_lbl_, &lv_font_montserrat_20, 0);
    lv_obj_set_style_text_color(chrome_clock_lbl_, lv_color_hex(kColTextPrimary), 0);

    // Software brightness / night-dim cycle button (100% -> 75% -> 50% -> 25%)
    chrome_dim_pill_ = lv_obj_create(chrome_right);
    lv_obj_remove_flag(chrome_dim_pill_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(chrome_dim_pill_, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_size(chrome_dim_pill_, LV_SIZE_CONTENT, 28);
    lv_obj_set_style_bg_color(chrome_dim_pill_, lv_color_hex(0x162032u), 0);
    lv_obj_set_style_bg_opa(chrome_dim_pill_, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(chrome_dim_pill_, 1, 0);
    lv_obj_set_style_border_color(chrome_dim_pill_, lv_color_hex(0x475569u), 0);
    lv_obj_set_style_radius(chrome_dim_pill_, 8, 0);
    lv_obj_set_style_pad_hor(chrome_dim_pill_, 10, 0);
    lv_obj_set_style_pad_ver(chrome_dim_pill_, 0, 0);
    lv_obj_set_flex_flow(chrome_dim_pill_, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(
        chrome_dim_pill_, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_add_event_cb(chrome_dim_pill_, &LvglSceneUi::dim_pill_cb, LV_EVENT_CLICKED, this);

    chrome_dim_lbl_ = lv_label_create(chrome_dim_pill_);
    lv_label_set_text(chrome_dim_lbl_, "100%");
    lv_obj_set_style_text_font(chrome_dim_lbl_, &lv_font_montserrat_14, 0);
    lv_obj_set_style_text_color(chrome_dim_lbl_, lv_color_hex(kColTextPrimary), 0);

    chrome_power_pill_ = lv_obj_create(chrome_right);
    lv_obj_remove_flag(chrome_power_pill_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(chrome_power_pill_, LV_SIZE_CONTENT, 28);
    lv_obj_set_style_bg_color(chrome_power_pill_, lv_color_hex(0x0E2338u), 0);
    lv_obj_set_style_bg_opa(chrome_power_pill_, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(chrome_power_pill_, 1, 0);
    lv_obj_set_style_border_color(chrome_power_pill_, lv_color_hex(kColBorderAccent), 0);
    lv_obj_set_style_radius(chrome_power_pill_, 8, 0);
    lv_obj_set_style_pad_hor(chrome_power_pill_, 10, 0);
    lv_obj_set_style_pad_ver(chrome_power_pill_, 0, 0);
    lv_obj_set_flex_flow(chrome_power_pill_, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(
        chrome_power_pill_, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    chrome_power_lbl_ = lv_label_create(chrome_power_pill_);
    lv_label_set_text(chrome_power_lbl_, "PWR USB");
    lv_obj_set_style_text_font(chrome_power_lbl_, &lv_font_montserrat_14, 0);
    lv_obj_set_style_text_color(chrome_power_lbl_, lv_color_hex(kColBorderAccent), 0);

    status_pill_ = lv_obj_create(chrome_right);
    lv_obj_remove_flag(status_pill_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(status_pill_, LV_SIZE_CONTENT, 28);
    lv_obj_set_style_bg_color(status_pill_, lv_color_hex(0x2B2110u), 0);
    lv_obj_set_style_bg_opa(status_pill_, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(status_pill_, 1, 0);
    lv_obj_set_style_border_color(status_pill_, lv_color_hex(kColStatusWait), 0);
    lv_obj_set_style_radius(status_pill_, 14, 0);
    lv_obj_set_style_pad_hor(status_pill_, 12, 0);
    lv_obj_set_style_pad_ver(status_pill_, 0, 0);
    lv_obj_set_flex_flow(status_pill_, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(
        status_pill_, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    status_label_ = lv_label_create(status_pill_);
    lv_label_set_text(status_label_, "Waiting - USB");
    lv_obj_set_style_text_font(status_label_, &lv_font_montserrat_14, 0);
    lv_obj_set_style_text_color(status_label_, lv_color_hex(kColStatusWait), 0);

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

    // --- Full-Screen Non-Clickable Software Dim Scrim (on LVGL top layer) ---
    if (disp_ != nullptr) {
        dim_scrim_ = lv_obj_create(lv_display_get_layer_top(disp_));
        lv_obj_remove_flag(dim_scrim_, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_remove_flag(dim_scrim_, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_set_pos(dim_scrim_, 0, 0);
        lv_obj_set_size(dim_scrim_, b::kLcdHRes, b::kLcdVRes);
        lv_obj_set_style_bg_color(dim_scrim_, lv_color_hex(0x000000u), 0);
        lv_obj_set_style_bg_opa(dim_scrim_, LV_OPA_TRANSP, 0);
        lv_obj_set_style_border_width(dim_scrim_, 0, 0);
        lv_obj_set_style_radius(dim_scrim_, 0, 0);
        lv_obj_set_style_pad_all(dim_scrim_, 0, 0);
        lv_obj_add_flag(dim_scrim_, LV_OBJ_FLAG_HIDDEN);
    }
    lv_obj_set_style_text_font(toast_label_, &lv_font_montserrat_16, 0);
    lv_obj_set_style_text_color(toast_label_, lv_color_hex(kColTextPrimary), 0);
    lv_obj_center(toast_label_);
}

void LvglSceneUi::build_standby_locked() noexcept {
    namespace b = board::active;

    dismiss_overlay_locked(nullptr);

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
    lv_label_set_text(title, "Platen");
    lv_obj_set_style_text_font(title, &lv_font_montserrat_32, 0);
    lv_obj_set_style_text_color(title, lv_color_hex(kColTextPrimary), 0);

    lv_obj_t* sub = lv_label_create(card);
    lv_label_set_text_fmt(sub, "%ux%u \xE2\x80\xA2 USB Ready",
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
    } else if (code == LV_EVENT_SHORT_CLICKED) {
        if (is_disabled || !rw.active_press) return;
        self->record_touch_now();
        self->enqueue_input(rw.id.view(), InputKind::ShortClick);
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

void LvglSceneUi::subnode_button_cb(lv_event_t* e) {
    auto* ctx = static_cast<SubNodeEventCtx*>(lv_event_get_user_data(e));
    if (ctx == nullptr || ctx->self == nullptr) return;
    LvglSceneUi* self = ctx->self;
    if (ctx->subnode_index >= self->rendered_subnode_count_) return;

    RenderedSubNode& sn        = self->rendered_subnodes_[ctx->subnode_index];
    if (sn.id.empty()) return;
    const lv_event_code_t code = lv_event_get_code(e);
    lv_obj_t* btn_obj          = lv_event_get_current_target_obj(e);
    const bool is_disabled     = is_obj_or_ancestor_disabled(btn_obj, self->grid_panel_);

    if (code == LV_EVENT_PRESSED) {
        if (is_disabled) return;
        self->record_touch_now();
        sn.active_press = true;
        self->enqueue_input(sn.id.view(), InputKind::Press);
    } else if (code == LV_EVENT_LONG_PRESSED) {
        if (is_disabled || !sn.active_press) return;
        self->record_touch_now();
        self->enqueue_input(sn.id.view(), InputKind::LongPress);
    } else if (code == LV_EVENT_SHORT_CLICKED) {
        if (is_disabled || !sn.active_press) return;
        self->record_touch_now();
        self->enqueue_input(sn.id.view(), InputKind::ShortClick);
    } else if (code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST) {
        self->record_touch_now();
        if (sn.active_press) {
            sn.active_press = false;
            self->enqueue_input(sn.id.view(), InputKind::Release);
        }
    }
}

void LvglSceneUi::subnode_slider_cb(lv_event_t* e) {
    auto* ctx = static_cast<SubNodeEventCtx*>(lv_event_get_user_data(e));
    if (ctx == nullptr || ctx->self == nullptr) return;
    LvglSceneUi* self = ctx->self;
    if (ctx->subnode_index >= self->rendered_subnode_count_) return;

    RenderedSubNode& sn = self->rendered_subnodes_[ctx->subnode_index];
    if (sn.obj == nullptr || sn.id.empty()) return;

    const lv_event_code_t code = lv_event_get_code(e);
    const bool is_disabled     = is_obj_or_ancestor_disabled(sn.obj, self->grid_panel_);
    const int32_t val          = lv_slider_get_value(sn.obj);

    if (code == LV_EVENT_PRESSED) {
        if (is_disabled) return;
        self->record_touch_now();
        sn.dragging          = true;
        sn.user_moved_slider = false;
        sn.deferred_slider_val.reset();
    } else if (code == LV_EVENT_VALUE_CHANGED) {
        if (is_disabled) return;
        self->record_touch_now();
        sn.user_moved_slider = true;
        sn.deferred_slider_val.reset();
        const uint64_t t = now_ms();
        if (t >= sn.last_emit_ms && (t - sn.last_emit_ms) >= kSliderThrottleMs) {
            sn.last_emit_ms = t;
            self->enqueue_input(sn.id.view(), InputKind::SliderMove, true, val);
        }
    } else if (code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST) {
        self->record_touch_now();
        if (sn.dragging) {
            const bool moved     = sn.user_moved_slider;
            sn.dragging          = false;
            sn.user_moved_slider = false;
            sn.last_emit_ms      = now_ms();
            if (!moved && sn.deferred_slider_val.has_value()) {
                const int32_t target_val = *sn.deferred_slider_val;
                sn.deferred_slider_val.reset();
                if (lv_slider_get_value(sn.obj) != target_val) {
                    lv_slider_set_value(sn.obj, target_val, LV_ANIM_OFF);
                }
            } else {
                sn.deferred_slider_val.reset();
                self->enqueue_input(sn.id.view(), InputKind::SliderEnd, true, val);
            }
        } else if (sn.deferred_slider_val.has_value()) {
            const int32_t target_val = *sn.deferred_slider_val;
            sn.deferred_slider_val.reset();
            if (lv_slider_get_value(sn.obj) != target_val) {
                lv_slider_set_value(sn.obj, target_val, LV_ANIM_OFF);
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
    for (size_t i = 0; i < rendered_subnode_count_; ++i) {
        RenderedSubNode& sn = rendered_subnodes_[i];
        if (sn.active_press) {
            sn.active_press = false;
            enqueue_input(sn.id.view(), InputKind::Release);
        }
        if (sn.dragging) {
            sn.dragging          = false;
            sn.user_moved_slider = false;
            sn.deferred_slider_val.reset();
            const int32_t val = (sn.obj != nullptr) ? lv_slider_get_value(sn.obj) : sn.min_val;
            enqueue_input(sn.id.view(), InputKind::SliderEnd, true, val);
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

void LvglSceneUi::unpin_image_binding_locked(lv_obj_t* image_obj,
                                             lv_image_dsc_t& image_dsc,
                                             uint8_t& pinned_slot,
                                             std::array<uint8_t, 16>& pinned_hash16,
                                             bool& has_pinned_asset) noexcept {
    // Always detach the LVGL image source & drop cached descriptor BEFORE unpinning PSRAM bytes!
    if (image_obj != nullptr) {
        lv_image_set_src(image_obj, nullptr);
        lv_image_cache_drop(&image_dsc);
        lv_obj_add_flag(image_obj, LV_OBJ_FLAG_HIDDEN);
    } else if (has_pinned_asset) {
        lv_image_cache_drop(&image_dsc);
    }
    image_dsc = lv_image_dsc_t{};

    if (has_pinned_asset &&
        pinned_slot != kInvalidAssetSlot &&
        asset_cache_ != nullptr &&
        asset_mutex_ != nullptr) {
        // Bounded wait prevents ever stalling Core 1; if busy, defer unpin to next 16ms tick.
        if (xSemaphoreTake(asset_mutex_, pdMS_TO_TICKS(20)) == pdTRUE) {
            for (size_t i = 0; i < deferred_unpin_count_; ++i) {
                (void)asset_cache_->unpin(deferred_unpins_[i]);
            }
            deferred_unpin_count_ = 0u;
            (void)asset_cache_->unpin(pinned_slot);
            xSemaphoreGive(asset_mutex_);
        } else if (deferred_unpin_count_ < deferred_unpins_.size()) {
            deferred_unpins_[deferred_unpin_count_++] = pinned_slot;
        }
    }
    pinned_slot      = kInvalidAssetSlot;
    has_pinned_asset = false;
    pinned_hash16.fill(0u);
}

void LvglSceneUi::sync_image_binding_locked(
    lv_obj_t* image_obj,
    lv_image_dsc_t& image_dsc,
    uint8_t& pinned_slot,
    std::array<uint8_t, 16>& pinned_hash16,
    bool& has_pinned_asset,
    const std::optional<std::array<uint8_t, 16>>& target_hash,
    uint16_t box_w,
    uint16_t box_h,
    uint8_t image_fit,
    uint8_t radius_px,
    bool visible) noexcept {
    if (image_obj == nullptr || asset_cache_ == nullptr || asset_mutex_ == nullptr) {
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
        unpin_image_binding_locked(image_obj, image_dsc, pinned_slot, pinned_hash16, has_pinned_asset);
        return;
    }

    // Already pinned and bound to this exact hash16: idempotent (never double-pin!).
    if (has_pinned_asset &&
        std::memcmp(pinned_hash16.data(), target_hash->data(), 16u) == 0) {
        if (visible) {
            lv_obj_remove_flag(image_obj, LV_OBJ_FLAG_HIDDEN);
        } else {
            lv_obj_add_flag(image_obj, LV_OBJ_FLAG_HIDDEN);
        }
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
    unpin_image_binding_locked(image_obj, image_dsc, pinned_slot, pinned_hash16, has_pinned_asset);

    image_dsc                   = lv_image_dsc_t{};
    image_dsc.header.magic      = LV_IMAGE_HEADER_MAGIC;  // 0x19
    image_dsc.header.cf         = hdr.cf;                 // 0x12 RGB565 or 0x14 RGB565A8
    image_dsc.header.flags      = hdr.flags;
    image_dsc.header.w          = hdr.width;
    image_dsc.header.h          = hdr.height;
    image_dsc.header.stride     = hdr.stride;
    image_dsc.header.reserved_2 = 0u;
    image_dsc.data_size         = hdr.data_size;
    image_dsc.data              = pixel_data;

    pinned_slot      = *new_slot;
    pinned_hash16    = *target_hash;
    has_pinned_asset = true;

    // Apply explicit radius_px when provided; otherwise never clip corners on transparent
    // RGB565A8 stroke icons, and preserve rounded corners on opaque RGB565 album art & photos.
    if (radius_px != kRadiusDefault) {
        const int32_t r = resolve_radius(radius_px, 8);
        lv_obj_set_style_radius(image_obj, r, 0);
        lv_obj_set_style_clip_corner(image_obj, (r > 0 || image_fit == 3u), 0);
    } else if (hdr.cf == kLvglCfRgb565A8) {
        lv_obj_set_style_radius(image_obj, 0, 0);
        lv_obj_set_style_clip_corner(image_obj, (image_fit == 3u), 0);
    } else {
        lv_obj_set_style_radius(image_obj, 8, 0);
        lv_obj_set_style_clip_corner(image_obj, true, 0);
    }

    // Unhide BEFORE inner_align & lv_image_set_src so LVGL's update_align() -> lv_obj_update_layout()
    // sees true non-zero flex dimensions for grow>0 images!
    lv_obj_remove_flag(image_obj, LV_OBJ_FLAG_HIDDEN);

    uint16_t eff_w = box_w;
    uint16_t eff_h = box_h;
    if (eff_w == 0u || eff_h == 0u) {
        const int32_t obj_w = lv_obj_get_width(image_obj);
        const int32_t obj_h = lv_obj_get_height(image_obj);
        if (eff_w == 0u && obj_w > 0) eff_w = static_cast<uint16_t>(obj_w);
        if (eff_h == 0u && obj_h > 0) eff_h = static_cast<uint16_t>(obj_h);
    }
    const bool has_box = (eff_w > 0u || eff_h > 0u);
    const bool smaller_than_box =
        !has_box ||
        ((eff_w == 0u || hdr.width <= eff_w) &&
         (eff_h == 0u || hdr.height <= eff_h));

    if (image_fit == 1u) {
        // 1 (Center): crisp 1:1 unscaled
        lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_CENTER);
        lv_image_set_scale(image_obj, LV_SCALE_NONE);
    } else if (image_fit == 2u) {
        // 2 (Contain): aspect-preserved scale up or down to fit box
        lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_CONTAIN);
    } else if (image_fit == 3u) {
        // 3 (Cover): keep small transparent RGB565A8 placeholder icons crisp at 1:1;
        // fill opaque RGB565 album art & oversized images full-bleed with COVER + clip.
        if (hdr.cf == kLvglCfRgb565A8 && smaller_than_box) {
            lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_CENTER);
            lv_image_set_scale(image_obj, LV_SCALE_NONE);
        } else {
            lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_COVER);
            lv_obj_set_style_clip_corner(image_obj, true, 0);
        }
    } else {
        // 0 (Auto): keep transparent RGB565A8 icons crisp at 1:1 when smaller than box
        // (or unsized); scale opaque RGB565 album art/photos & oversized images with CONTAIN.
        if (hdr.cf == kLvglCfRgb565A8 && smaller_than_box) {
            lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_CENTER);
            lv_image_set_scale(image_obj, LV_SCALE_NONE);
        } else if (has_box) {
            lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_CONTAIN);
        } else {
            lv_image_set_inner_align(image_obj, LV_IMAGE_ALIGN_CENTER);
            lv_image_set_scale(image_obj, LV_SCALE_NONE);
        }
    }

    lv_image_set_src(image_obj, &image_dsc);
    if (!visible) {
        lv_obj_add_flag(image_obj, LV_OBJ_FLAG_HIDDEN);
    }
}

void LvglSceneUi::unpin_widget_asset_locked(RenderedWidget& rw) noexcept {
    unpin_image_binding_locked(
        rw.image_obj, rw.image_dsc, rw.pinned_slot, rw.pinned_hash16, rw.has_pinned_asset);
}

void LvglSceneUi::unpin_subnode_asset_locked(RenderedSubNode& sn) noexcept {
    unpin_image_binding_locked(
        sn.image_obj, sn.image_dsc, sn.pinned_slot, sn.pinned_hash16, sn.has_pinned_asset);
}

void LvglSceneUi::unpin_all_rendered_assets_locked() noexcept {
    for (size_t i = 0; i < rendered_widget_count_; ++i) {
        unpin_widget_asset_locked(rendered_widgets_[i]);
    }
    for (size_t i = 0; i < rendered_subnode_count_; ++i) {
        unpin_subnode_asset_locked(rendered_subnodes_[i]);
    }
    flush_deferred_unpins_locked(pdMS_TO_TICKS(20));
}

void LvglSceneUi::sync_widget_image_locked(
    RenderedWidget& rw,
    const std::optional<std::array<uint8_t, 16>>& target_hash) noexcept {
    sync_image_binding_locked(rw.image_obj, rw.image_dsc, rw.pinned_slot, rw.pinned_hash16,
                              rw.has_pinned_asset, target_hash, rw.box_w, rw.box_h);
}

void LvglSceneUi::sync_subnode_image_locked(
    RenderedSubNode& sn,
    const std::optional<std::array<uint8_t, 16>>& target_hash,
    bool visible) noexcept {
    sync_image_binding_locked(sn.image_obj, sn.image_dsc, sn.pinned_slot, sn.pinned_hash16,
                              sn.has_pinned_asset, target_hash, sn.box_w, sn.box_h,
                              sn.image_fit, sn.radius_px, visible);
}

void LvglSceneUi::apply_subnode_enabled_locked(RenderedSubNode& sn, bool enabled) noexcept {
    if (sn.obj == nullptr) return;
    if (sn.kind == WireNodeKind::Button) {
        if (enabled) {
            lv_obj_remove_state(sn.obj, LV_STATE_DISABLED);
            lv_obj_add_flag(sn.obj, LV_OBJ_FLAG_CLICKABLE);
        } else {
            lv_obj_add_state(sn.obj, LV_STATE_DISABLED);
            lv_obj_remove_flag(sn.obj, LV_OBJ_FLAG_CLICKABLE);
            if (sn.active_press) {
                sn.active_press = false;
                enqueue_input(sn.id.view(), InputKind::Release);
            }
        }
    } else if (sn.kind == WireNodeKind::Slider) {
        if (enabled) {
            lv_obj_remove_state(sn.obj, LV_STATE_DISABLED);
            lv_obj_add_flag(sn.obj, LV_OBJ_FLAG_CLICKABLE);
        } else {
            lv_obj_add_state(sn.obj, LV_STATE_DISABLED);
            lv_obj_remove_flag(sn.obj, LV_OBJ_FLAG_CLICKABLE);
            if (sn.dragging) {
                sn.dragging          = false;
                sn.user_moved_slider = false;
                sn.deferred_slider_val.reset();
                enqueue_input(sn.id.view(), InputKind::SliderEnd, true, lv_slider_get_value(sn.obj));
            }
        }
    } else {
        if (enabled) {
            lv_obj_remove_state(sn.obj, LV_STATE_DISABLED);
        } else {
            lv_obj_add_state(sn.obj, LV_STATE_DISABLED);
        }
    }
}

void LvglSceneUi::build_composite_widget_locked(const WireTab& tab,
                                                const WireWidget& w,
                                                uint8_t widget_index,
                                                lv_obj_t* card) noexcept {
    apply_card_border(card, w);
    lv_obj_set_style_clip_corner(card, true, 0);
    lv_obj_set_style_pad_all(card, 0, 0);
    lv_obj_set_flex_flow(card, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_flex_align(card, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    if (w.node_count == 0u || w.node_count > kMaxNodesPerComposite) {
        return;
    }
    const size_t pool_end = static_cast<size_t>(w.node_offset) + static_cast<size_t>(w.node_count);
    if (pool_end > static_cast<size_t>(tab.composite_node_count) ||
        pool_end > kMaxCompositeNodesPerTab) {
        return;
    }

    // Pre-scan which containers have direct children with grow>0 so containers inside a
    // parent with align_cross=START/END keep cross-axis lv_pct(100) when their main axis
    // needs a definite size for growing children.
    bool container_has_growing_child[kMaxNodesPerComposite]{};
    for (size_t local_idx = 1u; local_idx < static_cast<size_t>(w.node_count); ++local_idx) {
        const WireNode& cn = tab.composite_nodes[static_cast<size_t>(w.node_offset) + local_idx];
        if (cn.grow > 0u && cn.parent_idx >= 0 &&
            static_cast<size_t>(cn.parent_idx) < local_idx) {
            container_has_growing_child[static_cast<size_t>(cn.parent_idx)] = true;
        }
    }

    lv_obj_t* node_objs[kMaxNodesPerComposite]{};
    bool node_has_w[kMaxNodesPerComposite]{};
    bool node_has_h[kMaxNodesPerComposite]{};
    bool node_eff_enabled[kMaxNodesPerComposite]{};
    bool node_flex_sized_image[kMaxNodesPerComposite]{};
    int16_t local_to_subnode[kMaxNodesPerComposite]{};
    for (size_t k = 0; k < kMaxNodesPerComposite; ++k) {
        local_to_subnode[k] = -1;
    }
    bool needs_layout_pass = false;

    for (size_t local_idx = 0; local_idx < static_cast<size_t>(w.node_count); ++local_idx) {
        const uint16_t pool_idx = static_cast<uint16_t>(w.node_offset + local_idx);
        const WireNode& n       = tab.composite_nodes[pool_idx];
        const bool is_root      = (local_idx == 0u);
        const bool is_square    = (n.layout_flags & kLayoutFlagSquare) != 0u;
        if (is_square) {
            needs_layout_pass = true;
        }

        lv_obj_t* parent_obj      = card;
        bool parent_is_row        = false;
        uint8_t parent_align_cross = 0u;
        bool parent_has_w         = true;
        bool parent_has_h         = true;
        bool parent_eff_enabled   = w.enabled;
        int16_t parent_sn_idx     = -1;
        if (!is_root) {
            if (n.parent_idx < 0 || static_cast<size_t>(n.parent_idx) >= local_idx) {
                continue;
            }
            const size_t p_local = static_cast<size_t>(n.parent_idx);
            parent_obj           = node_objs[p_local];
            if (parent_obj == nullptr) {
                continue;
            }
            const WireNode& pn = tab.composite_nodes[static_cast<size_t>(w.node_offset) + p_local];
            parent_is_row      = (pn.kind == WireNodeKind::Row);
            parent_align_cross = pn.align_cross;
            parent_has_w       = node_has_w[p_local];
            parent_has_h       = node_has_h[p_local];
            parent_eff_enabled = node_eff_enabled[p_local];
            parent_sn_idx      = local_to_subnode[p_local];
        }

        const bool eff_enabled      = parent_eff_enabled && n.enabled;
        node_eff_enabled[local_idx] = eff_enabled;

        int32_t safe_min = 0;
        int32_t safe_max = 1000;
        safe_widget_range(n.min_value, n.max_value, safe_min, safe_max);

        const bool has_subnode_slot = (rendered_subnode_count_ < kMaxCompositeNodesPerTab);
        const uint16_t sn_idx       = static_cast<uint16_t>(rendered_subnode_count_);
        RenderedSubNode* sn         = has_subnode_slot ? &rendered_subnodes_[sn_idx] : nullptr;
        if (sn != nullptr) {
            *sn                      = RenderedSubNode{};
            sn->id                   = n.id;
            sn->kind                 = n.kind;
            sn->parent_widget_index  = widget_index;
            sn->parent_subnode_index = parent_sn_idx;
            sn->tab_node_index       = pool_idx;
            sn->min_val              = safe_min;
            sn->max_val              = safe_max;
            sn->last_doc_value       = n.value;
            subnode_ctxs_[sn_idx]    = SubNodeEventCtx{this, sn_idx};
            local_to_subnode[local_idx] = static_cast<int16_t>(sn_idx);
            ++rendered_subnode_count_;
        }

        lv_obj_t* obj     = nullptr;
        lv_obj_t* vis_obj = nullptr;

        switch (n.kind) {
            case WireNodeKind::Row:
            case WireNodeKind::Col: {
                obj = lv_obj_create(parent_obj);
                lv_obj_remove_flag(obj, LV_OBJ_FLAG_SCROLLABLE);
                lv_obj_remove_flag(obj, LV_OBJ_FLAG_CLICKABLE);
                const int32_t border_w =
                    (n.border_px != kBorderDefault)
                        ? static_cast<int32_t>(n.border_px)
                        : ((n.border_rgb != kBorderRgbDefault) ? 1 : 0);
                lv_obj_set_style_border_width(obj, border_w, 0);
                if (border_w > 0) {
                    lv_obj_set_style_border_color(
                        obj,
                        lv_color_hex(n.border_rgb != kBorderRgbDefault ? n.border_rgb
                                                                       : kColBorderSubtle),
                        0);
                }
                if (n.bg_rgb.has_value()) {
                    lv_obj_set_style_bg_color(obj, lv_color_hex(*n.bg_rgb), 0);
                    lv_obj_set_style_bg_opa(obj, LV_OPA_COVER, 0);
                    lv_obj_set_style_radius(obj, resolve_radius(n.radius_px, is_root ? 0 : 10), 0);
                } else {
                    lv_obj_set_style_bg_opa(obj, LV_OPA_TRANSP, 0);
                    const int32_t default_r = (border_w > 0 && !is_root) ? 10 : 0;
                    lv_obj_set_style_radius(obj, resolve_radius(n.radius_px, default_r), 0);
                }
                lv_obj_set_style_pad_hor(obj, resolve_pad_x(n, n.pad_px), 0);
                lv_obj_set_style_pad_ver(obj, resolve_pad_y(n, n.pad_px), 0);

                const lv_flex_align_t main_align  = flex_align_main(n.align_main);
                const lv_flex_align_t cross_align = flex_align_cross(n.align_cross);
                if (n.kind == WireNodeKind::Row) {
                    lv_obj_set_flex_flow(obj, LV_FLEX_FLOW_ROW);
                    lv_obj_set_style_pad_column(obj, n.gap_px, 0);
                    lv_obj_set_flex_align(obj, main_align, cross_align, cross_align);
                } else {
                    lv_obj_set_flex_flow(obj, LV_FLEX_FLOW_COLUMN);
                    lv_obj_set_style_pad_row(obj, n.gap_px, 0);
                    lv_obj_set_flex_align(obj, main_align, cross_align, cross_align);
                }

                const bool cross_needs_grow =
                    container_has_growing_child[local_idx] &&
                    ((parent_is_row && n.kind == WireNodeKind::Col) ||
                     (!parent_is_row && n.kind == WireNodeKind::Row));
                const bool stretch_cross =
                    (parent_align_cross == 0u || parent_align_cross == 3u ||
                     cross_needs_grow || is_square);

                if (is_root) {
                    lv_obj_set_width(obj, n.w_px > 0u ? static_cast<int32_t>(n.w_px) : lv_pct(100));
                    lv_obj_set_height(obj, n.h_px > 0u ? static_cast<int32_t>(n.h_px) : lv_pct(100));
                    node_has_w[local_idx] = true;
                    node_has_h[local_idx] = true;
                } else if (parent_is_row) {
                    if (n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                        node_has_w[local_idx] = parent_has_w;
                    } else if (n.w_px > 0u) {
                        lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                        node_has_w[local_idx] = true;
                    } else {
                        lv_obj_set_width(obj, LV_SIZE_CONTENT);
                        node_has_w[local_idx] = false;
                    }
                    if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                        node_has_h[local_idx] = true;
                    } else if (stretch_cross && parent_has_h) {
                        lv_obj_set_height(obj, lv_pct(100));
                        node_has_h[local_idx] = true;
                    } else {
                        lv_obj_set_height(obj, LV_SIZE_CONTENT);
                        node_has_h[local_idx] = false;
                    }
                } else {
                    if (n.w_px > 0u) {
                        lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                        node_has_w[local_idx] = true;
                    } else if (stretch_cross && parent_has_w) {
                        lv_obj_set_width(obj, lv_pct(100));
                        node_has_w[local_idx] = true;
                    } else {
                        lv_obj_set_width(obj, LV_SIZE_CONTENT);
                        node_has_w[local_idx] = false;
                    }
                    if (n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                        node_has_h[local_idx] = parent_has_h;
                    } else if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                        node_has_h[local_idx] = true;
                    } else {
                        lv_obj_set_height(obj, LV_SIZE_CONTENT);
                        node_has_h[local_idx] = false;
                    }
                }
                break;
            }
            case WireNodeKind::Button: {
                obj = lv_obj_create(parent_obj);
                lv_obj_remove_flag(obj, LV_OBJ_FLAG_SCROLLABLE);
                lv_obj_add_flag(obj, LV_OBJ_FLAG_CLICKABLE);

                const uint32_t bg = n.bg_rgb.value_or(kColSubBtnBg);
                const uint32_t fg = n.fg_rgb.value_or(kColTextPrimary);
                lv_obj_set_style_bg_color(obj, lv_color_hex(bg), 0);
                lv_obj_set_style_bg_opa(obj, LV_OPA_COVER, 0);
                lv_obj_set_style_bg_color(obj, lv_color_hex(brighten_rgb24(bg, 28)), LV_STATE_PRESSED);
                lv_obj_set_style_radius(obj, resolve_radius(n.radius_px, 10), 0);
                apply_subbtn_border(obj, n, bg);
                lv_obj_set_style_border_color(obj, lv_color_hex(kColBorderAccent), LV_STATE_PRESSED);
                lv_obj_set_style_pad_hor(
                    obj, resolve_pad_x(n, n.pad_px > 0u ? static_cast<int32_t>(n.pad_px) : 10), 0);
                lv_obj_set_style_pad_ver(
                    obj, resolve_pad_y(n, n.pad_px > 0u ? static_cast<int32_t>(n.pad_px) : 6), 0);

                const uint8_t icon_pos = static_cast<uint8_t>((n.layout_flags >> 4u) & 0x3u);
                const int32_t btn_gap  = n.gap_px > 0u ? static_cast<int32_t>(n.gap_px) : 6;
                switch (icon_pos) {
                    case 1u:  // top
                        lv_obj_set_flex_flow(obj, LV_FLEX_FLOW_COLUMN);
                        lv_obj_set_style_pad_row(obj, btn_gap, 0);
                        break;
                    case 2u:  // right
                        lv_obj_set_flex_flow(obj, LV_FLEX_FLOW_ROW_REVERSE);
                        lv_obj_set_style_pad_column(obj, btn_gap, 0);
                        break;
                    case 3u:  // bottom
                        lv_obj_set_flex_flow(obj, LV_FLEX_FLOW_COLUMN_REVERSE);
                        lv_obj_set_style_pad_row(obj, btn_gap, 0);
                        break;
                    case 0u:  // left (default)
                    default:
                        lv_obj_set_flex_flow(obj, LV_FLEX_FLOW_ROW);
                        lv_obj_set_style_pad_column(obj, btn_gap, 0);
                        break;
                }
                lv_obj_set_flex_align(obj, LV_FLEX_ALIGN_CENTER,
                                      LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

                const bool stretch_cross =
                    (parent_align_cross == 0u || parent_align_cross == 3u || is_square);

                if (is_root) {
                    lv_obj_set_width(obj, n.w_px > 0u ? static_cast<int32_t>(n.w_px) : lv_pct(100));
                    lv_obj_set_height(obj, n.h_px > 0u ? static_cast<int32_t>(n.h_px) : lv_pct(100));
                } else if (parent_is_row) {
                    if (n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                    } else if (n.w_px > 0u) {
                        lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                    } else {
                        lv_obj_set_width(obj, LV_SIZE_CONTENT);
                    }
                    if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                    } else if (stretch_cross && parent_has_h) {
                        lv_obj_set_height(obj, lv_pct(100));
                    } else {
                        lv_obj_set_height(obj, LV_SIZE_CONTENT);
                    }
                } else {
                    if (n.w_px > 0u) {
                        lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                    } else if (stretch_cross && parent_has_w) {
                        lv_obj_set_width(obj, lv_pct(100));
                    } else {
                        lv_obj_set_width(obj, LV_SIZE_CONTENT);
                    }
                    if (n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                    } else if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                    } else {
                        lv_obj_set_height(obj, 38);
                    }
                }

                lv_obj_t* img = lv_image_create(obj);
                lv_obj_add_flag(img, LV_OBJ_FLAG_HIDDEN);
                lv_obj_add_flag(img, LV_OBJ_FLAG_EVENT_BUBBLE);
                lv_obj_set_style_radius(img, 6, 0);
                lv_obj_set_style_clip_corner(img, true, 0);
                if (sn != nullptr) {
                    sn->image_fit = n.image_fit;
                    sn->radius_px = kRadiusDefault;
                    sn->image_obj = img;
                    sync_subnode_image_locked(*sn, n.img_hash16);
                }

                lv_obj_t* lbl = lv_label_create(obj);
                char txt_buf[kMaxLabelLen + 1]{};
                copy_cstr(txt_buf, sizeof(txt_buf), n.text.view());
                lv_label_set_text(lbl, txt_buf);
                lv_obj_set_style_text_font(lbl, font_for_size(n.font_size), 0);
                lv_obj_set_style_text_color(lbl, lv_color_hex(fg), 0);
                if (n.text_align != 0u) {
                    lv_obj_set_style_text_align(lbl, text_align_from_wire(n.text_align), 0);
                }
                lv_obj_add_flag(lbl, LV_OBJ_FLAG_EVENT_BUBBLE);
                if (n.text.empty()) {
                    lv_obj_add_flag(lbl, LV_OBJ_FLAG_HIDDEN);
                }
                if (sn != nullptr) {
                    sn->label_obj = lbl;
                    if (!n.id.empty()) {
                        auto* sctx = &subnode_ctxs_[sn_idx];
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_button_cb, LV_EVENT_PRESSED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_button_cb, LV_EVENT_LONG_PRESSED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_button_cb, LV_EVENT_SHORT_CLICKED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_button_cb, LV_EVENT_RELEASED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_button_cb, LV_EVENT_PRESS_LOST, sctx);
                    }
                }
                break;
            }
            case WireNodeKind::Slider: {
                // Wrap slider inside a transparent padded flex item so the slider knob has
                // guaranteed breathing room at 0%/100% without overflowing 100% + margin.
                lv_obj_t* wrap = lv_obj_create(parent_obj);
                lv_obj_remove_flag(wrap, LV_OBJ_FLAG_SCROLLABLE);
                lv_obj_remove_flag(wrap, LV_OBJ_FLAG_CLICKABLE);
                lv_obj_set_style_bg_opa(wrap, LV_OPA_TRANSP, 0);
                lv_obj_set_style_border_width(wrap, 0, 0);
                lv_obj_set_style_radius(wrap, 0, 0);
                lv_obj_set_flex_flow(wrap, n.vertical ? LV_FLEX_FLOW_COLUMN : LV_FLEX_FLOW_ROW);
                lv_obj_set_flex_align(wrap, LV_FLEX_ALIGN_CENTER,
                                      LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

                obj = lv_slider_create(wrap);
                lv_slider_set_range(obj, safe_min, safe_max);
                lv_slider_set_value(obj, n.value, LV_ANIM_OFF);
                lv_slider_set_orientation(
                    obj,
                    n.vertical ? LV_SLIDER_ORIENTATION_VERTICAL : LV_SLIDER_ORIENTATION_HORIZONTAL);

                if (n.vertical) {
                    const int32_t track_w = n.w_px > 0u ? static_cast<int32_t>(n.w_px) : 18;
                    lv_obj_set_style_pad_ver(wrap, 10, 0);
                    lv_obj_set_style_pad_hor(wrap, 6, 0);
                    lv_obj_set_width(wrap, track_w + 16);
                    // Enforce >= 44px wrapper / >= 24px inner track so lv_slider.c never divides by 0!
                    lv_obj_set_style_min_height(wrap, 44, 0);
                    if (!is_root && !parent_is_row && n.grow > 0u) {
                        lv_obj_set_flex_grow(wrap, n.grow);
                    } else if (n.h_px > 0u) {
                        const int32_t wrap_h =
                            static_cast<int32_t>(n.h_px) < 44 ? 44 : static_cast<int32_t>(n.h_px);
                        lv_obj_set_height(wrap, wrap_h);
                    } else if (parent_has_h) {
                        lv_obj_set_height(wrap, lv_pct(100));
                    } else {
                        lv_obj_set_height(wrap, 120);
                    }
                    lv_obj_set_width(obj, track_w);
                    lv_obj_set_height(obj, lv_pct(100));
                    lv_obj_set_style_min_height(obj, 24, 0);
                } else {
                    const int32_t track_h = n.h_px > 0u ? static_cast<int32_t>(n.h_px) : 16;
                    lv_obj_set_style_pad_hor(wrap, 10, 0);
                    lv_obj_set_style_pad_ver(wrap, 6, 0);
                    lv_obj_set_height(wrap, track_h + 16);
                    // Enforce >= 44px wrapper / >= 24px inner track so lv_slider.c never divides by 0!
                    lv_obj_set_style_min_width(wrap, 44, 0);
                    if (!is_root && parent_is_row && n.grow > 0u) {
                        lv_obj_set_flex_grow(wrap, n.grow);
                    } else if (n.w_px > 0u) {
                        const int32_t wrap_w =
                            static_cast<int32_t>(n.w_px) < 44 ? 44 : static_cast<int32_t>(n.w_px);
                        lv_obj_set_width(wrap, wrap_w);
                    } else if (parent_has_w) {
                        lv_obj_set_width(wrap, lv_pct(100));
                    } else {
                        lv_obj_set_width(wrap, 140);
                    }
                    lv_obj_set_height(obj, track_h);
                    lv_obj_set_width(obj, lv_pct(100));
                    lv_obj_set_style_min_width(obj, 24, 0);
                }

                lv_obj_set_ext_click_area(obj, 16);
                lv_obj_set_style_bg_color(
                    obj, lv_color_hex(n.bg_rgb.value_or(kColBorderSubtle)), LV_PART_MAIN);
                lv_obj_set_style_bg_color(
                    obj, lv_color_hex(n.fg_rgb.value_or(kColBorderAccent)), LV_PART_INDICATOR);
                lv_obj_set_style_bg_color(obj, lv_color_hex(kColTextPrimary), LV_PART_KNOB);
                lv_obj_set_style_pad_all(obj, 6, LV_PART_KNOB);

                vis_obj = wrap;
                if (sn != nullptr) {
                    sn->container_obj = wrap;
                    if (!n.id.empty()) {
                        auto* sctx = &subnode_ctxs_[sn_idx];
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_slider_cb, LV_EVENT_PRESSED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_slider_cb, LV_EVENT_VALUE_CHANGED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_slider_cb, LV_EVENT_RELEASED, sctx);
                        lv_obj_add_event_cb(obj, &LvglSceneUi::subnode_slider_cb, LV_EVENT_PRESS_LOST, sctx);
                    }
                }
                break;
            }
            case WireNodeKind::Label: {
                obj = lv_label_create(parent_obj);
                const lv_font_t* font = font_for_size(n.font_size);
                char txt_buf[kMaxLabelLen + 1]{};
                copy_cstr(txt_buf, sizeof(txt_buf), n.text.view());
                lv_label_set_text(obj, txt_buf);
                lv_obj_set_style_text_font(obj, font, 0);
                lv_obj_set_style_text_color(obj, lv_color_hex(n.fg_rgb.value_or(w.fg_rgb)), 0);
                lv_obj_set_style_text_align(obj, text_align_from_wire(n.text_align), 0);

                int32_t lbl_pad_ver = 0;
                if (n.bg_rgb.has_value()) {
                    const int32_t px =
                        resolve_pad_x(n, n.pad_px > 0u ? static_cast<int32_t>(n.pad_px) : 6);
                    lbl_pad_ver =
                        resolve_pad_y(n, n.pad_px > 0u ? static_cast<int32_t>(n.pad_px) : 2);
                    lv_obj_set_style_bg_color(obj, lv_color_hex(*n.bg_rgb), 0);
                    lv_obj_set_style_bg_opa(obj, LV_OPA_COVER, 0);
                    lv_obj_set_style_radius(obj, resolve_radius(n.radius_px, 6), 0);
                    lv_obj_set_style_pad_hor(obj, px, 0);
                    lv_obj_set_style_pad_ver(obj, lbl_pad_ver, 0);
                } else if (n.pad_px > 0u || n.pad_x_px != kPadAxisDefault ||
                           n.pad_y_px != kPadAxisDefault) {
                    const int32_t px = resolve_pad_x(n, n.pad_px);
                    lbl_pad_ver      = resolve_pad_y(n, n.pad_px);
                    lv_obj_set_style_pad_hor(obj, px, 0);
                    lv_obj_set_style_pad_ver(obj, lbl_pad_ver, 0);
                }
                int32_t lbl_border_w = 0;
                if (n.border_px != kBorderDefault || n.border_rgb != kBorderRgbDefault) {
                    lbl_border_w =
                        (n.border_px != kBorderDefault) ? static_cast<int32_t>(n.border_px) : 1;
                    lv_obj_set_style_border_width(obj, lbl_border_w, 0);
                    if (lbl_border_w > 0) {
                        lv_obj_set_style_border_color(
                            obj,
                            lv_color_hex(n.border_rgb != kBorderRgbDefault ? n.border_rgb
                                                                           : kColBorderSubtle),
                            0);
                    }
                }

                bool bounded_w = false;
                if (is_root) {
                    lv_obj_set_width(obj, n.w_px > 0u ? static_cast<int32_t>(n.w_px) : lv_pct(100));
                    bounded_w = true;
                } else if (parent_is_row && n.grow > 0u) {
                    lv_obj_set_flex_grow(obj, n.grow);
                    bounded_w = true;
                } else if (n.w_px > 0u) {
                    lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                    bounded_w = true;
                } else if (!parent_is_row && parent_has_w) {
                    lv_obj_set_width(obj, lv_pct(100));
                    bounded_w = true;
                } else {
                    lv_obj_set_width(obj, LV_SIZE_CONTENT);
                }

                const bool scroll_text       = (n.layout_flags & kLayoutFlagScrollText) != 0u;
                const uint8_t max_lines_mode = static_cast<uint8_t>((n.layout_flags >> 2u) & 0x3u);
                const int32_t line_h         = lv_font_get_line_height(font);
                const int32_t pad_v          = (lbl_pad_ver + lbl_border_w) * 2;

                if (bounded_w) {
                    if (scroll_text) {
                        lv_label_set_long_mode(obj, LV_LABEL_LONG_MODE_SCROLL_CIRCULAR);
                    } else if (max_lines_mode == 2u) {
                        lv_label_set_long_mode(obj, LV_LABEL_LONG_MODE_WRAP);
                    } else {
                        lv_label_set_long_mode(obj, LV_LABEL_LONG_MODE_DOTS);
                    }
                }

                if (!is_root && !parent_is_row && n.grow > 0u) {
                    lv_obj_set_flex_grow(obj, n.grow);
                    if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                    } else if (bounded_w) {
                        if (scroll_text) {
                            lv_obj_set_style_max_height(obj, line_h + pad_v + 4, 0);
                        } else if (max_lines_mode == 2u) {
                            // Unconstrained multi-line wrap inside flex-grow slot
                        } else {
                            // Legacy default & max_lines_mode==1: 2-line wrap height
                            lv_obj_set_style_max_height(obj, line_h * 2 + pad_v + 4, 0);
                        }
                    }
                } else if (n.h_px > 0u) {
                    lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                } else if (bounded_w) {
                    if (scroll_text) {
                        lv_obj_set_style_max_height(obj, line_h + pad_v + 4, 0);
                    } else if (max_lines_mode == 1u) {
                        lv_obj_set_style_max_height(obj, line_h * 2 + pad_v + 4, 0);
                    } else if (max_lines_mode == 2u) {
                        lv_obj_set_height(obj, LV_SIZE_CONTENT);
                    } else {
                        // Cap single-line height so LV_LABEL_LONG_MODE_DOTS actually ellipsizes
                        // with "..." instead of wrapping vertically and pushing siblings off-card.
                        lv_obj_set_style_max_height(obj, line_h + pad_v + 4, 0);
                    }
                }
                break;
            }
            case WireNodeKind::Image: {
                const int32_t img_border_w =
                    (n.border_px != kBorderDefault)
                        ? static_cast<int32_t>(n.border_px)
                        : ((n.border_rgb != kBorderRgbDefault) ? 1 : 0);
                const uint32_t img_border_col =
                    (n.border_rgb != kBorderRgbDefault) ? n.border_rgb : kColBorderSubtle;
                const int32_t img_radius = resolve_radius(n.radius_px, 10);
                const bool stretch_cross =
                    (parent_align_cross == 0u || parent_align_cross == 3u ||
                     is_square || n.grow > 0u);
                // Wrap in a clip_corner parent box whenever bg_rgb is set OR Cover fit is requested
                // (LVGL 9.3 LV_IMAGE_ALIGN_COVER overflows obj->coords unless clipped by a parent).
                const bool needs_clip_box = n.bg_rgb.has_value() || n.image_fit == 3u;

                if (needs_clip_box) {
                    lv_obj_t* box = lv_obj_create(parent_obj);
                    lv_obj_remove_flag(box, LV_OBJ_FLAG_SCROLLABLE);
                    lv_obj_remove_flag(box, LV_OBJ_FLAG_CLICKABLE);
                    lv_obj_set_style_border_width(box, img_border_w, 0);
                    if (img_border_w > 0) {
                        lv_obj_set_style_border_color(box, lv_color_hex(img_border_col), 0);
                    }
                    lv_obj_set_style_pad_all(box, 0, 0);
                    if (n.bg_rgb.has_value()) {
                        lv_obj_set_style_bg_color(box, lv_color_hex(*n.bg_rgb), 0);
                        lv_obj_set_style_bg_opa(box, LV_OPA_COVER, 0);
                    } else {
                        lv_obj_set_style_bg_opa(box, LV_OPA_TRANSP, 0);
                    }
                    lv_obj_set_style_radius(box, img_radius, 0);
                    lv_obj_set_style_clip_corner(box, true, 0);

                    bool box_has_w = false;
                    bool box_has_h = false;
                    bool flex_w    = false;
                    bool flex_h    = false;

                    if (n.w_px > 0u) {
                        lv_obj_set_width(box, static_cast<int32_t>(n.w_px));
                        box_has_w = true;
                    } else if (!is_root && parent_is_row && n.grow > 0u) {
                        box_has_w = parent_has_w;
                        flex_w    = true;
                    } else if (is_root || (!parent_is_row && parent_has_w && stretch_cross)) {
                        lv_obj_set_width(box, lv_pct(100));
                        box_has_w = true;
                        flex_w    = true;
                    } else {
                        lv_obj_set_width(box, LV_SIZE_CONTENT);
                        box_has_w = false;
                    }

                    if (n.h_px > 0u) {
                        lv_obj_set_height(box, static_cast<int32_t>(n.h_px));
                        box_has_h = true;
                    } else if (!is_root && !parent_is_row && n.grow > 0u) {
                        box_has_h = parent_has_h;
                        flex_h    = true;
                    } else if (is_root || (parent_is_row && parent_has_h && stretch_cross)) {
                        lv_obj_set_height(box, lv_pct(100));
                        box_has_h = true;
                        flex_h    = true;
                    } else {
                        lv_obj_set_height(box, LV_SIZE_CONTENT);
                        box_has_h = false;
                    }

                    if (!is_root && n.grow > 0u) {
                        lv_obj_set_flex_grow(box, n.grow);
                    }
                    if ((flex_w && n.w_px == 0u) || (flex_h && n.h_px == 0u)) {
                        node_flex_sized_image[local_idx] = true;
                        needs_layout_pass                = true;
                    }

                    obj = lv_image_create(box);
                    lv_obj_set_style_bg_opa(obj, LV_OPA_TRANSP, 0);
                    lv_obj_set_width(obj, box_has_w ? lv_pct(100) : LV_SIZE_CONTENT);
                    lv_obj_set_height(obj, box_has_h ? lv_pct(100) : LV_SIZE_CONTENT);
                    lv_obj_center(obj);
                    lv_image_set_inner_align(obj, LV_IMAGE_ALIGN_CONTAIN);
                    lv_obj_add_flag(obj, LV_OBJ_FLAG_HIDDEN);

                    vis_obj = box;
                    if (sn != nullptr) {
                        sn->container_obj = box;
                    }
                } else {
                    obj = lv_image_create(parent_obj);
                    lv_image_set_inner_align(obj, LV_IMAGE_ALIGN_CONTAIN);
                    lv_obj_set_style_radius(obj, img_radius, 0);
                    lv_obj_set_style_clip_corner(obj, (img_radius > 0), 0);
                    lv_obj_set_style_border_width(obj, img_border_w, 0);
                    if (img_border_w > 0) {
                        lv_obj_set_style_border_color(obj, lv_color_hex(img_border_col), 0);
                    }

                    bool flex_w = false;
                    bool flex_h = false;
                    if (n.w_px > 0u) {
                        lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                    } else if (!is_root && parent_is_row && n.grow > 0u) {
                        flex_w = true;
                    } else if (is_root || (!parent_is_row && parent_has_w &&
                                           (n.grow > 0u || is_square || parent_align_cross == 3u))) {
                        lv_obj_set_width(obj, lv_pct(100));
                        flex_w = true;
                    }
                    if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                    } else if (!is_root && !parent_is_row && n.grow > 0u) {
                        flex_h = true;
                    } else if (is_root || (parent_is_row && parent_has_h &&
                                           (n.grow > 0u || is_square || parent_align_cross == 3u))) {
                        lv_obj_set_height(obj, lv_pct(100));
                        flex_h = true;
                    }
                    if (!is_root && n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                    }
                    if ((flex_w && n.w_px == 0u) || (flex_h && n.h_px == 0u)) {
                        node_flex_sized_image[local_idx] = true;
                        needs_layout_pass                = true;
                    }
                    // Keep visible until after optional layout pass so flex measures non-zero WxH!
                    if (!needs_layout_pass) {
                        lv_obj_add_flag(obj, LV_OBJ_FLAG_HIDDEN);
                    }
                }
                if (sn != nullptr) {
                    sn->box_w     = n.w_px;
                    sn->box_h     = n.h_px;
                    sn->image_fit = n.image_fit;
                    sn->radius_px = n.radius_px;
                    sn->image_obj = obj;
                }
                break;
            }
            case WireNodeKind::Bar: {
                obj = lv_bar_create(parent_obj);
                lv_bar_set_range(obj, safe_min, safe_max);
                lv_bar_set_value(obj, n.value, LV_ANIM_OFF);
                lv_bar_set_orientation(
                    obj,
                    n.vertical ? LV_BAR_ORIENTATION_VERTICAL : LV_BAR_ORIENTATION_HORIZONTAL);
                if (n.vertical) {
                    lv_obj_set_width(obj, n.w_px > 0u ? static_cast<int32_t>(n.w_px) : 14);
                    if (!is_root && !parent_is_row && n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                    } else if (n.h_px > 0u) {
                        lv_obj_set_height(obj, static_cast<int32_t>(n.h_px));
                    } else if (parent_has_h) {
                        lv_obj_set_height(obj, lv_pct(100));
                    } else {
                        lv_obj_set_height(obj, 80);
                    }
                } else {
                    lv_obj_set_height(obj, n.h_px > 0u ? static_cast<int32_t>(n.h_px) : 14);
                    if (!is_root && parent_is_row && n.grow > 0u) {
                        lv_obj_set_flex_grow(obj, n.grow);
                    } else if (n.w_px > 0u) {
                        lv_obj_set_width(obj, static_cast<int32_t>(n.w_px));
                    } else if (parent_has_w) {
                        lv_obj_set_width(obj, lv_pct(100));
                    } else {
                        lv_obj_set_width(obj, 120);
                    }
                }
                lv_obj_set_style_bg_color(
                    obj, lv_color_hex(n.bg_rgb.value_or(kColBorderSubtle)), LV_PART_MAIN);
                lv_obj_set_style_bg_opa(obj, LV_OPA_COVER, LV_PART_MAIN);
                lv_obj_set_style_bg_color(
                    obj, lv_color_hex(n.fg_rgb.value_or(kColBorderAccent)), LV_PART_INDICATOR);
                lv_obj_set_style_bg_opa(obj, LV_OPA_COVER, LV_PART_INDICATOR);
                const int32_t bar_r = resolve_radius(n.radius_px, 7);
                lv_obj_set_style_radius(obj, bar_r, LV_PART_MAIN);
                lv_obj_set_style_radius(obj, bar_r, LV_PART_INDICATOR);
                if (n.border_px != kBorderDefault || n.border_rgb != kBorderRgbDefault) {
                    const int32_t bw =
                        (n.border_px != kBorderDefault) ? static_cast<int32_t>(n.border_px) : 1;
                    lv_obj_set_style_border_width(obj, bw, LV_PART_MAIN);
                    if (bw > 0) {
                        lv_obj_set_style_border_color(
                            obj,
                            lv_color_hex(n.border_rgb != kBorderRgbDefault ? n.border_rgb
                                                                           : kColBorderSubtle),
                            LV_PART_MAIN);
                    }
                }
                break;
            }
            case WireNodeKind::Spacer: {
                obj = lv_obj_create(parent_obj);
                lv_obj_remove_flag(obj, LV_OBJ_FLAG_SCROLLABLE);
                lv_obj_remove_flag(obj, LV_OBJ_FLAG_CLICKABLE);
                lv_obj_set_style_bg_opa(obj, LV_OPA_TRANSP, 0);
                lv_obj_set_style_border_width(obj, 0, 0);
                lv_obj_set_style_pad_all(obj, 0, 0);
                lv_obj_set_size(obj, static_cast<int32_t>(n.w_px), static_cast<int32_t>(n.h_px));
                if (!is_root && n.grow > 0u) {
                    lv_obj_set_flex_grow(obj, n.grow);
                }
                break;
            }
        }

        if (obj != nullptr) {
            lv_obj_t* layout_target = (vis_obj != nullptr) ? vis_obj : obj;
            if (!n.visible) {
                lv_obj_add_flag(layout_target, LV_OBJ_FLAG_HIDDEN);
            }
            if (sn != nullptr) {
                sn->obj = obj;
                apply_subnode_enabled_locked(*sn, eff_enabled);
            }
            node_objs[local_idx] = layout_target;
        }
    }

    // Optional single layout pass for responsive square clamping (`layout_flags & 0x0001`)
    // and flex-sized (grow > 0) Image nodes so `box_w`/`box_h` reflect true rendered geometry.
    if (needs_layout_pass) {
        lv_obj_update_layout(card);
        for (size_t local_idx = 0; local_idx < static_cast<size_t>(w.node_count); ++local_idx) {
            lv_obj_t* target = node_objs[local_idx];
            if (target == nullptr) continue;
            const WireNode& n =
                tab.composite_nodes[static_cast<size_t>(w.node_offset) + local_idx];
            const int16_t sn_i = local_to_subnode[local_idx];
            RenderedSubNode* sn =
                (sn_i >= 0 && static_cast<size_t>(sn_i) < rendered_subnode_count_)
                    ? &rendered_subnodes_[static_cast<size_t>(sn_i)]
                    : nullptr;

            if ((n.layout_flags & kLayoutFlagSquare) != 0u) {
                const int32_t side =
                    std::min(lv_obj_get_width(target), lv_obj_get_height(target));
                if (side > 0) {
                    lv_obj_set_flex_grow(target, 0);
                    lv_obj_set_size(target, side, side);
                    int32_t inner_side = side;
                    if (sn != nullptr && sn->container_obj != nullptr && sn->image_obj != nullptr) {
                        const int32_t bw =
                            (n.border_px != kBorderDefault)
                                ? static_cast<int32_t>(n.border_px)
                                : ((n.border_rgb != kBorderRgbDefault) ? 1 : 0);
                        if (bw > 0 && side > 2 * bw) {
                            inner_side = side - 2 * bw;
                        }
                        lv_obj_set_size(sn->image_obj, inner_side, inner_side);
                    }
                    if (sn != nullptr && sn->kind == WireNodeKind::Image) {
                        sn->box_w = static_cast<uint16_t>(inner_side);
                        sn->box_h = static_cast<uint16_t>(inner_side);
                    }
                }
            } else if (n.kind == WireNodeKind::Image && node_flex_sized_image[local_idx] &&
                       sn != nullptr) {
                const int32_t lw = lv_obj_get_content_width(target);
                const int32_t lh = lv_obj_get_content_height(target);
                if (sn->box_w == 0u && lw > 0) sn->box_w = static_cast<uint16_t>(lw);
                if (sn->box_h == 0u && lh > 0) sn->box_h = static_cast<uint16_t>(lh);
            }
        }
    }

    // Bind Image sub-node assets AFTER square clamp / layout pass so `sync_image_binding_locked`
    // always receives exact `box_w`/`box_h` and `image_fit` semantics on first paint.
    for (size_t local_idx = 0; local_idx < static_cast<size_t>(w.node_count); ++local_idx) {
        const WireNode& n =
            tab.composite_nodes[static_cast<size_t>(w.node_offset) + local_idx];
        if (n.kind != WireNodeKind::Image) continue;
        const int16_t sn_i = local_to_subnode[local_idx];
        if (sn_i < 0 || static_cast<size_t>(sn_i) >= rendered_subnode_count_) continue;
        RenderedSubNode& sn = rendered_subnodes_[static_cast<size_t>(sn_i)];
        if (sn.image_obj != nullptr) {
            lv_obj_add_flag(sn.image_obj, LV_OBJ_FLAG_HIDDEN);
            const bool inner_visible = (sn.container_obj != nullptr) ? true : n.visible;
            sync_subnode_image_locked(sn, n.img_hash16, inner_visible);
        }
        if (!n.visible && node_objs[local_idx] != nullptr) {
            lv_obj_add_flag(node_objs[local_idx], LV_OBJ_FLAG_HIDDEN);
        }
    }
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
            // Active overlays on lv_layer_top() are intentionally preserved across background
            // scene commits and dismissed on standby, teardown, or explicit tab switches.
            emit_synthetic_releases_locked();
            unpin_all_rendered_assets_locked();

            // Rebuild dynamic grid for active tab
            lv_obj_clean(grid_panel_);
            rendered_widget_count_  = 0;
            rendered_subnode_count_ = 0;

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
                lv_obj_set_style_radius(card, resolve_radius(w.radius_px, 14), 0);
                apply_card_border(card, w);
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
                        if (w.label.empty()) {
                            lv_obj_add_flag(lbl, LV_OBJ_FLAG_HIDDEN);
                        }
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
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_SHORT_CLICKED, wctx);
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
                        lv_obj_set_style_bg_color(
                            card, lv_color_hex(brighten_rgb24(w.bg_rgb, 24)), LV_STATE_PRESSED);
                        lv_obj_set_style_border_color(
                            card, lv_color_hex(kColBorderAccent), LV_STATE_PRESSED);
                        lv_obj_set_flex_flow(card, LV_FLEX_FLOW_ROW);
                        lv_obj_set_flex_align(card, LV_FLEX_ALIGN_START,
                                              LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
                        lv_obj_set_style_pad_column(card, spacious_media ? 16 : 12, 0);

                        // Adaptive album art box (up to 256x256 on large cells, aspect-preserved)
                        int32_t art_px          = ch - (spacious_media ? 44 : 24);
                        const int32_t max_art_w = cw / 3;
                        if (art_px > max_art_w) art_px = max_art_w;
                        if (art_px > 256) art_px = 256;
                        if (art_px < 48) art_px = 48;

                        lv_obj_t* art = lv_image_create(card);
                        lv_obj_set_size(art, art_px, art_px);
                        lv_image_set_inner_align(art, LV_IMAGE_ALIGN_CONTAIN);
                        lv_obj_add_flag(art, LV_OBJ_FLAG_HIDDEN);
                        lv_obj_add_flag(art, LV_OBJ_FLAG_EVENT_BUBBLE);
                        lv_obj_set_style_radius(art, 10, 0);
                        lv_obj_set_style_clip_corner(art, true, 0);
                        rw.box_w     = static_cast<uint16_t>(art_px);
                        rw.box_h     = static_cast<uint16_t>(art_px);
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
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_SHORT_CLICKED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_RELEASED, wctx);
                        lv_obj_add_event_cb(card, &LvglSceneUi::widget_button_cb, LV_EVENT_PRESS_LOST, wctx);
                        break;
                    }
                    case WireWidgetKind::Composite: {
                        build_composite_widget_locked(
                            tab, w, static_cast<uint8_t>(rendered_widget_count_), card);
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
            apply_card_border(rw.card, *w);

            if (rw.primary_label != nullptr && rw.kind != WireWidgetKind::Clock) {
                char lbl_buf[kMaxLabelLen + 1]{};
                copy_cstr(lbl_buf, sizeof(lbl_buf), w->label.view());
                set_label_text_if_changed(rw.primary_label, lbl_buf);
                lv_obj_set_style_text_color(rw.primary_label, lv_color_hex(w->fg_rgb), 0);
                if (rw.kind == WireWidgetKind::Button) {
                    if (w->label.empty()) {
                        lv_obj_add_flag(rw.primary_label, LV_OBJ_FLAG_HIDDEN);
                    } else {
                        lv_obj_remove_flag(rw.primary_label, LV_OBJ_FLAG_HIDDEN);
                    }
                }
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

        // Apply in-place patches to composite sub-nodes on the active tab (O(1) pool lookup),
        // propagating parent Composite card & ancestor Row/Col disabled states down the tree.
        if (active_tab_index_ < doc->tabs.size()) {
            const WireTab& tab = doc->tabs[active_tab_index_];
            const size_t pool_count =
                tab.composite_node_count <= kMaxCompositeNodesPerTab
                    ? static_cast<size_t>(tab.composite_node_count)
                    : kMaxCompositeNodesPerTab;

            std::array<bool, kMaxCompositeNodesPerTab> subnode_eff_enabled{};

            for (size_t i = 0; i < rendered_subnode_count_; ++i) {
                RenderedSubNode& sn = rendered_subnodes_[i];
                if (sn.obj == nullptr || static_cast<size_t>(sn.tab_node_index) >= pool_count) {
                    continue;
                }
                const WireNode& n = tab.composite_nodes[sn.tab_node_index];

                bool card_enabled = true;
                if (sn.parent_widget_index < rendered_widget_count_ &&
                    rendered_widgets_[sn.parent_widget_index].card != nullptr) {
                    card_enabled = !lv_obj_has_state(
                        rendered_widgets_[sn.parent_widget_index].card, LV_STATE_DISABLED);
                }
                const bool parent_enabled =
                    (sn.parent_subnode_index >= 0 &&
                     static_cast<size_t>(sn.parent_subnode_index) < i)
                        ? subnode_eff_enabled[static_cast<size_t>(sn.parent_subnode_index)]
                        : true;
                const bool eff_enabled = card_enabled && parent_enabled && n.enabled;
                subnode_eff_enabled[i] = eff_enabled;

                if (sn.kind != WireNodeKind::Image) {
                    lv_obj_t* vis_target = (sn.container_obj != nullptr) ? sn.container_obj : sn.obj;
                    if (n.visible) {
                        lv_obj_remove_flag(vis_target, LV_OBJ_FLAG_HIDDEN);
                    } else {
                        lv_obj_add_flag(vis_target, LV_OBJ_FLAG_HIDDEN);
                    }
                }
                apply_subnode_enabled_locked(sn, eff_enabled);

                switch (sn.kind) {
                    case WireNodeKind::Row:
                    case WireNodeKind::Col: {
                        if (n.bg_rgb.has_value()) {
                            lv_obj_set_style_bg_color(sn.obj, lv_color_hex(*n.bg_rgb), 0);
                            lv_obj_set_style_bg_opa(sn.obj, LV_OPA_COVER, 0);
                        }
                        break;
                    }
                    case WireNodeKind::Button: {
                        const uint32_t bg = n.bg_rgb.value_or(kColSubBtnBg);
                        const uint32_t fg = n.fg_rgb.value_or(kColTextPrimary);
                        lv_obj_set_style_bg_color(sn.obj, lv_color_hex(bg), 0);
                        lv_obj_set_style_bg_color(
                            sn.obj, lv_color_hex(brighten_rgb24(bg, 28)), LV_STATE_PRESSED);
                        apply_subbtn_border(sn.obj, n, bg);
                        sync_subnode_image_locked(sn, n.img_hash16);
                        if (sn.label_obj != nullptr) {
                            char txt_buf[kMaxLabelLen + 1]{};
                            copy_cstr(txt_buf, sizeof(txt_buf), n.text.view());
                            set_label_text_if_changed(sn.label_obj, txt_buf);
                            lv_obj_set_style_text_color(sn.label_obj, lv_color_hex(fg), 0);
                            if (n.text.empty()) {
                                lv_obj_add_flag(sn.label_obj, LV_OBJ_FLAG_HIDDEN);
                            } else {
                                lv_obj_remove_flag(sn.label_obj, LV_OBJ_FLAG_HIDDEN);
                            }
                        }
                        break;
                    }
                    case WireNodeKind::Slider: {
                        if (n.bg_rgb.has_value()) {
                            lv_obj_set_style_bg_color(
                                sn.obj, lv_color_hex(*n.bg_rgb), LV_PART_MAIN);
                        }
                        if (n.fg_rgb.has_value()) {
                            lv_obj_set_style_bg_color(
                                sn.obj, lv_color_hex(*n.fg_rgb), LV_PART_INDICATOR);
                        }
                        if (n.value != sn.last_doc_value) {
                            sn.last_doc_value = n.value;
                            const bool user_holding =
                                sn.dragging || lv_obj_has_state(sn.obj, LV_STATE_PRESSED);
                            if (user_holding) {
                                sn.deferred_slider_val = n.value;
                            } else {
                                sn.deferred_slider_val.reset();
                                if (lv_slider_get_value(sn.obj) != n.value) {
                                    lv_slider_set_value(sn.obj, n.value, LV_ANIM_OFF);
                                }
                            }
                        }
                        break;
                    }
                    case WireNodeKind::Label: {
                        char txt_buf[kMaxLabelLen + 1]{};
                        copy_cstr(txt_buf, sizeof(txt_buf), n.text.view());
                        set_label_text_if_changed(sn.obj, txt_buf);
                        if (n.fg_rgb.has_value()) {
                            lv_obj_set_style_text_color(sn.obj, lv_color_hex(*n.fg_rgb), 0);
                        }
                        if (n.bg_rgb.has_value()) {
                            lv_obj_set_style_bg_color(sn.obj, lv_color_hex(*n.bg_rgb), 0);
                            lv_obj_set_style_bg_opa(sn.obj, LV_OPA_COVER, 0);
                        }
                        break;
                    }
                    case WireNodeKind::Image: {
                        if (sn.container_obj != nullptr) {
                            if (n.bg_rgb.has_value()) {
                                lv_obj_set_style_bg_color(sn.container_obj, lv_color_hex(*n.bg_rgb), 0);
                                lv_obj_set_style_bg_opa(sn.container_obj, LV_OPA_COVER, 0);
                            } else {
                                lv_obj_set_style_bg_opa(sn.container_obj, LV_OPA_TRANSP, 0);
                            }
                            if (n.visible) {
                                lv_obj_remove_flag(sn.container_obj, LV_OBJ_FLAG_HIDDEN);
                            } else {
                                lv_obj_add_flag(sn.container_obj, LV_OBJ_FLAG_HIDDEN);
                            }
                            // Hiding sn.container_obj hides its child; never toggle HIDDEN on sn.obj for !n.visible.
                            sync_subnode_image_locked(sn, n.img_hash16);
                        } else {
                            if (n.bg_rgb.has_value()) {
                                lv_obj_set_style_bg_color(sn.obj, lv_color_hex(*n.bg_rgb), 0);
                                lv_obj_set_style_bg_opa(sn.obj, LV_OPA_COVER, 0);
                            }
                            sync_subnode_image_locked(sn, n.img_hash16, n.visible);
                            if (!n.visible) {
                                lv_obj_add_flag(sn.obj, LV_OBJ_FLAG_HIDDEN);
                            } else if (sn.has_pinned_asset) {
                                lv_obj_remove_flag(sn.obj, LV_OBJ_FLAG_HIDDEN);
                            }
                        }
                        break;
                    }
                    case WireNodeKind::Bar: {
                        if (lv_bar_get_value(sn.obj) != n.value) {
                            lv_bar_set_value(sn.obj, n.value, LV_ANIM_OFF);
                        }
                        lv_obj_set_style_bg_color(
                            sn.obj,
                            lv_color_hex(n.bg_rgb.value_or(kColBorderSubtle)),
                            LV_PART_MAIN);
                        lv_obj_set_style_bg_color(
                            sn.obj,
                            lv_color_hex(n.fg_rgb.value_or(kColBorderAccent)),
                            LV_PART_INDICATOR);
                        break;
                    }
                    case WireNodeKind::Spacer:
                        break;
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

void LvglSceneUi::overlay_timeout_timer_cb(lv_timer_t* timer) {
    auto* self = static_cast<LvglSceneUi*>(lv_timer_get_user_data(timer));
    if (self == nullptr) return;
    self->overlay_timer_ = nullptr;  // Auto-deleted by LVGL because repeat_count == 1
    self->dismiss_overlay_locked(nullptr);
}

void LvglSceneUi::begin_local_dismiss_locked() noexcept {
    overlay_active_ = false;
    if (overlay_timer_ != nullptr) {
        lv_timer_delete(overlay_timer_);
        overlay_timer_ = nullptr;
    }
    if (overlay_backdrop_ != nullptr) {
        lv_obj_add_flag(overlay_backdrop_, LV_OBJ_FLAG_HIDDEN);
        lv_obj_remove_flag(overlay_backdrop_, LV_OBJ_FLAG_CLICKABLE);
    }
    pending_local_overlay_dismiss_ = true;
}

void LvglSceneUi::overlay_activity_cb(lv_event_t* e) {
    auto* self = static_cast<LvglSceneUi*>(lv_event_get_user_data(e));
    if (self == nullptr || !self->overlay_active_) return;
    self->record_touch_now();
    if (self->overlay_timer_ != nullptr) {
        lv_timer_reset(self->overlay_timer_);
    }
}

void LvglSceneUi::overlay_backdrop_cb(lv_event_t* e) {
    auto* self = static_cast<LvglSceneUi*>(lv_event_get_user_data(e));
    if (self == nullptr || !self->overlay_active_) return;
    // Ignore any click not directly targeting the dimmed backdrop itself.
    if (lv_event_get_target_obj(e) != self->overlay_backdrop_) return;
    self->record_touch_now();
    self->begin_local_dismiss_locked();
}

void LvglSceneUi::overlay_close_btn_cb(lv_event_t* e) {
    auto* self = static_cast<LvglSceneUi*>(lv_event_get_user_data(e));
    if (self == nullptr || !self->overlay_active_) return;
    self->record_touch_now();
    self->begin_local_dismiss_locked();
}

void LvglSceneUi::overlay_row_cb(lv_event_t* e) {
    auto* row = static_cast<OverlayRowCtx*>(lv_event_get_user_data(e));
    if (row == nullptr || row->ui == nullptr) return;
    LvglSceneUi* self = row->ui;
    if (!self->overlay_active_) return;
    self->record_touch_now();

    // Copy OverlaySelect onto the stack BEFORE hiding/deleting any LVGL objects or clearing state.
    OverlaySelect sel{};
    sel.overlay_id = self->overlay_id_;
    sel.item_id    = row->item_id;
    sel.index      = row->index;

    self->begin_local_dismiss_locked();

    if (self->overlay_select_queue_ != nullptr) {
        (void)xQueueSend(self->overlay_select_queue_, &sel, 0);
    }
}

void LvglSceneUi::dismiss_overlay_locked(const char* overlay_id) noexcept {
    if (overlay_id != nullptr && overlay_id[0] != '\0') {
        if (overlay_id_.empty() || overlay_id_.view() != overlay_id) {
            return;
        }
    }
    pending_local_overlay_dismiss_ = false;
    overlay_active_                = false;
    if (overlay_timer_ != nullptr) {
        lv_timer_delete(overlay_timer_);
        overlay_timer_ = nullptr;
    }
    if (overlay_backdrop_ != nullptr) {
        lv_obj_delete(overlay_backdrop_);
        overlay_backdrop_ = nullptr;
    }
    overlay_id_.len = 0;
    for (auto& slot : overlay_rows_) {
        slot.ui          = nullptr;
        slot.item_id.len = 0;
        slot.index       = 0;
    }
}

void LvglSceneUi::show_overlay_locked(const OverlayShow& overlay) noexcept {
    namespace b = board::active;

    dismiss_overlay_locked(nullptr);
    if (disp_ == nullptr || overlay.item_count == 0u || overlay.item_count > kMaxOverlayItems) {
        return;
    }

    record_touch_now();
    overlay_id_     = overlay.overlay_id;
    overlay_active_ = true;

    const int32_t screen_w   = static_cast<int32_t>(b::kLcdHRes);
    const int32_t screen_h   = static_cast<int32_t>(b::kLcdVRes);
    const int32_t card_w     = std::min<int32_t>(screen_w - 80, 700);
    const int32_t max_card_h = std::min<int32_t>(screen_h - 60, 500);
    const bool has_subtitle  = overlay.subtitle.has_value() && !overlay.subtitle->empty();
    const int32_t header_h   = has_subtitle ? 52 : 44;
    int32_t max_list_h       = max_card_h - (2 * 18 + 2 * 2 + header_h + 12 + 1 + 12);
    if (max_list_h < 80) {
        max_list_h = 80;
    }

    // Full-screen dimmed backdrop on top layer; tap outside card to dismiss.
    lv_obj_t* top_layer = lv_display_get_layer_top(disp_);
    overlay_backdrop_   = lv_obj_create(top_layer);
    lv_obj_remove_flag(overlay_backdrop_, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(overlay_backdrop_, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_pos(overlay_backdrop_, 0, 0);
    lv_obj_set_size(overlay_backdrop_, screen_w, screen_h);
    lv_obj_set_style_bg_color(overlay_backdrop_, lv_color_hex(0x020617u), 0);
    lv_obj_set_style_bg_opa(overlay_backdrop_, LV_OPA_70, 0);
    lv_obj_set_style_border_width(overlay_backdrop_, 0, 0);
    lv_obj_set_style_radius(overlay_backdrop_, 0, 0);
    lv_obj_set_style_pad_all(overlay_backdrop_, 0, 0);
    lv_obj_add_event_cb(overlay_backdrop_, &LvglSceneUi::overlay_backdrop_cb, LV_EVENT_CLICKED, this);

    // Centered modal card.
    lv_obj_t* card = lv_obj_create(overlay_backdrop_);
    lv_obj_remove_flag(card, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(card, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_remove_flag(card, LV_OBJ_FLAG_EVENT_BUBBLE);
    lv_obj_set_width(card, card_w);
    lv_obj_set_height(card, LV_SIZE_CONTENT);
    lv_obj_set_style_max_height(card, max_card_h, 0);
    lv_obj_set_style_bg_color(card, lv_color_hex(kColBgChrome), 0);
    lv_obj_set_style_bg_opa(card, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(card, 2, 0);
    lv_obj_set_style_border_color(card, lv_color_hex(0x334155u), 0);
    lv_obj_set_style_radius(card, 16, 0);
    lv_obj_set_style_pad_all(card, 18, 0);
    lv_obj_set_style_pad_row(card, 12, 0);
    lv_obj_set_flex_flow(card, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_flex_align(card, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    lv_obj_add_event_cb(card, &LvglSceneUi::overlay_activity_cb, LV_EVENT_PRESSED, this);
    lv_obj_center(card);

    // Header row: title + optional subtitle on left, 44x44 [ X ] close button on right.
    lv_obj_t* header = lv_obj_create(card);
    lv_obj_remove_flag(header, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_remove_flag(header, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_width(header, lv_pct(100));
    lv_obj_set_height(header, LV_SIZE_CONTENT);
    lv_obj_set_style_bg_opa(header, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(header, 0, 0);
    lv_obj_set_style_pad_all(header, 0, 0);
    lv_obj_set_style_pad_column(header, 12, 0);
    lv_obj_set_flex_flow(header, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(header, LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    lv_obj_t* header_text = lv_obj_create(header);
    lv_obj_remove_flag(header_text, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_remove_flag(header_text, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_flex_grow(header_text, 1);
    lv_obj_set_height(header_text, LV_SIZE_CONTENT);
    lv_obj_set_style_bg_opa(header_text, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(header_text, 0, 0);
    lv_obj_set_style_pad_all(header_text, 0, 0);
    lv_obj_set_style_pad_row(header_text, 2, 0);
    lv_obj_set_flex_flow(header_text, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_flex_align(header_text, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    lv_obj_t* title_lbl = lv_label_create(header_text);
    set_sanitized_label(title_lbl, overlay.title.view());
    lv_obj_set_width(title_lbl, lv_pct(100));
    lv_label_set_long_mode(title_lbl, LV_LABEL_LONG_MODE_DOTS);
    lv_obj_set_style_max_height(title_lbl, lv_font_get_line_height(&lv_font_montserrat_24) + 4, 0);
    lv_obj_set_style_text_font(title_lbl, &lv_font_montserrat_24, 0);
    lv_obj_set_style_text_color(title_lbl, lv_color_hex(kColTextPrimary), 0);

    if (has_subtitle) {
        lv_obj_t* sub_lbl = lv_label_create(header_text);
        set_sanitized_label(sub_lbl, overlay.subtitle->view());
        lv_obj_set_width(sub_lbl, lv_pct(100));
        lv_label_set_long_mode(sub_lbl, LV_LABEL_LONG_MODE_DOTS);
        lv_obj_set_style_max_height(sub_lbl, lv_font_get_line_height(&lv_font_montserrat_14) + 4, 0);
        lv_obj_set_style_text_font(sub_lbl, &lv_font_montserrat_14, 0);
        lv_obj_set_style_text_color(sub_lbl, lv_color_hex(kColTextMuted), 0);
    }

    lv_obj_t* close_btn = lv_obj_create(header);
    lv_obj_remove_flag(close_btn, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(close_btn, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_size(close_btn, 44, 44);
    lv_obj_set_style_bg_color(close_btn, lv_color_hex(0x1E293Bu), 0);
    lv_obj_set_style_bg_opa(close_btn, LV_OPA_COVER, 0);
    lv_obj_set_style_bg_color(close_btn, lv_color_hex(0x334155u), LV_STATE_PRESSED);
    lv_obj_set_style_border_width(close_btn, 0, 0);
    lv_obj_set_style_radius(close_btn, 10, 0);
    lv_obj_set_style_pad_all(close_btn, 0, 0);
    lv_obj_add_event_cb(close_btn, &LvglSceneUi::overlay_close_btn_cb, LV_EVENT_CLICKED, this);

    lv_obj_t* close_lbl = lv_label_create(close_btn);
    lv_label_set_text(close_lbl, "X");
    lv_obj_set_style_text_font(close_lbl, &lv_font_montserrat_20, 0);
    lv_obj_set_style_text_color(close_lbl, lv_color_hex(0xCBD5E1u), 0);
    lv_obj_remove_flag(close_lbl, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(close_lbl, LV_OBJ_FLAG_EVENT_BUBBLE);
    lv_obj_center(close_lbl);

    // Subtle 1px divider.
    lv_obj_t* divider = lv_obj_create(card);
    lv_obj_remove_flag(divider, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_remove_flag(divider, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_width(divider, lv_pct(100));
    lv_obj_set_height(divider, 1);
    lv_obj_set_style_bg_color(divider, lv_color_hex(kColBorderSubtle), 0);
    lv_obj_set_style_bg_opa(divider, LV_OPA_COVER, 0);
    lv_obj_set_style_border_width(divider, 0, 0);
    lv_obj_set_style_radius(divider, 0, 0);
    lv_obj_set_style_pad_all(divider, 0, 0);

    // Scrollable vertical row list.
    lv_obj_t* list = lv_obj_create(card);
    lv_obj_set_width(list, lv_pct(100));
    lv_obj_set_height(list, LV_SIZE_CONTENT);
    lv_obj_set_style_max_height(list, max_list_h, 0);
    lv_obj_set_scroll_dir(list, LV_DIR_VER);
    lv_obj_set_scrollbar_mode(list, LV_SCROLLBAR_MODE_AUTO);
    lv_obj_set_style_bg_opa(list, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(list, 0, 0);
    lv_obj_set_style_radius(list, 0, 0);
    lv_obj_set_style_pad_all(list, 0, 0);
    lv_obj_set_style_pad_right(list, 4, 0);
    lv_obj_set_style_pad_row(list, 8, 0);
    lv_obj_set_flex_flow(list, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_flex_align(list, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    lv_obj_add_event_cb(list, &LvglSceneUi::overlay_activity_cb, LV_EVENT_PRESSED, this);
    lv_obj_add_event_cb(list, &LvglSceneUi::overlay_activity_cb, LV_EVENT_SCROLL_BEGIN, this);

    for (size_t i = 0; i < overlay.item_count; ++i) {
        const OverlayItem& item = overlay.items[i];
        overlay_rows_[i].ui      = this;
        overlay_rows_[i].item_id = item.id;
        overlay_rows_[i].index   = static_cast<uint16_t>(i);

        const uint32_t accent = item.accent_rgb.value_or(kColBorderAccent);

        lv_obj_t* row = lv_obj_create(list);
        lv_obj_remove_flag(row, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_set_width(row, lv_pct(100));
        lv_obj_set_height(row, LV_SIZE_CONTENT);
        lv_obj_set_style_min_height(row, 64, 0);
        lv_obj_set_style_bg_color(row, lv_color_hex(0x111C31u), 0);
        lv_obj_set_style_bg_opa(row, LV_OPA_COVER, 0);
        lv_obj_set_style_bg_color(row, lv_color_hex(0x1E3A5Fu), LV_STATE_PRESSED);
        lv_obj_set_style_radius(row, 10, 0);
        lv_obj_set_style_border_width(row, 1, 0);
        lv_obj_set_style_border_color(row, lv_color_hex(kColBorderSubtle), 0);
        lv_obj_set_style_pad_hor(row, 14, 0);
        lv_obj_set_style_pad_ver(row, 10, 0);
        lv_obj_set_style_pad_column(row, 12, 0);
        lv_obj_set_flex_flow(row, LV_FLEX_FLOW_ROW);
        lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        if (item.disabled) {
            lv_obj_set_style_opa(row, LV_OPA_50, 0);
            lv_obj_remove_flag(row, LV_OBJ_FLAG_CLICKABLE);
        } else {
            lv_obj_add_flag(row, LV_OBJ_FLAG_CLICKABLE);
            lv_obj_add_event_cb(row, &LvglSceneUi::overlay_activity_cb, LV_EVENT_PRESSED, this);
            lv_obj_add_event_cb(row, &LvglSceneUi::overlay_row_cb, LV_EVENT_CLICKED, &overlay_rows_[i]);
        }

        // Left accent stripe (4x36, 2px radius).
        lv_obj_t* bar = lv_obj_create(row);
        lv_obj_remove_flag(bar, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_remove_flag(bar, LV_OBJ_FLAG_CLICKABLE);
        if (!item.disabled) {
            lv_obj_add_flag(bar, LV_OBJ_FLAG_EVENT_BUBBLE);
        }
        lv_obj_set_size(bar, 4, 36);
        lv_obj_set_style_radius(bar, 2, 0);
        lv_obj_set_style_bg_color(bar, lv_color_hex(accent), 0);
        lv_obj_set_style_bg_opa(bar, LV_OPA_COVER, 0);
        lv_obj_set_style_border_width(bar, 0, 0);
        lv_obj_set_style_pad_all(bar, 0, 0);

        // Middle flex-grow text column.
        lv_obj_t* text_col = lv_obj_create(row);
        lv_obj_remove_flag(text_col, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_remove_flag(text_col, LV_OBJ_FLAG_CLICKABLE);
        if (!item.disabled) {
            lv_obj_add_flag(text_col, LV_OBJ_FLAG_EVENT_BUBBLE);
        }
        lv_obj_set_flex_grow(text_col, 1);
        lv_obj_set_height(text_col, LV_SIZE_CONTENT);
        lv_obj_set_style_bg_opa(text_col, LV_OPA_TRANSP, 0);
        lv_obj_set_style_border_width(text_col, 0, 0);
        lv_obj_set_style_pad_all(text_col, 0, 0);
        lv_obj_set_style_pad_row(text_col, 2, 0);
        lv_obj_set_flex_flow(text_col, LV_FLEX_FLOW_COLUMN);
        lv_obj_set_flex_align(text_col, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

        lv_obj_t* lbl = lv_label_create(text_col);
        set_sanitized_label(lbl, item.label.view());
        lv_obj_set_width(lbl, lv_pct(100));
        lv_label_set_long_mode(lbl, LV_LABEL_LONG_MODE_DOTS);
        lv_obj_set_style_max_height(lbl, lv_font_get_line_height(&lv_font_montserrat_20) + 4, 0);
        lv_obj_set_style_text_font(lbl, &lv_font_montserrat_20, 0);
        lv_obj_set_style_text_color(lbl, lv_color_hex(kColTextPrimary), 0);
        lv_obj_remove_flag(lbl, LV_OBJ_FLAG_CLICKABLE);
        if (!item.disabled) {
            lv_obj_add_flag(lbl, LV_OBJ_FLAG_EVENT_BUBBLE);
        }

        if (item.sublabel.has_value() && !item.sublabel->empty()) {
            lv_obj_t* sub_lbl = lv_label_create(text_col);
            set_sanitized_label(sub_lbl, item.sublabel->view());
            lv_obj_set_width(sub_lbl, lv_pct(100));
            lv_label_set_long_mode(sub_lbl, LV_LABEL_LONG_MODE_DOTS);
            lv_obj_set_style_max_height(sub_lbl, lv_font_get_line_height(&lv_font_montserrat_14) + 4, 0);
            lv_obj_set_style_text_font(sub_lbl, &lv_font_montserrat_14, 0);
            lv_obj_set_style_text_color(sub_lbl, lv_color_hex(kColTextMuted), 0);
            lv_obj_remove_flag(sub_lbl, LV_OBJ_FLAG_CLICKABLE);
            if (!item.disabled) {
                lv_obj_add_flag(sub_lbl, LV_OBJ_FLAG_EVENT_BUBBLE);
            }
        }

        // Optional compact right badge pill.
        if (item.badge.has_value() && !item.badge->empty()) {
            const uint32_t badge_bg =
                item.accent_rgb.has_value() ? scale_rgb24(accent, 1u, 4u) : 0x1E293Bu;
            const uint32_t badge_fg =
                item.accent_rgb.has_value() ? accent : kColTextPrimary;

            lv_obj_t* pill = lv_obj_create(row);
            lv_obj_remove_flag(pill, LV_OBJ_FLAG_SCROLLABLE);
            lv_obj_remove_flag(pill, LV_OBJ_FLAG_CLICKABLE);
            if (!item.disabled) {
                lv_obj_add_flag(pill, LV_OBJ_FLAG_EVENT_BUBBLE);
            }
            lv_obj_set_size(pill, LV_SIZE_CONTENT, LV_SIZE_CONTENT);
            lv_obj_set_style_radius(pill, LV_RADIUS_CIRCLE, 0);
            lv_obj_set_style_bg_color(pill, lv_color_hex(badge_bg), 0);
            lv_obj_set_style_bg_opa(pill, LV_OPA_COVER, 0);
            lv_obj_set_style_border_width(pill, 1, 0);
            lv_obj_set_style_border_color(pill, lv_color_hex(accent), 0);
            lv_obj_set_style_pad_hor(pill, 10, 0);
            lv_obj_set_style_pad_ver(pill, 4, 0);

            lv_obj_t* badge_lbl = lv_label_create(pill);
            set_sanitized_label(badge_lbl, item.badge->view());
            lv_obj_set_style_text_font(badge_lbl, &lv_font_montserrat_14, 0);
            lv_obj_set_style_text_color(badge_lbl, lv_color_hex(badge_fg), 0);
            lv_obj_remove_flag(badge_lbl, LV_OBJ_FLAG_CLICKABLE);
            if (!item.disabled) {
                lv_obj_add_flag(badge_lbl, LV_OBJ_FLAG_EVENT_BUBBLE);
            }
            lv_obj_center(badge_lbl);
        }
    }

    // Keep software brightness dimming scrim uniformly over the modal (non-PWM boards only).
    if constexpr (!board::active::kHasHardwareBacklightPwm) {
        if (dim_scrim_ != nullptr) {
            lv_obj_move_foreground(dim_scrim_);
        }
    }

    // Auto-dismiss timer: absent -> 15000ms, 0 -> stay open, else clamp <= kMaxOverlayTimeoutMs.
    const uint32_t raw_timeout = overlay.timeout_ms.value_or(15000u);
    if (raw_timeout > 0u) {
        const uint32_t ms = (raw_timeout > kMaxOverlayTimeoutMs) ? kMaxOverlayTimeoutMs : raw_timeout;
        overlay_timer_    = lv_timer_create(&LvglSceneUi::overlay_timeout_timer_cb, ms, this);
        if (overlay_timer_ != nullptr) {
            lv_timer_set_repeat_count(overlay_timer_, 1);
        }
    }
}

void LvglSceneUi::update_status_locked(const UiNotification& notif) noexcept {
    if (notif.text[0] != '\0') {
        (void)device_id_.assign(notif.text);
        if (standby_devid_label_ != nullptr) {
            lv_label_set_text_fmt(standby_devid_label_, "Device ID: %s", notif.text);
        }
    }

    if (notif.utc_epoch_secs > 0u) {
        synced_utc_secs_    = notif.utc_epoch_secs;
        synced_mono_ms_     = now_ms();
        has_utc_sync_       = true;
        last_utc_clock_min_ = UINT64_MAX;
        update_clocks_locked();
    }

    if (status_pill_ != nullptr && status_label_ != nullptr) {
        if (notif.connected) {
            const char* xport_str =
                (notif.active_transport == ActiveTransportCode::Wifi) ? "Wi-Fi" : "USB";
            lv_label_set_text(status_label_, xport_str);
            lv_obj_set_style_text_color(status_label_, lv_color_hex(kColStatusOk), 0);
            lv_obj_set_style_border_color(status_pill_, lv_color_hex(kColStatusOk), 0);
            lv_obj_set_style_bg_color(status_pill_, lv_color_hex(0x0B2920u), 0);
        } else {
            const char* wait_str = "Standby";
            if (notif.usb_active && notif.wifi_connected) {
                wait_str = "Waiting - USB/Wi-Fi";
            } else if (notif.usb_active) {
                wait_str = "Waiting - USB";
            } else if (notif.wifi_connected) {
                wait_str = "Waiting - Wi-Fi";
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

void LvglSceneUi::update_power_pill_locked(uint32_t packed_state) noexcept {
    if (chrome_power_pill_ == nullptr || chrome_power_lbl_ == nullptr) return;

    const bool usb_bus_active = (packed_state & uint32_t{1}) != 0u;
    const bool has_soc        = (packed_state & (uint32_t{1} << 1u)) != 0u;
    const bool charging       = (packed_state & (uint32_t{1} << 2u)) != 0u;
    const uint8_t soc_pct     = static_cast<uint8_t>((packed_state >> 8u) & 0xFFu);

    char txt[16]{};
    uint32_t bg_hex     = 0x0E2338u;
    uint32_t accent_hex = kColBorderAccent;

    if (has_soc) {
        if (charging) {
            std::snprintf(txt, sizeof(txt), "CHG %u%%", static_cast<unsigned>(soc_pct));
            bg_hex     = 0x0D2926u;
            accent_hex = 0x10B981u;
        } else if (usb_bus_active) {
            std::snprintf(txt, sizeof(txt), "USB %u%%", static_cast<unsigned>(soc_pct));
            bg_hex     = 0x0E2338u;
            accent_hex = 0x38BDF8u;
        } else {
            std::snprintf(txt, sizeof(txt), "BAT %u%%", static_cast<unsigned>(soc_pct));
            if (soc_pct >= 50u) {
                bg_hex     = 0x0D2926u;
                accent_hex = 0x10B981u;
            } else if (soc_pct >= 20u) {
                bg_hex     = 0x2D200Eu;
                accent_hex = 0xF59E0Bu;
            } else {
                bg_hex     = 0x2D1215u;
                accent_hex = 0xEF4444u;
            }
        }
    } else if (usb_bus_active) {
        std::snprintf(txt, sizeof(txt), "PWR USB");
        bg_hex     = 0x0E2338u;
        accent_hex = 0x38BDF8u;
    } else {
        std::snprintf(txt, sizeof(txt), "BAT");
        bg_hex     = 0x2D200Eu;
        accent_hex = 0xF59E0Bu;
    }

    set_label_text_if_changed(chrome_power_lbl_, txt);
    lv_obj_set_style_text_color(chrome_power_lbl_, lv_color_hex(accent_hex), 0);
    lv_obj_set_style_border_color(chrome_power_pill_, lv_color_hex(accent_hex), 0);
    lv_obj_set_style_bg_color(chrome_power_pill_, lv_color_hex(bg_hex), 0);
}

void LvglSceneUi::dim_pill_cb(lv_event_t* e) {
    auto* self = static_cast<LvglSceneUi*>(lv_event_get_user_data(e));
    if (self == nullptr) return;
    // Cycle 100% -> 75% -> 50% -> 25% -> 100%
    if (self->user_brightness_pct_ > 75u) {
        self->user_brightness_pct_ = 75u;
    } else if (self->user_brightness_pct_ > 50u) {
        self->user_brightness_pct_ = 50u;
    } else if (self->user_brightness_pct_ > 25u) {
        self->user_brightness_pct_ = 25u;
    } else {
        self->user_brightness_pct_ = 100u;
    }
    self->apply_dim_scrim_locked();
}

void LvglSceneUi::apply_dim_scrim_locked() noexcept {
    target_backlight_pct_.store(user_brightness_pct_, std::memory_order_release);

    if (chrome_dim_lbl_ != nullptr && chrome_dim_pill_ != nullptr) {
        char txt[12]{};
        std::snprintf(txt, sizeof(txt), "%u%%", static_cast<unsigned>(user_brightness_pct_));
        set_label_text_if_changed(chrome_dim_lbl_, txt);
        const bool dimmed = (user_brightness_pct_ < 100u);
        lv_obj_set_style_border_color(
            chrome_dim_pill_,
            lv_color_hex(dimmed ? 0xF59E0Bu : 0x475569u),
            0);
        lv_obj_set_style_text_color(
            chrome_dim_lbl_,
            lv_color_hex(dimmed ? 0xFCD34Du : kColTextPrimary),
            0);
    }

    // Hardware PWM boards (e.g. Waveshare 7B CH32V003) dim via backlight PWM on Core 0;
    // keep the software scrim permanently hidden and transparent.
    if constexpr (board::active::kHasHardwareBacklightPwm) {
        if (dim_scrim_ != nullptr && applied_eff_brightness_ != 100u) {
            lv_obj_add_flag(dim_scrim_, LV_OBJ_FLAG_HIDDEN);
            lv_obj_set_style_bg_opa(dim_scrim_, LV_OPA_TRANSP, 0);
        }
        applied_eff_brightness_ = 100u;
    } else {
        const bool idle_dim = idle_dim_cue_.load(std::memory_order_acquire);
        uint8_t eff_pct     = user_brightness_pct_;
        if (idle_dim) {
            const uint8_t dim_pct = idle_dim_pct_.load(std::memory_order_acquire);
            if (eff_pct > dim_pct) {
                eff_pct = dim_pct;
            }
        }

        if (dim_scrim_ == nullptr || eff_pct == applied_eff_brightness_) {
            return;
        }
        applied_eff_brightness_ = eff_pct;

        if (eff_pct >= 100u) {
            lv_obj_add_flag(dim_scrim_, LV_OBJ_FLAG_HIDDEN);
            lv_obj_set_style_bg_opa(dim_scrim_, LV_OPA_TRANSP, 0);
        } else {
            // Map 1..99% effective brightness -> clamped 0..220/255 black scrim opacity
            const uint32_t dark_pct = 100u - static_cast<uint32_t>(eff_pct);
            uint32_t raw_opa        = (dark_pct * 255u) / 100u;
            if (raw_opa > 220u) {
                raw_opa = 220u;
            }
            const lv_opa_t opa = static_cast<lv_opa_t>(raw_opa);
            lv_obj_set_style_bg_opa(dim_scrim_, opa, 0);
            lv_obj_remove_flag(dim_scrim_, LV_OBJ_FLAG_HIDDEN);
            lv_obj_move_foreground(dim_scrim_);
        }
    }
}

void LvglSceneUi::update_clocks_locked() noexcept {
    // Top-bar clock: prefer Hub local "clock_time" patch; fall back to UTC HH:MM once per minute.
    if (!has_hub_clock_text_ && chrome_clock_lbl_ != nullptr) {
        if (has_utc_sync_) {
            const uint64_t t_now     = now_ms();
            const uint64_t elapsed_s = (t_now >= synced_mono_ms_)
                                           ? ((t_now - synced_mono_ms_) / 1000ull)
                                           : 0ull;
            const uint64_t total_min = (synced_utc_secs_ + elapsed_s) / 60ull;
            if (total_min != last_utc_clock_min_) {
                last_utc_clock_min_ = total_min;
                const unsigned hh   = static_cast<unsigned>((total_min / 60ull) % 24ull);
                const unsigned mm   = static_cast<unsigned>(total_min % 60ull);
                char hm[8]{};
                std::snprintf(hm, sizeof(hm), "%02u:%02u", hh, mm);
                set_label_text_if_changed(chrome_clock_lbl_, hm);
            }
        } else {
            set_label_text_if_changed(chrome_clock_lbl_, "--:--");
        }
    }

    char hms[16]{};
    format_clock_hms(hms, sizeof(hms));
    for (size_t i = 0; i < rendered_widget_count_; ++i) {
        if (rendered_widgets_[i].kind == WireWidgetKind::Clock &&
            rendered_widgets_[i].sub_label != nullptr) {
            set_label_text_if_changed(rendered_widgets_[i].sub_label, hms);
        }
    }
}

void LvglSceneUi::drain_notifications_locked() noexcept {
    // 0. Flush any deferred asset unpins from previous busy ticks (bounded, non-blocking)
    flush_deferred_unpins_locked(pdMS_TO_TICKS(5));

    // 1. Drain top-bar clock & power pill updates (only mutate LVGL when changed)
    if (notify_mutex_ != nullptr && xSemaphoreTake(notify_mutex_, pdMS_TO_TICKS(2)) == pdTRUE) {
        char clock_buf[16]{};
        bool got_clock = false;
        if (pending_clock_dirty_) {
            std::memcpy(clock_buf, pending_clock_, sizeof(clock_buf));
            clock_buf[sizeof(clock_buf) - 1u] = '\0';
            pending_clock_dirty_              = false;
            got_clock                         = true;
        }
        xSemaphoreGive(notify_mutex_);
        if (got_clock && clock_buf[0] != '\0') {
            has_hub_clock_text_ = true;
            set_label_text_if_changed(chrome_clock_lbl_, clock_buf);
        }
    }

    const uint32_t pwr = pending_power_state_.load(std::memory_order_acquire);
    if (pwr != 0u && pwr != applied_power_state_) {
        applied_power_state_ = pwr;
        update_power_pill_locked(pwr);
    }

    const uint8_t req_bri = pending_brightness_pct_.exchange(0u, std::memory_order_acq_rel);
    if (req_bri >= 10u && req_bri <= 100u) {
        user_brightness_pct_ = req_bri;
    }
    apply_dim_scrim_locked();

    // 2. Drain bounded toast / status notifications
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

    if (switched_tab) {
        dismiss_overlay_locked(nullptr);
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

    // 4. Process deferred local/Hub overlay modal transitions AFTER scene/tab rebuilds so
    //    a SceneCommit or tab switch + OverlayShow in the same 16 ms tick keeps the modal visible.
    const bool do_local_dismiss = pending_local_overlay_dismiss_;
    pending_local_overlay_dismiss_ = false;

    bool do_hub_show        = false;
    bool do_hub_dismiss     = false;
    bool hub_dismiss_has_id = false;
    FixedString<kMaxOverlayIdLen> hub_dismiss_id{};
    if (notify_mutex_ != nullptr && xSemaphoreTake(notify_mutex_, pdMS_TO_TICKS(2)) == pdTRUE) {
        if (pending_overlay_dismiss_) {
            do_hub_dismiss                  = true;
            hub_dismiss_has_id              = pending_overlay_dismiss_has_id_;
            hub_dismiss_id                  = pending_overlay_dismiss_id_;
            pending_overlay_dismiss_        = false;
            pending_overlay_dismiss_has_id_ = false;
            pending_overlay_dismiss_id_.len = 0;
        }
        if (pending_overlay_show_) {
            active_overlay_scratch_ = pending_overlay_;
            pending_overlay_show_   = false;
            do_hub_show             = true;
        }
        xSemaphoreGive(notify_mutex_);
    }

    if (do_local_dismiss) {
        dismiss_overlay_locked(nullptr);
    }
    if (do_hub_dismiss) {
        char id_cstr[kMaxOverlayIdLen + 1]{};
        const char* id_ptr = nullptr;
        if (hub_dismiss_has_id) {
            copy_cstr(id_cstr, sizeof(id_cstr), hub_dismiss_id.view());
            id_ptr = id_cstr;
        }
        dismiss_overlay_locked(id_ptr);
    }
    if (do_hub_show) {
        show_overlay_locked(active_overlay_scratch_);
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

}  // namespace openplaten::ui
