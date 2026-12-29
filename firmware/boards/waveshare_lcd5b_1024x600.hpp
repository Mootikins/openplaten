#pragma once

// ============================================================================
// Waveshare ESP32-S3-Touch-LCD-5B (1024x600) Board Reference Profile
//
// STATUS: PHASE 0A BENCH-VERIFIED ON PHYSICAL DESKOS UNIT (2026-12-24)
//   - Chip: ESP32-S3 QFN56 rev v0.2, 8 MiB OPI PSRAM, 16 MiB Flash
//   - I2C (GPIO8/9): CH422G (WR_SET=0x01, WR_IO=0x1A), PCF85063 @ 0x51,
//     GT911 @ 0x5D (ProductID="911?", FW=0x1060, Res=1024x600, TP_IRQ=GPIO4).
//     No external I2C fuel gauge present on stock DeskOS PCB.
//   - RGB 1024x600 @ 16 MHz PCLK, DIRECT 2-FB PSRAM, 15-line bounce (30 KiB x2):
//     18.33 Hz measured, 0 underruns across 1,650+ frames.
//   - Post-RGB + post-Wi-Fi-init + 1 MiB PSRAM asset pool + 2x scene arenas:
//     internal_free=206,391 B (largest_dma=100,352 B), psram_free=3,989,240 B.
//
// HARDWARE DISCOVERY NOTE:
//   Waveshare shares the same PCB silkscreen across the 800x480 LCD-5 and
//   1024x600 LCD-5B variants; the physical DeskOS PCB carries a QC sticker
//   marking the 1024x600 LCD-5B panel!
//
// MEMORY & PHASE 0B BENCHMARK NOTES (1024x600 RGB565):
//   - Single RGB565 framebuffer: 1024 * 600 * 2 = 1,228,800 B (~1.17 MiB PSRAM)
//   - Double RGB565 framebuffers: 2,457,600 B (~2.34 MiB PSRAM)
//   - Bounce buffer: 1024 * 15 px = 15,360 px * 2 B = 30,720 B (30 KiB) per buffer
//     (2 buffers = 60 KiB internal DMA SRAM; 600 / 15 = 40 buffers/frame, even!)
//   - Phase 0B MUST benchmark PARTIAL (1-FB, ~1.17 MiB PSRAM) vs DIRECT
//     (2-FB, ~2.34 MiB PSRAM) alongside CONFIG_SPIRAM_XIP_FROM_PSRAM (~2-3 MiB)
//     to confirm comfortable 8 MiB PSRAM headroom.
//
// IMPORTANT VERIFICATION NOTES:
//   1. DO NOT assume EXIO5 = USB_SEL (published table: EXIO0 = DI0, EXIO5 = DI1).
//   2. All I2C devices share ONE IDF 5.5 driver/i2c_master.h bus on GPIO8/9.
//   3. CH422G responds across 0x20..0x3F; never blind-probe that range and
//      avoid MAX17048 @ 0x36 (use LC709203F @ 0x0B or BQ27441 @ 0x55).
// ============================================================================

#include <cstddef>
#include <cstdint>

namespace openplaten::board::waveshare_lcd5b_1024x600 {

inline constexpr const char* kBoardName         = "waveshare_lcd5b_1024x600";
inline constexpr bool kHardwareVerifiedPhase0A  = true;   // Bench-verified on DeskOS LCD-5B 2026-12-24

// --- Board Hardware Capabilities ---
inline constexpr bool kUsesCh32v003Expander     = false;
inline constexpr bool kHasHardwareBacklightPwm  = false;
inline constexpr bool kHasCh32v003BatteryAdc    = false;

// --- Shared I2C Bus (IDF 5.5 driver/i2c_master.h ONLY) ---
inline constexpr int      kI2cPort          = 0;
inline constexpr int      kPinI2cSda        = 8;   // GPIO8
inline constexpr int      kPinI2cScl        = 9;   // GPIO9
inline constexpr uint32_t kI2cClockHz       = 400'000u;
inline constexpr uint32_t kI2cProbeClockHz  = 100'000u;
inline constexpr int      kI2cTimeoutMs     = 50;

// --- I2C Peripheral Addresses ---
inline constexpr uint8_t  kAddrCh422gWrSet  = 0x24u;  // CH422G mode register
inline constexpr uint8_t  kAddrCh422gWrIo   = 0x38u;  // CH422G IO0..IO7 output register
inline constexpr uint8_t  kAddrPcf85063Rtc  = 0x51u;  // PCF85063 UTC RTC
inline constexpr uint8_t  kAddrGt911Primary = 0x5Du;  // GT911 when GPIO4 = LOW during TP_RST rise
inline constexpr uint8_t  kAddrGt911Alt     = 0x14u;  // GT911 when GPIO4 = HIGH during TP_RST rise

// Optional external I2C battery fuel gauge addresses (safe, outside CH422G 0x20..0x3F)
inline constexpr uint8_t  kAddrLc709203f    = 0x0Bu;
inline constexpr uint8_t  kAddrBq27441      = 0x55u;

// --- CH422G Expander Lines (Pending Phase 0A Verification) ---
// EXIO0 = DI0, EXIO5 = DI1 on published LCD-5 table (do NOT assume EXIO5 = USB_SEL!)
inline constexpr uint8_t  kExioDi0          = 0u;
inline constexpr uint8_t  kExioTpRst        = 1u;  // GT911 Reset (active-low)
inline constexpr uint8_t  kExioLcdBl        = 2u;  // Backlight enable (binary ON/OFF)
inline constexpr uint8_t  kExioLcdRst       = 3u;  // LCD Reset (active-low)
inline constexpr uint8_t  kExioSdCs         = 4u;  // microSD SPI CS (active-low)
inline constexpr uint8_t  kExioDi1          = 5u;

// --- GT911 Capacitive Touch ---
inline constexpr int      kPinTpIrq         = 4;   // GPIO4
inline constexpr uint32_t kGt911RstLowMs    = 15u;
inline constexpr uint32_t kGt911LatchHoldMs = 10u;
inline constexpr uint32_t kGt911BootWaitMs  = 55u;

// --- Native USB-Serial-JTAG & CAN (Published LCD-5 Table) ---
inline constexpr int      kPinUsbDn         = 19;  // GPIO19
inline constexpr int      kPinUsbDp         = 20;  // GPIO20
inline constexpr int      kPinCanTx         = 15;  // GPIO15
inline constexpr int      kPinCanRx         = 16;  // GPIO16

// --- microSD SPI Bus (CS via CH422G EXIO4) ---
inline constexpr int      kPinSdMosi        = 11;  // GPIO11
inline constexpr int      kPinSdSck         = 12;  // GPIO12
inline constexpr int      kPinSdMiso        = 13;  // GPIO13

// --- 1024x600 16-bit Parallel RGB565 Panel (Waveshare LCD-5B: EK9716+EK73002 / ST7262) ---
inline constexpr uint16_t kLcdHRes          = 1024u;
inline constexpr uint16_t kLcdVRes          = 600u;
inline constexpr size_t   kLcdBitsPerPixel  = 16u;

// Framebuffer memory footprint (PSRAM)
inline constexpr size_t   kSingleFbBytes    =
    static_cast<size_t>(kLcdHRes) * static_cast<size_t>(kLcdVRes) * (kLcdBitsPerPixel / 8u);
inline constexpr size_t   kDoubleFbBytes    = kSingleFbBytes * 2u;  // 2,457,600 B (~2.34 MiB)

// PCLK Options for 1024x600 (verify porch stability & PSRAM bandwidth in Phase 0B):
//   Total clocks/frame = (1024 + 10 + 160 + 160) * (600 + 10 + 23 + 12) = 1354 * 645 = 873,330
//   16 MHz -> 18.32 Hz (54.58 ms/frame, conservative Phase 0B baseline)
//   20 MHz -> 22.90 Hz (43.67 ms/frame, snappy interactive default with ample PSRAM DMA headroom)
//   21 MHz -> 24.05 Hz (41.59 ms/frame)
inline constexpr uint32_t kLcdPclkConservativeHz = 16'000'000u;
inline constexpr uint32_t kLcdPclkSnappyHz       = 20'000'000u;
inline constexpr uint32_t kLcdPclkNominalHz      = 21'000'000u;
inline constexpr uint32_t kLcdPclkDefaultHz      = kLcdPclkSnappyHz;

// Reference Waveshare LCD-5B (1024x600) Porch Timings (EK9716+EK73002 typical)
inline constexpr uint32_t kLcdHsyncPulseWidth = 10u;
inline constexpr uint32_t kLcdHsyncBackPorch  = 160u;
inline constexpr uint32_t kLcdHsyncFrontPorch = 160u;
inline constexpr uint32_t kLcdVsyncPulseWidth = 10u;
inline constexpr uint32_t kLcdVsyncBackPorch  = 23u;
inline constexpr uint32_t kLcdVsyncFrontPorch = 12u;
inline constexpr bool     kLcdPclkActiveNeg   = true;

// Internal SRAM Bounce Buffer: 1024 * 15 px = 15,360 px * 2 B = 30,720 B (30 KiB) per buffer
// (2 bounce buffers = 60 KiB internal DMA SRAM, allocated BEFORE Wi-Fi init!)
// ESP-IDF esp_lcd_new_rgb_panel requires:
//   (v_res % bounce_lines == 0) AND ((v_res / bounce_lines) % 2 == 0)
//   600 / 15 = 40 bounce buffers/frame (divisible & even).
inline constexpr size_t   kBounceBufferLines        = 15u;
inline constexpr size_t   kBounceBufferSizePx       = static_cast<size_t>(kLcdHRes) * kBounceBufferLines;
inline constexpr size_t   kBounceBufferTotalBytes   = kBounceBufferSizePx * (kLcdBitsPerPixel / 8u) * 2u;

static_assert(kLcdVRes % kBounceBufferLines == 0u &&
                  (kLcdVRes / kBounceBufferLines) % 2u == 0u,
              "ESP-IDF RGB bounce buffer requires v_res divisible by lines with even buffer count");

// Phase 0B note: benchmark PARTIAL (1-FB) vs DIRECT (2-FB) on 1024x600; default DIRECT=1 unless overridden.
inline constexpr bool     kRecommendPhase0BPartialVsDirectBenchmark = true;

// RGB Control Pins (shared PCB silkscreen with LCD-5 Rev 1.2)
inline constexpr int      kPinLcdDe         = 5;   // GPIO5
inline constexpr int      kPinLcdVsync      = 3;   // GPIO3
inline constexpr int      kPinLcdHsync      = 46;  // GPIO46
inline constexpr int      kPinLcdPclk       = 7;   // GPIO7
inline constexpr int      kPinLcdDisp       = -1;  // Managed via CH422G EXIO2/EXIO3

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

}  // namespace openplaten::board::waveshare_lcd5b_1024x600
