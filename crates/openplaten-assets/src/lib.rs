//! Host-side image and SVG transcoder targeting LVGL v9.3 native binary formats
//! (`RGB565` and planar `RGB565A8`), content-addressed hashing, bounded LRU caching,
//! and protocol `AssetPutStart`/`AssetPutChunk`/`AssetPutCommit` packet construction.

pub mod cache;
pub mod error;
pub mod lucide;
pub mod lvgl;
pub mod transcode;

pub use cache::{
    AssetCache, AssetCacheKey, DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES,
    hash_source_bytes,
};
pub use error::AssetError;
pub use lucide::{
    DEFAULT_ICON_SIZE_PX, DEFAULT_STROKE_WIDTH_X10, IconSearchItem, IconSearchResult, IconSpec,
    MAX_ICON_NAME_LEN, MAX_ICON_SEARCH_LIMIT, MAX_ICON_SIZE_PX, MAX_STROKE_WIDTH_X10,
    MIN_ICON_SIZE_PX, MIN_STROKE_WIDTH_X10, lucide_categories, lucide_exists, lucide_version,
    normalize_icon_name, render_lucide_svg, search_icons, transcode_lucide_icon,
};
pub use lvgl::{
    DEFAULT_STRIDE_ALIGN, LVGL_COLOR_FORMAT_RGB565, LVGL_COLOR_FORMAT_RGB565A8,
    LVGL_IMAGE_HEADER_MAGIC, LVGL_IMAGE_HEADER_SIZE, LvglColorFormat, LvglImageHeader,
    MAX_STRIDE_ALIGN, blend_over_black, compute_rgb565_stride, encode_rgb565, encode_rgb565a8,
    parse_lvgl_header, rgb888_to_rgb565, validate_stride_align,
};
pub use transcode::{
    EncodedAsset, MAX_INPUT_BYTES, MAX_SOURCE_DIM, MAX_SVG_INPUT_BYTES, MAX_SVG_NODES,
    MAX_SVG_SCALE, MAX_SVG_USE_ELEMENTS, MAX_TARGET_H, MAX_TARGET_W, ResizeMode, TranscodeOptions,
    build_asset_transfer_messages, peek_raster_dimensions, transcode_raster, transcode_svg,
};
