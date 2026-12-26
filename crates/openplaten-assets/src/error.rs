//! Error types for `openplaten-assets`.

use openplaten_protocol::AssetFormat;
use thiserror::Error;

/// Errors returned during LVGL binary encoding, transcoding, or transfer packet building.
#[derive(Debug, Error)]
pub enum AssetError {
    /// Input image or SVG byte slice was empty.
    #[error("input payload is empty")]
    EmptyInput,

    /// Input image or SVG byte slice exceeded [`crate::MAX_INPUT_BYTES`].
    #[error("input size {size} exceeds maximum {max} bytes")]
    InputTooLarge { size: usize, max: usize },

    /// Target output dimensions were zero or exceeded display bounds.
    #[error("invalid target dimensions {width}x{height} (must be 1..={max_w} x 1..={max_h})")]
    InvalidTargetDimensions {
        width: u16,
        height: u16,
        max_w: u16,
        max_h: u16,
    },

    /// Source raster or SVG dimensions were zero, non-finite, or exceeded [`crate::MAX_SOURCE_DIM`].
    #[error("source dimensions {width}x{height} exceed safety limit {max}x{max} or are zero")]
    SourceDimensionsOutOfBounds { width: u32, height: u32, max: u32 },

    /// Requested row stride alignment was not a power of two within `1..=MAX_STRIDE_ALIGN`.
    #[error("invalid stride alignment {align}: must be a power of two in 1..={max}")]
    InvalidStrideAlign { align: u16, max: u16 },

    /// Raw RGBA buffer length did not equal `w * h * 4`.
    #[error(
        "RGBA buffer length {actual} does not match expected {expected} bytes for {width}x{height}"
    )]
    InvalidRgbaBufferLen {
        actual: usize,
        expected: usize,
        width: u16,
        height: u16,
    },

    /// Requested [`AssetFormat`] is not supported by this transcoder version.
    #[error("unsupported asset format {0:?} (only uncompressed RGB565 and RGB565A8 are supported)")]
    UnsupportedFormat(AssetFormat),

    /// Computed stride or total binary length overflowed LVGL header or protocol integer bounds.
    #[error("encoded stride or buffer size overflowed header/protocol bounds")]
    SizeOverflow,

    /// LVGL binary header was truncated, had an invalid magic/format, or failed invariants.
    #[error("invalid LVGL v9.3 image header: {0}")]
    InvalidLvglHeader(&'static str),

    /// Raster image format detection or decoding failed.
    #[error("image decode error: {0}")]
    ImageDecode(String),

    /// SVG parsing or rasterization failed.
    #[error("SVG render error: {0}")]
    SvgRender(String),

    /// Encoded asset payload was empty when building transfer messages.
    #[error("encoded asset payload is empty")]
    EmptyAsset,

    /// Encoded asset `hash16` or `sha256_full` did not match the payload bytes.
    #[error("encoded asset hash mismatch")]
    HashMismatch,

    /// Requested Lucide icon name is invalid or not present in the offline icon pack.
    #[error("unknown Lucide icon `{0}`")]
    UnknownIcon(String),
}
