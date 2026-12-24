idf_component_register(
    SRCS
        "main.cpp"
        "hal/io_expander.cpp"
        "hal/power_telemetry.cpp"
        "hal/display_rgb.cpp"
        "hal/touch_gt911.cpp"
        "ui/lvgl_scene.cpp"
    INCLUDE_DIRS
        "."
        "../boards"
    REQUIRES
        cyd_protocol
        esp_driver_i2c
        esp_driver_gpio
        esp_driver_usb_serial_jtag
        esp_lcd
        esp_wifi
        nvs_flash
        app_update
        esp_timer
        esp_psram
        soc
        espressif__esp_lvgl_port
        espressif__esp_lcd_touch
        espressif__esp_lcd_touch_gt911
        lvgl__lvgl
)

target_compile_features(${COMPONENT_LIB} PRIVATE cxx_std_20)
target_compile_options(${COMPONENT_LIB} PRIVATE
    -fno-exceptions
    -fno-rtti
    -Wall
    -Wextra
)
