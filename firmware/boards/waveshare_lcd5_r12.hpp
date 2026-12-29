#pragma once

// ============================================================================
// Waveshare ESP32-S3-Touch-LCD-5 (Rev 1.2) Board Reference Profile
//
// STATUS: REFERENCE PROFILE PENDING PHASE 0A HARDWARE VERIFICATION
//
// IMPORTANT VERIFICATION NOTES (see docs/ARCHITECTURE.md Section 3.1):
//   1. DeskOS enclosure / PCB revisions may differ on expander IC (CH422G vs
//      CH32V003 helper MCU) and auxiliary lines. Verify via Phase 0A probe
//      before locking this profile.
//   2. DO NOT assume EXIO5 = USB_SEL. Waveshare's published LCD-5 interface
//      table maps EXIO0 = DI0 and EXIO5 = DI1 (USB_SEL is on sibling boards).
//   3. All I2C devices share ONE IDF 5.5 driver/i2c_master.h bus on GPIO8/9.
//      Never mix legacy driver/i2c.h.
//   4. CH422G responds across 0x20..0x3F. Never blind write-probe that range,
//      and never attach a fuel gauge in 0x20..0x3F (avoid MAX17048 @ 0x36;
//      use LC709203F @ 0x0B or BQ27441 @ 0x55 if adding an external gauge).
//   5. Never blind-probe ADC1 pins: GPIO1..10 are bound to RGB / I2C / touch.
// ============================================================================

#include <cstddef>
#include <cstdint>

namespace openplaten::board::waveshare_lcd5_r12 {

inline constexpr const char* kBoardName         = "waveshare_lcd5_r12_800x480";
inline constexpr bool kHardwareVerifiedPhase0A  = false;  // Flip to true after Phase 0A bench sign-off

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
// Address Latch Sequence:
//   1. Configure GPIO4 (TP_IRQ) as push-pull output: LOW for 0x5D (or HIGH for 0x14).
//   2. Drive EXIO1 (TP_RST) LOW for >= 10 ms.
//   3. Drive EXIO1 (TP_RST) HIGH while holding GPIO4 steady for >= 5 ms.
//   4. Wait >= 50 ms for GT911 boot, then reconfigure GPIO4 as input (floating/interrupt).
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

// --- ST7262 800x480 16-bit Parallel RGB565 Panel ---
inline constexpr uint16_t kLcdHRes          = 800u;
inline constexpr uint16_t kLcdVRes          = 480u;
inline constexpr size_t   kLcdBitsPerPixel  = 16u;
inline constexpr size_t   kSingleFbBytes    =
    static_cast<size_t>(kLcdHRes) * static_cast<size_t>(kLcdVRes) * (kLcdBitsPerPixel / 8u);
inline constexpr size_t   kDoubleFbBytes    = kSingleFbBytes * 2u;

// PCLK Options (see ARCHITECTURE.md Section 3.3):
//   12 MHz -> ~29.3 Hz (~22.5 MB/s PSRAM read BW, 1.37 ms / 20-line refill)
//   14 MHz -> ~34.1 Hz (~26.2 MB/s PSRAM read BW, 1.17 ms / 20-line refill)
inline constexpr uint32_t kLcdPclkConservativeHz = 12'000'000u;
inline constexpr uint32_t kLcdPclkNominalHz      = 14'000'000u;
inline constexpr uint32_t kLcdPclkDefaultHz      = kLcdPclkNominalHz;

// Reference ST7262 Porch Timings
inline constexpr uint32_t kLcdHsyncPulseWidth = 4u;
inline constexpr uint32_t kLcdHsyncBackPorch  = 8u;
inline constexpr uint32_t kLcdHsyncFrontPorch = 8u;
inline constexpr uint32_t kLcdVsyncPulseWidth = 4u;
inline constexpr uint32_t kLcdVsyncBackPorch  = 8u;
inline constexpr uint32_t kLcdVsyncFrontPorch = 8u;
inline constexpr bool     kLcdPclkActiveNeg   = true;

// Internal SRAM Bounce Buffer: 800 * 20 px = 16,000 px * 2B = 32,000 B per buffer
// (2 buffers = ~62.5 KiB internal DMA SRAM, allocated BEFORE Wi-Fi init!)
inline constexpr size_t   kBounceBufferLines      = 20u;
inline constexpr size_t   kBounceBufferSizePx     = static_cast<size_t>(kLcdHRes) * kBounceBufferLines;
inline constexpr size_t   kBounceBufferTotalBytes = kBounceBufferSizePx * (kLcdBitsPerPixel / 8u) * 2u;

static_assert(kLcdVRes % kBounceBufferLines == 0u &&
                  (kLcdVRes / kBounceBufferLines) % 2u == 0u,
              "ESP-IDF RGB bounce buffer requires v_res divisible by lines with even buffer count");

// RGB Control Pins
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

// Core Pinning (see ARCHITECTURE.md Section 3.3)
inline constexpr int kCoreNetworkUsb = 0;  // Core 0: Wi-Fi, WSS, USB-Serial-JTAG transport
inline constexpr int kCoreDisplayUi  = 1;  // Core 1: RGB Panel init/ISR + LVGL exclusively

}  // namespace openplaten::board::waveshare_lcd5_r12
