#pragma once

// ============================================================================
// Active Board Profile Selector
//
// Default: Waveshare ESP32-S3-Touch-LCD-5B (1024x600) — matches physical DeskOS
//          PCB QC sticker. Override with -DCYD_BOARD_WAVESHARE_LCD5_1024X600=0
//          to select the 800x480 LCD-5 Rev 1.2 profile.
// ============================================================================

#ifndef CYD_BOARD_WAVESHARE_LCD5_1024X600
#define CYD_BOARD_WAVESHARE_LCD5_1024X600 1
#endif

#if CYD_BOARD_WAVESHARE_LCD5_1024X600
#include "waveshare_lcd5b_1024x600.hpp"
namespace cyd::board {
namespace active = waveshare_lcd5b_1024x600;
}  // namespace cyd::board
#else
#include "waveshare_lcd5_r12.hpp"
namespace cyd::board {
namespace active = waveshare_lcd5_r12;
}  // namespace cyd::board
#endif
