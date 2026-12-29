#pragma once

#include <array>
#include <atomic>
#include <cstdint>
#include <optional>
#include <string_view>

#include "esp_err.h"
#include "esp_lcd_touch.h"
#include "freertos/FreeRTOS.h"
#include "freertos/queue.h"
#include "freertos/semphr.h"
#include "lvgl.h"

#include "openplaten/asset_cache.hpp"
#include "openplaten/cbor_codec.hpp"
#include "openplaten/scene_store.hpp"
#include "hal/display_rgb.hpp"

namespace openplaten::ui {

enum class UiNotifKind : uint8_t {
    ShowToast = 0,
    UpdateStatus,
};

struct UiNotification {
    UiNotifKind kind                     = UiNotifKind::UpdateStatus;
    uint64_t utc_epoch_secs              = 0;
    uint32_t duration_ms                 = 0;
    ActiveTransportCode active_transport = ActiveTransportCode::None;
    bool connected                       = false;
    bool usb_active                      = false;
    bool wifi_connected                  = false;
    char text[129]{};
};

struct UiInputItem {
    uint64_t scene_rev = 0;
    InputKind kind     = InputKind::Press;
    bool has_value     = false;
    int32_t value      = 0;
    char widget_id[kMaxWidgetIdLen + 1]{};
};

struct SceneRenderResult {
    uint64_t rev = 0;
    bool ok      = false;
};

/// Core 1 Exclusive LVGL 9.3 Scene Renderer & GT911 Touch UI Controller.
///
/// Threading contract (ARCHITECTURE.md §3.3 & §5.2):
///   - Core 1 (esp_lvgl_port task) owns ALL LVGL objects and calls.
///   - Core 0 (`transport_protocol_task`) NEVER calls `lvgl_port_lock()`. It communicates
///     strictly via bounded FreeRTOS queues (`notify_*`, `poll_*`).
///   - Lock ordering when both mutexes are used: ALWAYS `scene_mutex_` before `asset_mutex_`.
///   - Every rendered widget image is strictly pinned in `RefCountedAssetCache` while
///     bound to an LVGL `lv_image` and unpinned before widget swap, scene rebuild, or teardown.
class LvglSceneUi {
public:
    LvglSceneUi() noexcept = default;
    ~LvglSceneUi() noexcept;

    LvglSceneUi(const LvglSceneUi&)            = delete;
    LvglSceneUi& operator=(const LvglSceneUi&) = delete;

    /// Initialize esp_lvgl_port on Core 1, directly register the IRAM-safe RGB display
    /// (bypassing lvgl_port_add_disp_rgb) + GT911 touch, and render the Standby screen.
    /// Call from `app_main()` BEFORE starting Core 0 transport task.
    [[nodiscard]] esp_err_t init(hal::DisplayRgb* display,
                                 esp_lcd_touch_handle_t touch_handle,
                                 TransactionalSceneReceiver* scene_rx,
                                 SemaphoreHandle_t scene_mutex,
                                 RefCountedAssetCache* asset_cache,
                                 SemaphoreHandle_t asset_mutex,
                                 std::string_view device_id) noexcept;

    /// Cleanly detach LVGL image sources and unpin all currently pinned assets.
    void deinit() noexcept;

    // --- Core 0 Safe Queue Producers (Non-blocking, Zero LVGL Locks) ---
    void notify_render_scene(uint64_t rev) noexcept;
    void notify_dirty_widgets(uint64_t rev) noexcept;
    void notify_switch_tab(uint8_t tab_index) noexcept;
    void notify_toast(std::string_view message, uint32_t duration_ms) noexcept;
    void notify_show_overlay(const OverlayShow& overlay) noexcept;
    void notify_dismiss_overlay(std::optional<std::string_view> overlay_id = std::nullopt) noexcept;
    void notify_status(bool connected,
                       ActiveTransportCode active_transport,
                       bool usb_active,
                       bool wifi_connected,
                       std::string_view device_id,
                       uint64_t utc_epoch_secs) noexcept;
    void notify_clock_text(std::string_view text) noexcept;
    void notify_power_state(bool usb_bus_active,
                            bool has_soc,
                            uint8_t soc_pct,
                            bool charging) noexcept;
    void notify_brightness_pct(uint8_t pct) noexcept;
    void notify_idle_dim_pct(uint8_t pct) noexcept;
    void set_idle_dim_cue(bool dimmed) noexcept {
        idle_dim_cue_.store(dimmed, std::memory_order_release);
    }
    /// Desired user backlight brightness percentage (10..100). Core 0 applies
    /// DimCue clamping (<= idle_dim_pct) and Blanked/PanelStopped (0%) on hardware-PWM boards.
    [[nodiscard]] uint8_t target_backlight_pct() const noexcept {
        return target_backlight_pct_.load(std::memory_order_acquire);
    }
    /// Target brightness percentage while in DisplayState::DimCue (1..100, default 25).
    [[nodiscard]] uint8_t idle_dim_pct() const noexcept {
        return idle_dim_pct_.load(std::memory_order_acquire);
    }

    // --- Core 0 Safe Queue Consumers (Non-blocking) ---
    [[nodiscard]] bool poll_input_event(UiInputItem& out) noexcept;
    [[nodiscard]] bool poll_overlay_select(OverlaySelect& out) noexcept;
    [[nodiscard]] bool poll_render_done(SceneRenderResult& out) noexcept;

    /// Core 0 -> Core 1 blanked state mirror used to consume the first wake touch
    /// before any underlying LVGL widget can be pressed (ARCHITECTURE.md §3.5).
    void set_display_blanked(bool blanked) noexcept {
        display_blanked_.store(blanked, std::memory_order_release);
    }

    /// Returns monotonic timestamp (ms) of most recent touch activity and clears it,
    /// or 0 if no new touch occurred since last call.
    [[nodiscard]] uint64_t take_last_touch_ms() noexcept {
        return last_touch_ms_.exchange(0u, std::memory_order_relaxed);
    }

    [[nodiscard]] bool is_initialized() const noexcept { return initialized_; }

private:
    struct RenderedWidget {
        FixedString<kMaxWidgetIdLen> id{};
        WireWidgetKind kind      = WireWidgetKind::Button;
        lv_obj_t* card           = nullptr;
        lv_obj_t* image_obj      = nullptr;
        lv_obj_t* primary_label  = nullptr;
        lv_obj_t* sub_label      = nullptr;
        lv_obj_t* control        = nullptr;  // lv_slider or lv_bar
        lv_image_dsc_t image_dsc{};          // Persistent descriptor (never stack temporary!)
        uint16_t box_w           = 0;        // Fixed image container width (0 = auto-size)
        uint16_t box_h           = 0;        // Fixed image container height (0 = auto-size)
        uint8_t pinned_slot      = kInvalidAssetSlot;
        std::array<uint8_t, 16> pinned_hash16{};
        bool has_pinned_asset    = false;
        int32_t min_val          = 0;
        int32_t max_val          = 1000;
        int32_t last_shown_pct   = -1;
        uint64_t last_emit_ms    = 0;
        bool dragging            = false;
        bool user_moved_slider   = false;
        bool active_press        = false;
        std::optional<int32_t> deferred_slider_val;
    };

    struct RenderedSubNode {
        FixedString<kMaxWidgetIdLen> id{};
        WireNodeKind kind            = WireNodeKind::Row;
        uint8_t parent_widget_index  = 0;        // Owning Composite widget index in rendered_widgets_
        int16_t parent_subnode_index = -1;       // Parent container index in rendered_subnodes_ (-1 = root)
        uint16_t tab_node_index      = 0;        // O(1) index into active tab's composite_nodes
        lv_obj_t* container_obj      = nullptr;  // Non-null wrapper for Slider (visibility applies here)
        lv_obj_t* obj                = nullptr;
        lv_obj_t* label_obj          = nullptr;  // Child lv_label for Button sub-nodes
        lv_obj_t* image_obj          = nullptr;  // Image obj or Button child lv_image
        lv_image_dsc_t image_dsc{};              // Persistent descriptor (never stack temporary!)
        uint16_t box_w               = 0;        // Fixed image container width (0 = auto-size)
        uint16_t box_h               = 0;        // Fixed image container height (0 = auto-size)
        uint8_t image_fit            = 0;        // 0=auto, 1=center, 2=contain, 3=cover
        uint8_t radius_px            = kRadiusDefault;  // 0..=64 (0xFF = kind default)
        uint8_t pinned_slot          = kInvalidAssetSlot;
        std::array<uint8_t, 16> pinned_hash16{};
        bool has_pinned_asset        = false;
        int32_t min_val              = 0;
        int32_t max_val              = 1000;
        int32_t last_doc_value       = 0;        // Prevents unrelated patches from snapping back sliders
        uint64_t last_emit_ms        = 0;
        bool dragging                = false;
        bool user_moved_slider       = false;
        bool active_press            = false;
        std::optional<int32_t> deferred_slider_val;
    };

    struct TabButtonCtx {
        LvglSceneUi* self = nullptr;
        uint8_t tab_index = 0;
    };

    struct WidgetEventCtx {
        LvglSceneUi* self    = nullptr;
        uint8_t widget_index = 0;
    };

    struct SubNodeEventCtx {
        LvglSceneUi* self      = nullptr;
        uint16_t subnode_index = 0;
    };

    struct OverlayRowCtx {
        LvglSceneUi* ui = nullptr;
        FixedString<kMaxOverlayIdLen> item_id{};
        uint16_t index  = 0;
    };

    // Core 1 LVGL callbacks (invoked strictly on Core 1 LVGL task)
    static void disp_flush_cb(lv_display_t* disp, const lv_area_t* area, uint8_t* px_map);
    static void disp_invalidate_cb(lv_event_t* e);
    static void touch_read_wrapper_cb(lv_indev_t* indev, lv_indev_data_t* data);
    static void drain_timer_cb(lv_timer_t* timer);
    static void clock_timer_cb(lv_timer_t* timer);
    static void toast_hide_timer_cb(lv_timer_t* timer);
    static void overlay_timeout_timer_cb(lv_timer_t* timer);
    static void overlay_activity_cb(lv_event_t* e);
    static void overlay_backdrop_cb(lv_event_t* e);
    static void overlay_close_btn_cb(lv_event_t* e);
    static void overlay_row_cb(lv_event_t* e);
    static void dim_pill_cb(lv_event_t* e);
    static void standby_touch_cb(lv_event_t* e);
    static void tab_button_cb(lv_event_t* e);
    static void widget_button_cb(lv_event_t* e);
    static void widget_slider_cb(lv_event_t* e);
    static void subnode_button_cb(lv_event_t* e);
    static void subnode_slider_cb(lv_event_t* e);

    void build_base_chrome_locked() noexcept;
    void build_standby_locked() noexcept;
    void drain_notifications_locked() noexcept;
    void emit_synthetic_releases_locked() noexcept;
    void unpin_image_binding_locked(lv_obj_t* image_obj,
                                    lv_image_dsc_t& image_dsc,
                                    uint8_t& pinned_slot,
                                    std::array<uint8_t, 16>& pinned_hash16,
                                    bool& has_pinned_asset) noexcept;
    void sync_image_binding_locked(
        lv_obj_t* image_obj,
        lv_image_dsc_t& image_dsc,
        uint8_t& pinned_slot,
        std::array<uint8_t, 16>& pinned_hash16,
        bool& has_pinned_asset,
        const std::optional<std::array<uint8_t, 16>>& target_hash,
        uint16_t box_w = 0u,
        uint16_t box_h = 0u,
        uint8_t image_fit = 0u,
        uint8_t radius_px = kRadiusDefault,
        bool visible = true) noexcept;
    void unpin_widget_asset_locked(RenderedWidget& rw) noexcept;
    void unpin_subnode_asset_locked(RenderedSubNode& sn) noexcept;
    void unpin_all_rendered_assets_locked() noexcept;
    void flush_deferred_unpins_locked(TickType_t lock_wait = pdMS_TO_TICKS(10)) noexcept;
    void sync_widget_image_locked(RenderedWidget& rw,
                                  const std::optional<std::array<uint8_t, 16>>& target_hash) noexcept;
    void sync_subnode_image_locked(RenderedSubNode& sn,
                                   const std::optional<std::array<uint8_t, 16>>& target_hash,
                                   bool visible = true) noexcept;
    void apply_widget_enabled_locked(RenderedWidget& rw, bool enabled) noexcept;
    void apply_subnode_enabled_locked(RenderedSubNode& sn, bool enabled) noexcept;
    void build_composite_widget_locked(const WireTab& tab,
                                       const WireWidget& w,
                                       uint8_t widget_index,
                                       lv_obj_t* card) noexcept;
    void render_committed_scene_locked(uint64_t expected_rev,
                                       bool emit_render_done,
                                       bool preserve_active_tab = false) noexcept;
    void apply_dirty_widgets_locked(uint64_t expected_rev) noexcept;
    void show_toast_locked(const char* text, uint32_t duration_ms) noexcept;
    void begin_local_dismiss_locked() noexcept;
    void show_overlay_locked(const OverlayShow& overlay) noexcept;
    void dismiss_overlay_locked(const char* overlay_id = nullptr) noexcept;
    void update_status_locked(const UiNotification& notif) noexcept;
    void update_power_pill_locked(uint32_t packed_state) noexcept;
    void apply_dim_scrim_locked() noexcept;
    void update_clocks_locked() noexcept;
    void format_clock_hms(char* out, size_t out_len) const noexcept;
    void enqueue_input(std::string_view widget_id,
                       InputKind kind,
                       bool has_value = false,
                       int32_t value  = 0) noexcept;
    void record_touch_now() noexcept;

    hal::DisplayRgb* display_             = nullptr;
    void* partial_draw_buf_               = nullptr;
    TransactionalSceneReceiver* scene_rx_ = nullptr;
    SemaphoreHandle_t scene_mutex_        = nullptr;
    RefCountedAssetCache* asset_cache_    = nullptr;
    SemaphoreHandle_t asset_mutex_        = nullptr;
    lv_display_t* disp_                   = nullptr;
    lv_indev_t* indev_                    = nullptr;
    lv_indev_read_cb_t orig_touch_read_cb_ = nullptr;
    bool suppressing_wake_touch_          = false;
    std::atomic<bool> display_blanked_{false};

    QueueHandle_t notif_queue_          = nullptr;
    QueueHandle_t input_queue_          = nullptr;
    QueueHandle_t overlay_select_queue_ = nullptr;
    QueueHandle_t render_done_queue_    = nullptr;
    StaticSemaphore_t notify_mutex_buf_{};
    SemaphoreHandle_t notify_mutex_     = nullptr;

    // Coalescing Core 0 -> Core 1 atomic / mutex-guarded chrome & overlay state (zero queue drops)
    // Stored inline on PSRAM-allocated LvglSceneUi (never on FreeRTOS task stacks).
    OverlayShow pending_overlay_{};
    OverlayShow active_overlay_scratch_{};
    bool pending_overlay_show_           = false;
    bool pending_overlay_dismiss_        = false;
    bool pending_overlay_dismiss_has_id_ = false;
    FixedString<kMaxOverlayIdLen> pending_overlay_dismiss_id_{};
    std::atomic<uint64_t> pending_render_rev_{0};
    std::atomic<uint64_t> pending_dirty_rev_{0};
    std::atomic<int8_t> pending_hub_tab_switch_{-1};
    char pending_clock_[16]{};
    bool pending_clock_dirty_        = false;
    std::atomic<uint32_t> pending_power_state_{0};
    uint32_t applied_power_state_    = 0;
    std::atomic<uint8_t> pending_brightness_pct_{0};
    std::atomic<uint8_t> target_backlight_pct_{100u};
    std::atomic<uint8_t> idle_dim_pct_{25u};
    std::atomic<bool> idle_dim_cue_{false};
    uint8_t user_brightness_pct_     = 100u;
    uint8_t applied_eff_brightness_  = 100u;

    lv_timer_t* drain_timer_   = nullptr;
    lv_timer_t* clock_timer_   = nullptr;
    lv_timer_t* toast_timer_   = nullptr;
    lv_timer_t* overlay_timer_ = nullptr;

    // Persistent LVGL chrome & container handles (Core 1 only)
    lv_obj_t* root_scr_            = nullptr;
    lv_obj_t* chrome_bar_          = nullptr;
    lv_obj_t* status_pill_         = nullptr;
    lv_obj_t* status_label_        = nullptr;
    lv_obj_t* tab_strip_           = nullptr;
    lv_obj_t* chrome_clock_lbl_    = nullptr;
    lv_obj_t* chrome_dim_pill_     = nullptr;
    lv_obj_t* chrome_dim_lbl_      = nullptr;
    lv_obj_t* chrome_power_pill_   = nullptr;
    lv_obj_t* chrome_power_lbl_    = nullptr;
    lv_obj_t* dim_scrim_           = nullptr;
    lv_obj_t* overlay_backdrop_    = nullptr;
    lv_obj_t* standby_panel_       = nullptr;
    lv_obj_t* standby_devid_label_ = nullptr;
    lv_obj_t* standby_touch_label_ = nullptr;
    lv_obj_t* grid_panel_          = nullptr;
    lv_obj_t* toast_pill_          = nullptr;
    lv_obj_t* toast_label_         = nullptr;

    // Active rendered scene state (Core 1 only)
    uint64_t rendered_rev_        = 0;
    uint8_t active_tab_index_     = 0;
    int8_t pending_tab_switch_    = -1;
    std::optional<uint8_t> last_scene_startup_tab_;
    size_t rendered_widget_count_  = 0;
    size_t rendered_subnode_count_ = 0;
    std::array<RenderedWidget, kMaxWidgetsPerTab> rendered_widgets_{};
    std::array<WidgetEventCtx, kMaxWidgetsPerTab> widget_ctxs_{};
    std::array<RenderedSubNode, kMaxCompositeNodesPerTab> rendered_subnodes_{};
    std::array<SubNodeEventCtx, kMaxCompositeNodesPerTab> subnode_ctxs_{};
    std::array<TabButtonCtx, kMaxTabsPerScene> tab_ctxs_{};
    std::array<lv_obj_t*, kMaxTabsPerScene> tab_btns_{};
    size_t tab_btn_count_         = 0;

    // Active selectable picker modal state (Core 1 only, zero heap allocation)
    FixedString<kMaxOverlayIdLen> overlay_id_{};
    std::array<OverlayRowCtx, kMaxOverlayItems> overlay_rows_{};
    bool overlay_active_                = false;
    bool pending_local_overlay_dismiss_ = false;

    // Deferred unpin queue (prevents ever blocking Core 1 with portMAX_DELAY if asset_mutex_ is busy)
    std::array<uint8_t, kMaxWidgetsPerTab + kMaxCompositeNodesPerTab> deferred_unpins_{};
    size_t deferred_unpin_count_  = 0;

    // Clock & standby status (Core 1 only)
    bool has_utc_sync_           = false;
    bool has_hub_clock_text_     = false;
    uint64_t synced_utc_secs_    = 0;
    uint64_t synced_mono_ms_     = 0;
    uint64_t last_utc_clock_min_ = UINT64_MAX;
    uint32_t standby_tap_count_  = 0;
    FixedString<kMaxDeviceIdLen> device_id_{};

    std::atomic<uint64_t> last_touch_ms_{0};
    bool initialized_ = false;
};

}  // namespace openplaten::ui
