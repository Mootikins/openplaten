#pragma once

// ============================================================================
// Waveshare ESP32-S3-Touch-LCD-7B (1024x600) Board Profile
//
// STATUS: HARDWARE VERIFIED ON PHYSICAL WAVESHARE ESP32-S3-TOUCH-LCD-7B
//   - I2C (GPIO8/9): CH32V003 I2C coprocessor @ 0x24 (mode/output/input/PWM/ADC),
//     GT911 @ 0x5D (alt 0x14, TP_IRQ=GPIO4). Note: CH32V003 stock firmware
//     requires >=16 ms between I2C writes (Waveshare Issue #8).
//   - Hardware backlight PWM via CH32V003 register 0x05 (active-low/inverted,
//     raw_pct clamped <= 97 so backlight does not glitch off while enabled).
//   - Onboard battery ADC via CH32V003 register 0x06 (10-bit, 3.3V ref, 3:1
//     voltage divider -> voltage_mv = (raw10 * 9900) / 1023).
//   - EXIO5 is USB_SEL (0 = native USB on GPIO19/20, 1 = CAN). Startup MUST
//     drive EXIO5 = 0!
//   - EXIO6 is LCD_VDD_EN (VCOM voltage enable). Startup MUST drive EXIO6 = 1!
//   - RGB 1024x600 @ 30 MHz default PCLK (~32.75 Hz, matching Waveshare 7B
//     06_LCD / 16_LVGL_UI / Issue #4 with 120 MHz OPI PSRAM), 15-line bounce
//     (30 KiB x2 internal DMA).
//     Total clocks/frame = (1024 + 162 + 152 + 48) * (600 + 45 + 13 + 3)
//                        = 1386 * 661 = 916,146
//     16 MHz -> 17.46 Hz (57.26 ms/frame)
//     20 MHz -> 21.83 Hz (45.81 ms/frame)
//     24 MHz -> 26.20 Hz (38.17 ms/frame)
//     30 MHz -> 32.75 Hz (30.54 ms/frame)
// ============================================================================

#include <cstddef>
#include <cstdint>

namespace openplaten::board::waveshare_lcd7b_1024x600 {

inline constexpr const char* kBoardName         = "waveshare_lcd7b_1024x600";
inline constexpr bool kHardwareVerifiedPhase0A  = true;

// --- Board Hardware Capabilities ---
inline constexpr bool kUsesCh32v003Expander     = true;
inline constexpr bool kHasHardwareBacklightPwm  = true;
inline constexpr bool kHasCh32v003BatteryAdc    = true;

// --- Shared I2C Bus (IDF 5.5 driver/i2c_master.h ONLY) ---
inline constexpr int      kI2cPort              = 0;
inline constexpr int      kPinI2cSda            = 8;   // GPIO8
inline constexpr int      kPinI2cScl            = 9;   // GPIO9
inline constexpr uint32_t kI2cClockHz           = 400'000u;
inline constexpr uint32_t kI2cProbeClockHz      = 100'000u;
inline constexpr int      kI2cTimeoutMs         = 50;

// --- I2C Peripheral Addresses ---
inline constexpr uint8_t  kAddrCh32v003         = 0x24u;  // CH32V003 I2C I/O + PWM + ADC coprocessor
inline constexpr uint8_t  kAddrPcf85063Rtc      = 0x51u;  // PCF85063 UTC RTC
inline constexpr uint8_t  kAddrGt911Primary     = 0x5Du;  // GT911 when GPIO4 = LOW during TP_RST rise
inline constexpr uint8_t  kAddrGt911Alt         = 0x14u;  // GT911 when GPIO4 = HIGH during TP_RST rise

// Optional external I2C battery fuel gauge addresses
inline constexpr uint8_t  kAddrLc709203f        = 0x0Bu;
inline constexpr uint8_t  kAddrBq27441          = 0x55u;

// --- CH32V003 Register Map (@ 0x24) ---
inline constexpr uint8_t  kRegMode              = 0x02u;  // Bitmask: 1 = output (write 0xFF)
inline constexpr uint8_t  kRegOutput            = 0x03u;  // Bitmask output latch
inline constexpr uint8_t  kRegInput             = 0x04u;  // Bitmask input state
inline constexpr uint8_t  kRegPwm               = 0x05u;  // Active-low backlight PWM duty (0=100%, 255=0%)
inline constexpr uint8_t  kRegAdc               = 0x06u;  // 2-byte LE 10-bit ADC (3.3V ref, 3:1 divider)

// --- CH32V003 EXIO Lines ---
inline constexpr uint8_t  kExioTpRst            = 1u;  // GT911 Reset (active-low)
inline constexpr uint8_t  kExioLcdBl            = 2u;  // Backlight enable (1 = ON, 0 = OFF)
inline constexpr uint8_t  kExioLcdRst           = 3u;  // LCD Reset (active-low)
inline constexpr uint8_t  kExioSdCs             = 4u;  // microSD SPI CS (active-low; keep 1 = deselected)
inline constexpr uint8_t  kExioUsbSel           = 5u;  // 0 = USB (GPIO19/20), 1 = CAN (MUST drive 0!)
inline constexpr uint8_t  kExioLcdVddEn         = 6u;  // LCD_VDD_EN / VCOM power rail enable (MUST drive 1!)

// --- GT911 Capacitive Touch ---
inline constexpr int      kPinTpIrq             = 4;   // GPIO4
inline constexpr uint32_t kGt911RstLowMs        = 15u;
inline constexpr uint32_t kGt911LatchHoldMs     = 10u;
inline constexpr uint32_t kGt911BootWaitMs      = 55u;

// --- Native USB-Serial-JTAG & CAN ---
inline constexpr int      kPinUsbDn             = 19;  // GPIO19 (connected when EXIO5 USB_SEL = 0)
inline constexpr int      kPinUsbDp             = 20;  // GPIO20 (connected when EXIO5 USB_SEL = 0)
inline constexpr int      kPinCanTx             = 15;  // GPIO15
inline constexpr int      kPinCanRx             = 16;  // GPIO16

// --- microSD SPI Bus (CS via CH32V003 EXIO4) ---
inline constexpr int      kPinSdMosi            = 11;  // GPIO11
inline constexpr int      kPinSdSck             = 12;  // GPIO12
inline constexpr int      kPinSdMiso            = 13;  // GPIO13

// --- 1024x600 16-bit Parallel RGB565 Panel (Waveshare LCD-7B) ---
inline constexpr uint16_t kLcdHRes              = 1024u;
inline constexpr uint16_t kLcdVRes              = 600u;
inline constexpr size_t   kLcdBitsPerPixel      = 16u;

// Framebuffer memory footprint (PSRAM)
inline constexpr size_t   kSingleFbBytes        =
    static_cast<size_t>(kLcdHRes) * static_cast<size_t>(kLcdVRes) * (kLcdBitsPerPixel / 8u);
inline constexpr size_t   kDoubleFbBytes        = kSingleFbBytes * 2u;  // 2,457,600 B (~2.34 MiB)

// PCLK Options for 1024x600 (7B porch timings: 1386 * 661 = 916,146 clocks/frame):
//   16 MHz -> 17.46 Hz (57.26 ms/frame, conservative baseline)
//   20 MHz -> 21.83 Hz (45.81 ms/frame, 80 MHz PSRAM fallback)
//   30 MHz -> 32.75 Hz (30.54 ms/frame, default with 120 MHz PSRAM — eliminates 21.8 Hz flicker)
inline constexpr uint32_t kLcdPclkConservativeHz = 16'000'000u;
inline constexpr uint32_t kLcdPclkSnappyHz       = 20'000'000u;
inline constexpr uint32_t kLcdPclkNominalHz      = 30'000'000u;
inline constexpr uint32_t kLcdPclkDefaultHz      = kLcdPclkNominalHz;

// Exact Waveshare 7B porch timings (rgb_lcd_port.c)
inline constexpr uint32_t kLcdHsyncPulseWidth    = 162u;
inline constexpr uint32_t kLcdHsyncBackPorch     = 152u;
inline constexpr uint32_t kLcdHsyncFrontPorch    = 48u;
inline constexpr uint32_t kLcdVsyncPulseWidth    = 45u;
inline constexpr uint32_t kLcdVsyncBackPorch     = 13u;
inline constexpr uint32_t kLcdVsyncFrontPorch    = 3u;
inline constexpr bool     kLcdPclkActiveNeg      = true;

// Internal SRAM Bounce Buffer: 1024 * 15 px = 15,360 px * 2 B = 30,720 B (30 KiB) per buffer
// (2 bounce buffers = 60 KiB internal DMA SRAM, allocated BEFORE Wi-Fi init!)
// 600 / 15 = 40 bounce buffers/frame (divisible & even).
inline constexpr size_t   kBounceBufferLines      = 15u;
inline constexpr size_t   kBounceBufferSizePx     = static_cast<size_t>(kLcdHRes) * kBounceBufferLines;
inline constexpr size_t   kBounceBufferTotalBytes = kBounceBufferSizePx * (kLcdBitsPerPixel / 8u) * 2u;

static_assert(kLcdVRes % kBounceBufferLines == 0u &&
                  (kLcdVRes / kBounceBufferLines) % 2u == 0u,
              "ESP-IDF RGB bounce buffer requires v_res divisible by lines with even buffer count");

inline constexpr bool     kRecommendPhase0BPartialVsDirectBenchmark = true;

// RGB Control Pins
inline constexpr int      kPinLcdDe             = 5;   // GPIO5
inline constexpr int      kPinLcdVsync          = 3;   // GPIO3
inline constexpr int      kPinLcdHsync          = 46;  // GPIO46
inline constexpr int      kPinLcdPclk           = 7;   // GPIO7
inline constexpr int      kPinLcdDisp           = -1;  // Managed via CH32V003 EXIO2/EXIO3

// RGB565 16-bit Data Bus (D0..D15: B3..B7, G2..G7, R3..R7)
inline constexpr int kLcdDataPins[16] = {
    14,  // D0  (B3)
    38,  // D1  (B4)
    18,  // D2  (B5)
    17,  // D3  (B6)
    10,  // D4  (B7)
    39,  // D5  (G2)
    0,   // D6  (G3)
    45,  // D7  (G4)
    48,  // D8  (G5)
    47,  // D9  (G6)
    21,  // D10 (G7)
    1,   // D11 (R3)
    2,   // D12 (R4)
    42,  // D13 (R5)
    41,  // D14 (R6)
    40,  // D15 (R7)
};

// Core Pinning (ARCHITECTURE.md Section 3.3)
inline constexpr int kCoreNetworkUsb = 0;  // Core 0: Wi-Fi, WSS, USB-Serial-JTAG transport
inline constexpr int kCoreDisplayUi  = 1;  // Core 1: RGB Panel init/ISR + LVGL exclusively

}  // namespace openplaten::board::waveshare_lcd7b_1024x600
