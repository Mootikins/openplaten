#pragma once

// ============================================================================
// Active Board Profile Selector
//
// Default: Waveshare ESP32-S3-Touch-LCD-5B (1024x600) — matches physical DeskOS
//          PCB QC sticker. Override with:
//            -DOPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600=1  -> 1024x600 LCD-7B (CH32V003)
//            -DOPENPLATEN_BOARD_WAVESHARE_LCD5_1024X600=0   -> 800x480 LCD-5 Rev 1.2
// ============================================================================

#ifndef OPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600
#define OPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600 0
#endif

#ifndef OPENPLATEN_BOARD_WAVESHARE_LCD5_1024X600
#define OPENPLATEN_BOARD_WAVESHARE_LCD5_1024X600 1
#endif

#if OPENPLATEN_BOARD_WAVESHARE_LCD7B_1024X600
#include "waveshare_lcd7b_1024x600.hpp"
namespace openplaten::board {
namespace active = waveshare_lcd7b_1024x600;
}  // namespace openplaten::board
#elif OPENPLATEN_BOARD_WAVESHARE_LCD5_1024X600
#include "waveshare_lcd5b_1024x600.hpp"
namespace openplaten::board {
namespace active = waveshare_lcd5b_1024x600;
}  // namespace openplaten::board
#else
#include "waveshare_lcd5_r12.hpp"
namespace openplaten::board {
namespace active = waveshare_lcd5_r12;
}  // namespace openplaten::board
#endif
