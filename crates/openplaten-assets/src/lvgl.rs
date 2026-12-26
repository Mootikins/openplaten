//! LVGL v9.3 native binary image format encoder and header parser.
//!
//! Targets the exact 12-byte little-endian `lv_image_header_t` layout from LVGL v9.3
//! (`src/draw/lv_image_dsc.h` and `src/misc/lv_color.h`):
//!
//! | Byte Offset | Field        | Type  | Value / Notes |
//! |-------------|--------------|-------|---------------|
//! | `0`         | `magic`      | `u8`  | `0x19` (`LV_IMAGE_HEADER_MAGIC`) |
//! | `1`         | `cf`         | `u8`  | `0x12` (`RGB565`) or `0x14` (`RGB565A8`) |
//! | `2..4`      | `flags`      | `u16` | Little-endian bitfield (`0` for uncompressed raw) |
//! | `4..6`      | `w`          | `u16` | Image width in pixels (LE) |
//! | `6..8`      | `h`          | `u16` | Image height in pixels (LE) |
//! | `8..10`     | `stride`     | `u16` | RGB565 row stride in bytes (LE, aligned to `stride_align`) |
//! | `10..12`    | `reserved_2` | `u16` | Reserved (`0`, LE) |
//!
//! ## Planar `RGB565A8` Layout (LVGL v9.3)
//!
//! Per LVGL v9.3 `lv_draw_sw_img.c` and `scripts/LVGLImage.py`, `LV_COLOR_FORMAT_RGB565A8`
//! is **planar**, not interleaved:
//! 1. Immediately after the 12-byte header comes the RGB565 color plane:
//!    `h * rgb565_stride` bytes, where `rgb565_stride = align_up(w * 2, stride_align)`
//!    and each pixel is little-endian `RRRRR_GGGGGG_BBBBB`.
//! 2. Immediately after the RGB565 color plane (at offset `12 + h * rgb565_stride`) comes
//!    the 8-bit alpha plane: `h * alpha_stride` bytes, where `alpha_stride = rgb565_stride / 2`
//!    (matching LVGL's `mask_stride = src_stride / 2`).
//! 3. All row-padding bytes beyond `w * 2` (RGB565 plane) and `w` (A8 plane) are zeroed.
//!
//! ## Stride Alignment
//!
//! `DEFAULT_STRIDE_ALIGN` is `1` (matching LVGL's default `LV_DRAW_BUF_STRIDE_ALIGN = 1`).
//! Callers targeting aligned DMA or cache-line draw buffers may pass any power of two up to
//! `MAX_STRIDE_ALIGN` (e.g. `4` or `64`); the exact computed `stride` is always written into
//! the 12-byte header.

use openplaten_protocol::AssetFormat;

use crate::AssetError;

/// Exact byte length of LVGL v9.3 `lv_image_header_t`.
pub const LVGL_IMAGE_HEADER_SIZE: usize = 12;

/// LVGL v9.3 `LV_IMAGE_HEADER_MAGIC`.
pub const LVGL_IMAGE_HEADER_MAGIC: u8 = 0x19;

/// LVGL v9.3 `LV_COLOR_FORMAT_RGB565`.
pub const LVGL_COLOR_FORMAT_RGB565: u8 = 0x12;

/// LVGL v9.3 `LV_COLOR_FORMAT_RGB565A8` (planar RGB565 followed by A8).
pub const LVGL_COLOR_FORMAT_RGB565A8: u8 = 0x14;

/// Default row stride alignment in bytes (matches LVGL default `LV_DRAW_BUF_STRIDE_ALIGN = 1`).
pub const DEFAULT_STRIDE_ALIGN: u16 = 1;

/// Maximum supported power-of-two row stride alignment in bytes (e.g., 64-byte cache line).
pub const MAX_STRIDE_ALIGN: u16 = 64;

/// Supported LVGL v9.3 color formats produced by this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LvglColorFormat {
    /// 16-bit little-endian RGB565 (`cf = 0x12`).
    Rgb565 = LVGL_COLOR_FORMAT_RGB565,
    /// Planar 16-bit little-endian RGB565 + 8-bit alpha (`cf = 0x14`).
    Rgb565a8 = LVGL_COLOR_FORMAT_RGB565A8,
}

impl LvglColorFormat {
    /// Wire byte value matching `lv_color_format_t`.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Decode from a raw `lv_color_format_t` byte.
    pub const fn from_u8(raw: u8) -> Result<Self, AssetError> {
        match raw {
            LVGL_COLOR_FORMAT_RGB565 => Ok(Self::Rgb565),
            LVGL_COLOR_FORMAT_RGB565A8 => Ok(Self::Rgb565a8),
            _ => Err(AssetError::InvalidLvglHeader("unsupported color format")),
        }
    }
}

impl TryFrom<AssetFormat> for LvglColorFormat {
    type Error = AssetError;

    fn try_from(value: AssetFormat) -> Result<Self, Self::Error> {
        match value {
            AssetFormat::Rgb565 => Ok(Self::Rgb565),
            AssetFormat::Rgb565a8 => Ok(Self::Rgb565a8),
            other @ (AssetFormat::Rgb565Lz4 | AssetFormat::Rgb565a8Lz4) => {
                Err(AssetError::UnsupportedFormat(other))
            }
        }
    }
}

impl From<LvglColorFormat> for AssetFormat {
    fn from(value: LvglColorFormat) -> Self {
        match value {
            LvglColorFormat::Rgb565 => Self::Rgb565,
            LvglColorFormat::Rgb565a8 => Self::Rgb565a8,
        }
    }
}

/// Decoded LVGL v9.3 `lv_image_header_t` (12 bytes little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LvglImageHeader {
    /// Magic byte (`0x19`).
    pub magic: u8,
    /// LVGL color format byte (`0x12` = `RGB565`, `0x14` = `RGB565A8`).
    pub cf: u8,
    /// Image flags (`0` for uncompressed raw buffers).
    pub flags: u16,
    /// Width in pixels.
    pub w: u16,
    /// Height in pixels.
    pub h: u16,
    /// Row stride of the RGB565 plane in bytes.
    pub stride: u16,
    /// Reserved field (must be `0`).
    pub reserved_2: u16,
}

impl LvglImageHeader {
    /// Construct a valid header for the given color format, dimensions, and row stride.
    #[must_use]
    pub const fn new(cf: LvglColorFormat, w: u16, h: u16, stride: u16) -> Self {
        Self {
            magic: LVGL_IMAGE_HEADER_MAGIC,
            cf: cf.to_u8(),
            flags: 0,
            w,
            h,
            stride,
            reserved_2: 0,
        }
    }

    /// Serialize this header into its exact 12-byte little-endian LVGL v9.3 representation.
    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; LVGL_IMAGE_HEADER_SIZE] {
        let flags = self.flags.to_le_bytes();
        let w = self.w.to_le_bytes();
        let h = self.h.to_le_bytes();
        let stride = self.stride.to_le_bytes();
        let reserved_2 = self.reserved_2.to_le_bytes();

        [
            self.magic,
            self.cf,
            flags[0],
            flags[1],
            w[0],
            w[1],
            h[0],
            h[1],
            stride[0],
            stride[1],
            reserved_2[0],
            reserved_2[1],
        ]
    }

    /// Return the parsed [`LvglColorFormat`].
    pub const fn color_format(self) -> Result<LvglColorFormat, AssetError> {
        LvglColorFormat::from_u8(self.cf)
    }

    /// Compute the alpha-plane row stride in bytes for `RGB565A8` (`stride / 2`),
    /// or `None` for `RGB565`.
    pub const fn alpha_stride(self) -> Result<Option<u16>, AssetError> {
        match self.cf {
            LVGL_COLOR_FORMAT_RGB565 => Ok(None),
            LVGL_COLOR_FORMAT_RGB565A8 => Ok(Some(self.stride / 2)),
            _ => Err(AssetError::InvalidLvglHeader("unsupported color format")),
        }
    }

    /// Compute the expected pixel payload byte length (excluding the 12-byte header).
    pub fn expected_pixel_bytes(self) -> Result<usize, AssetError> {
        let cf = self.color_format()?;
        let rgb_bytes = usize::from(self.h)
            .checked_mul(usize::from(self.stride))
            .ok_or(AssetError::SizeOverflow)?;
        match cf {
            LvglColorFormat::Rgb565 => Ok(rgb_bytes),
            LvglColorFormat::Rgb565a8 => {
                let alpha_bytes = usize::from(self.h)
                    .checked_mul(usize::from(self.stride / 2))
                    .ok_or(AssetError::SizeOverflow)?;
                rgb_bytes
                    .checked_add(alpha_bytes)
                    .ok_or(AssetError::SizeOverflow)
            }
        }
    }

    /// Compute the expected total binary size including the 12-byte header.
    pub fn expected_total_bytes(self) -> Result<usize, AssetError> {
        self.expected_pixel_bytes()?
            .checked_add(LVGL_IMAGE_HEADER_SIZE)
            .ok_or(AssetError::SizeOverflow)
    }
}

/// Validate `stride_align` and compute the aligned RGB565 row stride in bytes.
///
/// `stride_align` must be a power of two within `1..=MAX_STRIDE_ALIGN`. Because `width * 2`
/// is always even and every supported alignment is a power of two, the resulting stride is
/// guaranteed to be even (required for `RGB565A8` where `alpha_stride = stride / 2`).
pub fn compute_rgb565_stride(width: u16, stride_align: u16) -> Result<u16, AssetError> {
    if width == 0 {
        return Err(AssetError::InvalidTargetDimensions {
            width,
            height: 0,
            max_w: u16::MAX,
            max_h: u16::MAX,
        });
    }
    validate_stride_align(stride_align)?;

    let raw_row_bytes = u32::from(width) * 2;
    let align = u32::from(stride_align);
    let mask = align - 1;
    let aligned = raw_row_bytes
        .checked_add(mask)
        .map(|v| v & !mask)
        .ok_or(AssetError::SizeOverflow)?;

    u16::try_from(aligned).map_err(|_| AssetError::SizeOverflow)
}

/// Validate that `stride_align` is a power of two in `1..=MAX_STRIDE_ALIGN`.
pub const fn validate_stride_align(stride_align: u16) -> Result<(), AssetError> {
    if stride_align == 0 || stride_align > MAX_STRIDE_ALIGN || !stride_align.is_power_of_two() {
        return Err(AssetError::InvalidStrideAlign {
            align: stride_align,
            max: MAX_STRIDE_ALIGN,
        });
    }
    Ok(())
}

/// Blend an 8-bit color channel over opaque black (`0`) using straight alpha `0..=255`.
#[inline]
#[must_use]
pub const fn blend_over_black(channel: u8, alpha: u8) -> u8 {
    (((channel as u16) * (alpha as u16) + 127) / 255) as u8
}

/// Pack 8-bit `R, G, B` channels into a 16-bit RGB565 value (`RRRRR_GGGGGG_BBBBB`).
///
/// Pure colors:
/// - Red `(255, 0, 0)` → `0xF800` (LE: `[0x00, 0xF8]`)
/// - Green `(0, 255, 0)` → `0x07E0` (LE: `[0xE0, 0x07]`)
/// - Blue `(0, 0, 255)` → `0x001F` (LE: `[0x1F, 0x00]`)
/// - White `(255, 255, 255)` → `0xFFFF` (LE: `[0xFF, 0xFF]`)
/// - Black `(0, 0, 0)` → `0x0000` (LE: `[0x00, 0x00]`)
#[inline]
#[must_use]
pub const fn rgb888_to_rgb565(r: u8, g: u8, b: u8) -> u16 {
    (((r as u16) & 0xF8) << 8) | (((g as u16) & 0xFC) << 3) | ((b as u16) >> 3)
}

fn validate_rgba_input(rgba: &[u8], w: u16, h: u16) -> Result<(), AssetError> {
    if w == 0 || h == 0 {
        return Err(AssetError::InvalidTargetDimensions {
            width: w,
            height: h,
            max_w: u16::MAX,
            max_h: u16::MAX,
        });
    }
    let expected = usize::from(w)
        .checked_mul(usize::from(h))
        .and_then(|px| px.checked_mul(4))
        .ok_or(AssetError::SizeOverflow)?;
    if rgba.len() != expected {
        return Err(AssetError::InvalidRgbaBufferLen {
            actual: rgba.len(),
            expected,
            width: w,
            height: h,
        });
    }
    Ok(())
}

/// Encode straight RGBA8888 pixels into an LVGL v9.3 `RGB565` binary blob
/// (12-byte header + little-endian RGB565 rows padded to `stride_align`).
///
/// Semi-transparent or transparent pixels are blended over opaque black (`#000000`).
/// All row-stride padding bytes are zeroed.
pub fn encode_rgb565(
    rgba: &[u8],
    width: u16,
    height: u16,
    stride_align: u16,
) -> Result<Vec<u8>, AssetError> {
    validate_rgba_input(rgba, width, height)?;
    let stride = compute_rgb565_stride(width, stride_align)?;
    let header = LvglImageHeader::new(LvglColorFormat::Rgb565, width, height, stride);
    let total_bytes = header.expected_total_bytes()?;

    let mut out = vec![0u8; total_bytes];
    out[..LVGL_IMAGE_HEADER_SIZE].copy_from_slice(&header.to_le_bytes());

    let width_px = usize::from(width);
    let height_px = usize::from(height);
    let stride_bytes = usize::from(stride);
    let src_row_bytes = width_px * 4;

    for row in 0..height_px {
        let src_row = &rgba[row * src_row_bytes..(row + 1) * src_row_bytes];
        let dst_row = &mut out[LVGL_IMAGE_HEADER_SIZE + row * stride_bytes..][..width_px * 2];

        let (src_pixels, _) = src_row.as_chunks::<4>();
        let (dst_pixels, _) = dst_row.as_chunks_mut::<2>();
        for (&[red, green, blue, alpha], dst) in src_pixels.iter().zip(dst_pixels.iter_mut()) {
            let (out_r, out_g, out_b) = if alpha == 255 {
                (red, green, blue)
            } else if alpha == 0 {
                (0, 0, 0)
            } else {
                (
                    blend_over_black(red, alpha),
                    blend_over_black(green, alpha),
                    blend_over_black(blue, alpha),
                )
            };
            *dst = rgb888_to_rgb565(out_r, out_g, out_b).to_le_bytes();
        }
    }

    Ok(out)
}

/// Encode straight RGBA8888 pixels into an LVGL v9.3 **planar** `RGB565A8` binary blob
/// (12-byte header + `h * rgb565_stride` RGB565 plane + `h * alpha_stride` A8 plane).
///
/// Per LVGL v9.3 `lv_draw_sw_img.c`, `header.stride` holds the RGB565 plane row stride
/// (`align_up(w * 2, stride_align)`) and the trailing A8 plane has row stride
/// `alpha_stride = header.stride / 2`. Fully transparent pixels (`a == 0`) store `0x0000`
/// in the RGB565 plane for clean, deterministic output. All padding bytes are zeroed.
pub fn encode_rgb565a8(
    rgba: &[u8],
    width: u16,
    height: u16,
    stride_align: u16,
) -> Result<Vec<u8>, AssetError> {
    validate_rgba_input(rgba, width, height)?;
    let rgb565_stride = compute_rgb565_stride(width, stride_align)?;
    let header = LvglImageHeader::new(LvglColorFormat::Rgb565a8, width, height, rgb565_stride);
    let total_bytes = header.expected_total_bytes()?;

    let mut out = vec![0u8; total_bytes];
    out[..LVGL_IMAGE_HEADER_SIZE].copy_from_slice(&header.to_le_bytes());

    let width_px = usize::from(width);
    let height_px = usize::from(height);
    let rgb_stride = usize::from(rgb565_stride);
    let alpha_stride = rgb_stride / 2;
    let rgb_plane_offset = LVGL_IMAGE_HEADER_SIZE;
    let alpha_plane_offset = rgb_plane_offset + height_px * rgb_stride;
    let src_row_bytes = width_px * 4;

    let (rgb_plane, alpha_plane) = out[rgb_plane_offset..].split_at_mut(height_px * rgb_stride);
    debug_assert_eq!(alpha_plane.len(), height_px * alpha_stride);
    debug_assert_eq!(rgb_plane_offset + rgb_plane.len(), alpha_plane_offset);

    for row in 0..height_px {
        let src_row = &rgba[row * src_row_bytes..(row + 1) * src_row_bytes];
        let dst_rgb_row = &mut rgb_plane[row * rgb_stride..][..width_px * 2];
        let dst_alpha_row = &mut alpha_plane[row * alpha_stride..][..width_px];

        let (src_pixels, _) = src_row.as_chunks::<4>();
        let (dst_rgb_pixels, _) = dst_rgb_row.as_chunks_mut::<2>();
        for ((&[red, green, blue, alpha], dst_rgb), dst_alpha) in src_pixels
            .iter()
            .zip(dst_rgb_pixels.iter_mut())
            .zip(dst_alpha_row.iter_mut())
        {
            if alpha == 0 {
                *dst_rgb = [0, 0];
                *dst_alpha = 0;
            } else {
                *dst_rgb = rgb888_to_rgb565(red, green, blue).to_le_bytes();
                *dst_alpha = alpha;
            }
        }
    }

    Ok(out)
}

/// Parse and validate a 12-byte LVGL v9.3 `lv_image_header_t` from the front of `data`.
pub fn parse_lvgl_header(data: &[u8]) -> Result<LvglImageHeader, AssetError> {
    if data.len() < LVGL_IMAGE_HEADER_SIZE {
        return Err(AssetError::InvalidLvglHeader(
            "buffer shorter than 12-byte header",
        ));
    }

    let magic = data[0];
    if magic != LVGL_IMAGE_HEADER_MAGIC {
        return Err(AssetError::InvalidLvglHeader(
            "magic byte does not equal 0x19",
        ));
    }

    let cf = data[1];
    let parsed_cf = LvglColorFormat::from_u8(cf)?;
    let flags = u16::from_le_bytes([data[2], data[3]]);
    let w = u16::from_le_bytes([data[4], data[5]]);
    let h = u16::from_le_bytes([data[6], data[7]]);
    let stride = u16::from_le_bytes([data[8], data[9]]);
    let reserved_2 = u16::from_le_bytes([data[10], data[11]]);

    if flags != 0 {
        return Err(AssetError::InvalidLvglHeader(
            "flags must be zero for uncompressed formats",
        ));
    }
    if w == 0 || h == 0 {
        return Err(AssetError::InvalidLvglHeader(
            "width and height must be non-zero",
        ));
    }
    if reserved_2 != 0 {
        return Err(AssetError::InvalidLvglHeader("reserved_2 must be zero"));
    }

    let min_stride = u32::from(w) * 2;
    if u32::from(stride) < min_stride {
        return Err(AssetError::InvalidLvglHeader(
            "stride is smaller than width * 2",
        ));
    }
    if parsed_cf == LvglColorFormat::Rgb565a8 && !stride.is_multiple_of(2) {
        return Err(AssetError::InvalidLvglHeader(
            "RGB565A8 stride must be even for A8 plane alignment",
        ));
    }

    Ok(LvglImageHeader {
        magic,
        cf,
        flags,
        w,
        h,
        stride,
        reserved_2,
    })
}
