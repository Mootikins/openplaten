//! Safe host-side raster (PNG/JPEG/WebP) and SVG transcoding into LVGL v9.3 binary assets,
//! plus protocol `AssetPutStart` / `AssetPutChunk` / `AssetPutCommit` packet construction.

use std::io::Cursor;

use image::imageops::{self, FilterType};
use image::{ImageReader, Limits, Rgba, RgbaImage};
use openplaten_protocol::{
    AssetFormat, AssetPutChunk, AssetPutCommit, AssetPutStart, AssetTarget, MAX_ASSET_CHUNK,
    Payload,
};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg;
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::AssetError;
use crate::lvgl::{
    DEFAULT_STRIDE_ALIGN, LvglColorFormat, encode_rgb565, encode_rgb565a8, parse_lvgl_header,
    validate_stride_align,
};

/// Maximum raw raster input payload accepted (16 MiB).
pub const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum raw SVG XML payload accepted (1 MiB).
pub const MAX_SVG_INPUT_BYTES: usize = 1024 * 1024;

/// Maximum source width or height allowed before decoding (decompression-bomb defense).
pub const MAX_SOURCE_DIM: u32 = 4096;

/// Maximum target output width in pixels (Waveshare LCD-5B 1024×600 panel).
pub const MAX_TARGET_W: u16 = 1024;

/// Maximum target output height in pixels (Waveshare LCD-5B 1024×600 panel).
pub const MAX_TARGET_H: u16 = 600;

/// Maximum expanded SVG scene-tree node count (including `<use>`, mask, and clip-path subtrees).
pub const MAX_SVG_NODES: usize = 4096;

/// Maximum `<use>` element occurrences permitted in raw SVG XML before parsing.
pub const MAX_SVG_USE_ELEMENTS: usize = 128;

/// Maximum computed SVG render scale factor along either axis.
pub const MAX_SVG_SCALE: f32 = 1024.0;

/// Maximum SVG group/mask/clip-path nesting depth allowed during complexity inspection.
const MAX_SVG_DEPTH: usize = 64;

/// Maximum total SVG filter primitives allowed per document.
const MAX_SVG_FILTER_PRIMITIVES: usize = 64;

/// Maximum pixel-decode memory allocation allowed by `image::Limits` (96 MiB, enough for a
/// legitimate 4096×4096 RGBA image plus decoder scratch space, blocking decompression bombs).
const MAX_DECODE_ALLOC_BYTES: u64 = 96 * 1024 * 1024;

/// How source artwork is fitted into `(target_w, target_h)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ResizeMode {
    /// Scale proportionally to fit entirely inside `target_w × target_h`, centered on a
    /// `target_w × target_h` canvas (transparent margins for `RGB565A8`, black for `RGB565`).
    #[default]
    Contain,
    /// Scale proportionally to fill `target_w × target_h` completely, center-cropping overflow.
    Cover,
    /// Scale non-proportionally directly to `target_w × target_h`.
    Stretch,
}

/// Parameters controlling host-side transcoding into an LVGL v9.3 native binary asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TranscodeOptions {
    /// Target width in pixels (`1..=MAX_TARGET_W`).
    pub target_w: u16,
    /// Target height in pixels (`1..=MAX_TARGET_H`).
    pub target_h: u16,
    /// Destination pixel format (`AssetFormat::Rgb565` or `AssetFormat::Rgb565a8`).
    pub format: AssetFormat,
    /// Destination device cache (`AssetTarget::Psram` or `AssetTarget::Flash`).
    pub target: AssetTarget,
    /// Resize/fit strategy.
    pub resize_mode: ResizeMode,
    /// Row stride alignment in bytes (power of two in `1..=MAX_STRIDE_ALIGN`; default `1`).
    pub stride_align: u16,
}

impl TranscodeOptions {
    /// Construct options with [`ResizeMode::Contain`] and [`DEFAULT_STRIDE_ALIGN`].
    #[must_use]
    pub const fn new(
        target_w: u16,
        target_h: u16,
        format: AssetFormat,
        target: AssetTarget,
    ) -> Self {
        Self {
            target_w,
            target_h,
            format,
            target,
            resize_mode: ResizeMode::Contain,
            stride_align: DEFAULT_STRIDE_ALIGN,
        }
    }

    /// Validate all bounds and return the corresponding [`LvglColorFormat`].
    pub fn validate(self) -> Result<LvglColorFormat, AssetError> {
        if self.target_w == 0
            || self.target_h == 0
            || self.target_w > MAX_TARGET_W
            || self.target_h > MAX_TARGET_H
        {
            return Err(AssetError::InvalidTargetDimensions {
                width: self.target_w,
                height: self.target_h,
                max_w: MAX_TARGET_W,
                max_h: MAX_TARGET_H,
            });
        }
        validate_stride_align(self.stride_align)?;
        LvglColorFormat::try_from(self.format)
    }
}

/// Content-addressed LVGL v9.3 binary asset ready for host caching or device upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAsset {
    /// First 16 bytes of [`Self::sha256_full`], used as the device cache key.
    pub hash16: [u8; 16],
    /// Full SHA-256 digest of [`Self::data`] (12-byte LVGL header + pixel planes).
    pub sha256_full: [u8; 32],
    /// Wire pixel format (`Rgb565` or `Rgb565a8`).
    pub format: AssetFormat,
    /// Target device storage (`Psram` or `Flash`).
    pub target: AssetTarget,
    /// Asset width in pixels.
    pub width: u16,
    /// Asset height in pixels.
    pub height: u16,
    /// Complete LVGL v9.3 binary payload (12-byte `lv_image_header_t` + pixel data).
    pub data: Vec<u8>,
}

fn validate_input_bytes(bytes: &[u8], max_bytes: usize) -> Result<(), AssetError> {
    if bytes.is_empty() {
        return Err(AssetError::EmptyInput);
    }
    if bytes.len() > max_bytes {
        return Err(AssetError::InputTooLarge {
            size: bytes.len(),
            max: max_bytes,
        });
    }
    Ok(())
}

fn encode_rgba_to_asset(
    rgba: &[u8],
    cf: LvglColorFormat,
    opts: TranscodeOptions,
) -> Result<EncodedAsset, AssetError> {
    let data = match cf {
        LvglColorFormat::Rgb565 => {
            encode_rgb565(rgba, opts.target_w, opts.target_h, opts.stride_align)?
        }
        LvglColorFormat::Rgb565a8 => {
            encode_rgb565a8(rgba, opts.target_w, opts.target_h, opts.stride_align)?
        }
    };

    let sha256_full: [u8; 32] = Sha256::digest(&data).into();
    let mut hash16 = [0u8; 16];
    hash16.copy_from_slice(&sha256_full[..16]);

    debug!(
        width = opts.target_w,
        height = opts.target_h,
        format = ?opts.format,
        target = ?opts.target,
        stride_align = opts.stride_align,
        bytes = data.len(),
        "encoded LVGL v9.3 asset"
    );

    Ok(EncodedAsset {
        hash16,
        sha256_full,
        format: opts.format,
        target: opts.target,
        width: opts.target_w,
        height: opts.target_h,
        data,
    })
}

fn resize_rgba(src: &RgbaImage, target_w: u32, target_h: u32, mode: ResizeMode) -> RgbaImage {
    let (src_w, src_h) = src.dimensions();
    if src_w == target_w && src_h == target_h {
        return src.clone();
    }

    match mode {
        ResizeMode::Stretch => imageops::resize(src, target_w, target_h, FilterType::Lanczos3),
        ResizeMode::Contain => {
            let scale = (f64::from(target_w) / f64::from(src_w))
                .min(f64::from(target_h) / f64::from(src_h));
            let scaled_w = ((f64::from(src_w) * scale).round() as u32).clamp(1, target_w);
            let scaled_h = ((f64::from(src_h) * scale).round() as u32).clamp(1, target_h);
            let scaled = imageops::resize(src, scaled_w, scaled_h, FilterType::Lanczos3);

            let mut canvas = RgbaImage::from_pixel(target_w, target_h, Rgba([0, 0, 0, 0]));
            let offset_x = (target_w - scaled_w) / 2;
            let offset_y = (target_h - scaled_h) / 2;

            let scaled_raw = scaled.as_raw();
            let canvas_raw = canvas.as_mut();
            let src_stride = (scaled_w as usize) * 4;
            let dst_stride = (target_w as usize) * 4;
            let x_byte_offset = (offset_x as usize) * 4;

            for y in 0..(scaled_h as usize) {
                let dst_y = (offset_y as usize) + y;
                let src_row = &scaled_raw[y * src_stride..(y + 1) * src_stride];
                let dst_row = &mut canvas_raw[dst_y * dst_stride + x_byte_offset..][..src_stride];
                dst_row.copy_from_slice(src_row);
            }
            canvas
        }
        ResizeMode::Cover => {
            // Crop source to target aspect ratio BEFORE resizing to avoid huge intermediate
            // buffers on extreme aspect ratios (e.g. 4096×1 -> 1024×600).
            let src_width = u64::from(src_w);
            let src_height = u64::from(src_h);
            let dst_width = u64::from(target_w);
            let dst_height = u64::from(target_h);

            let (crop_x, crop_y, crop_w, crop_h) =
                if src_width * dst_height > dst_width * src_height {
                    let cw = ((src_height * dst_width + dst_height / 2) / dst_height)
                        .clamp(1, src_width) as u32;
                    ((src_w - cw) / 2, 0, cw, src_h)
                } else {
                    let ch = ((src_width * dst_height + dst_width / 2) / dst_width)
                        .clamp(1, src_height) as u32;
                    (0, (src_h - ch) / 2, src_w, ch)
                };

            let cropped = imageops::crop_imm(src, crop_x, crop_y, crop_w, crop_h).to_image();
            if crop_w == target_w && crop_h == target_h {
                cropped
            } else {
                imageops::resize(&cropped, target_w, target_h, FilterType::Lanczos3)
            }
        }
    }
}

/// Cheaply peek raster image header dimensions `(width, height)` without decoding pixel data.
#[must_use]
pub fn peek_raster_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.is_empty() {
        return None;
    }
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Transcode a PNG, JPEG, or WebP raster image into an LVGL v9.3 binary [`EncodedAsset`].
///
/// Inspects image dimensions via [`ImageReader::into_dimensions`] and configures strict
/// [`image::Limits`] *before* allocating the pixel decode buffer to defeat decompression bombs.
pub fn transcode_raster(bytes: &[u8], opts: TranscodeOptions) -> Result<EncodedAsset, AssetError> {
    let cf = opts.validate()?;
    validate_input_bytes(bytes, MAX_INPUT_BYTES)?;

    // Step 1: Peek header dimensions before allocating any full pixel buffer.
    let dim_reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| AssetError::ImageDecode(e.to_string()))?;
    let (src_w, src_h) = dim_reader
        .into_dimensions()
        .map_err(|e| AssetError::ImageDecode(e.to_string()))?;

    if src_w == 0 || src_h == 0 || src_w > MAX_SOURCE_DIM || src_h > MAX_SOURCE_DIM {
        return Err(AssetError::SourceDimensionsOutOfBounds {
            width: src_w,
            height: src_h,
            max: MAX_SOURCE_DIM,
        });
    }

    // Step 2: Decode with hard decoder limits as defense-in-depth.
    let mut decode_reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| AssetError::ImageDecode(e.to_string()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIM);
    limits.max_image_height = Some(MAX_SOURCE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    decode_reader.limits(limits);

    let decoded = decode_reader
        .decode()
        .map_err(|e| AssetError::ImageDecode(e.to_string()))?;
    let rgba = decoded.to_rgba8();
    let fitted = resize_rgba(
        &rgba,
        u32::from(opts.target_w),
        u32::from(opts.target_h),
        opts.resize_mode,
    );

    encode_rgba_to_asset(fitted.as_raw(), cf, opts)
}

/// Pre-scan raw SVG XML before `usvg::Tree::from_data` to reject `<pattern>` elements and
/// excessive `<use>` elements before `usvg` can expand them into memory.
fn prescan_svg_xml(svg_bytes: &[u8]) -> Result<(), AssetError> {
    let mut use_count: usize = 0;
    let mut idx = 0;
    let len = svg_bytes.len();

    while idx < len {
        if svg_bytes[idx] != b'<' {
            idx += 1;
            continue;
        }
        idx += 1;
        if idx >= len {
            break;
        }

        // Skip closing tags (`</...`), comments/declarations (`<!...`), and PIs (`<?...`).
        let first = svg_bytes[idx];
        if first == b'/' || first == b'!' || first == b'?' {
            continue;
        }

        // Read tag name (supporting optional XML namespace prefix, e.g. `svg:pattern` / `svg:use`).
        let name_start = idx;
        while idx < len {
            let byte = svg_bytes[idx];
            if byte.is_ascii_alphanumeric()
                || byte == b'_'
                || byte == b'-'
                || byte == b'.'
                || byte == b':'
            {
                idx += 1;
            } else {
                break;
            }
        }

        let full_name = &svg_bytes[name_start..idx];
        let local_name = match full_name.iter().rposition(|&b| b == b':') {
            Some(colon) => &full_name[colon + 1..],
            None => full_name,
        };

        if local_name.eq_ignore_ascii_case(b"pattern") {
            return Err(AssetError::SvgRender(
                "SVG <pattern> elements are not permitted".to_owned(),
            ));
        }

        if local_name.eq_ignore_ascii_case(b"use") {
            use_count += 1;
            if use_count > MAX_SVG_USE_ELEMENTS {
                return Err(AssetError::SvgRender(format!(
                    "SVG <use> element count exceeds safety limit ({MAX_SVG_USE_ELEMENTS})"
                )));
            }
        }
    }

    Ok(())
}

#[derive(Default)]
struct SvgComplexity {
    nodes: usize,
    filter_primitives: usize,
}

impl SvgComplexity {
    fn visit_path(path: &usvg::Path) -> Result<(), AssetError> {
        if let Some(fill) = path.fill()
            && matches!(fill.paint(), usvg::Paint::Pattern(_))
        {
            return Err(AssetError::SvgRender(
                "SVG pattern fills are not permitted".to_owned(),
            ));
        }
        if let Some(stroke) = path.stroke()
            && matches!(stroke.paint(), usvg::Paint::Pattern(_))
        {
            return Err(AssetError::SvgRender(
                "SVG pattern strokes are not permitted".to_owned(),
            ));
        }
        Ok(())
    }

    fn visit_group(&mut self, group: &usvg::Group, depth: usize) -> Result<(), AssetError> {
        if depth > MAX_SVG_DEPTH {
            return Err(AssetError::SvgRender(format!(
                "SVG nesting depth exceeds safety limit ({MAX_SVG_DEPTH})"
            )));
        }

        for filter in group.filters() {
            self.filter_primitives = self
                .filter_primitives
                .saturating_add(filter.primitives().len());
            if self.filter_primitives > MAX_SVG_FILTER_PRIMITIVES {
                return Err(AssetError::SvgRender(format!(
                    "SVG filter primitive count exceeds safety limit ({MAX_SVG_FILTER_PRIMITIVES})"
                )));
            }
        }

        if let Some(mask) = group.mask() {
            self.visit_mask(mask, depth + 1)?;
        }

        if let Some(clip_path) = group.clip_path() {
            self.visit_clip_path(clip_path, depth + 1)?;
        }

        for child in group.children() {
            self.nodes += 1;
            if self.nodes > MAX_SVG_NODES {
                return Err(AssetError::SvgRender(format!(
                    "SVG expanded node count exceeds safety limit ({MAX_SVG_NODES})"
                )));
            }
            match child {
                usvg::Node::Group(sub_group) => self.visit_group(sub_group, depth + 1)?,
                usvg::Node::Path(path) => Self::visit_path(path)?,
                usvg::Node::Text(text) => self.visit_group(text.flattened(), depth + 1)?,
                usvg::Node::Image(_) => {}
            }
        }

        Ok(())
    }

    fn visit_mask(&mut self, mask: &usvg::Mask, depth: usize) -> Result<(), AssetError> {
        if depth > MAX_SVG_DEPTH {
            return Err(AssetError::SvgRender(format!(
                "SVG mask nesting depth exceeds safety limit ({MAX_SVG_DEPTH})"
            )));
        }
        self.nodes += 1;
        if self.nodes > MAX_SVG_NODES {
            return Err(AssetError::SvgRender(format!(
                "SVG expanded node count exceeds safety limit ({MAX_SVG_NODES})"
            )));
        }
        self.visit_group(mask.root(), depth + 1)?;
        if let Some(nested) = mask.mask() {
            self.visit_mask(nested, depth + 1)?;
        }
        Ok(())
    }

    fn visit_clip_path(&mut self, clip: &usvg::ClipPath, depth: usize) -> Result<(), AssetError> {
        if depth > MAX_SVG_DEPTH {
            return Err(AssetError::SvgRender(format!(
                "SVG clip-path nesting depth exceeds safety limit ({MAX_SVG_DEPTH})"
            )));
        }
        self.nodes += 1;
        if self.nodes > MAX_SVG_NODES {
            return Err(AssetError::SvgRender(format!(
                "SVG expanded node count exceeds safety limit ({MAX_SVG_NODES})"
            )));
        }
        self.visit_group(clip.root(), depth + 1)?;
        if let Some(nested) = clip.clip_path() {
            self.visit_clip_path(nested, depth + 1)?;
        }
        Ok(())
    }
}

/// Validate expanded SVG tree complexity and reject `usvg::Paint::Pattern` as defense-in-depth.
fn validate_svg_tree(tree: &usvg::Tree) -> Result<(), AssetError> {
    let mut complexity = SvgComplexity::default();
    complexity.visit_group(tree.root(), 0)
}

/// Transcode an SVG document into an LVGL v9.3 binary [`EncodedAsset`] via `resvg` + `tiny-skia`.
///
/// Security hardening applied before rendering:
/// - Enforces [`MAX_SVG_INPUT_BYTES`] (1 MiB) and rejects gzip-compressed SVGZ (`0x1F 0x8B`).
/// - Disables external/filesystem/UNC `<image href>` and embedded `data:` raster resolution.
/// - Validates finite SVG viewport dimensions in `1.0..=MAX_SOURCE_DIM`, finite bounded scales
///   in `(0.0, MAX_SVG_SCALE]`, and traverses the expanded scene tree against [`MAX_SVG_NODES`].
///
/// `tiny-skia` renders into premultiplied RGBA; this function cleanly demultiplies pixels back
/// to straight RGBA8888 before encoding so `RGB565A8` alpha compositing on LVGL does not darken
/// semi-transparent edges.
#[allow(clippy::cast_precision_loss)]
pub fn transcode_svg(svg_bytes: &[u8], opts: TranscodeOptions) -> Result<EncodedAsset, AssetError> {
    let cf = opts.validate()?;
    validate_input_bytes(svg_bytes, MAX_SVG_INPUT_BYTES)?;

    // Reject gzip-compressed SVGZ before usvg can inflate an unbounded gzip bomb.
    if svg_bytes.starts_with(&[0x1F, 0x8B]) {
        return Err(AssetError::SvgRender(
            "gzip-compressed SVGZ inputs are not permitted".to_owned(),
        ));
    }

    // Pre-scan raw XML before parsing to block <pattern> and excessive <use> amplification.
    prescan_svg_xml(svg_bytes)?;

    // Disable all external/filesystem/UNC image references and unvalidated embedded data: rasters.
    let svg_options = usvg::Options {
        resources_dir: None,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };

    let tree = usvg::Tree::from_data(svg_bytes, &svg_options)
        .map_err(|e| AssetError::SvgRender(e.to_string()))?;

    let svg_size = tree.size();
    let svg_w = svg_size.width();
    let svg_h = svg_size.height();
    let max_dim_f32 = MAX_SOURCE_DIM as f32;

    if !svg_w.is_finite()
        || !svg_h.is_finite()
        || svg_w < 1.0
        || svg_h < 1.0
        || svg_w > max_dim_f32
        || svg_h > max_dim_f32
    {
        return Err(AssetError::SourceDimensionsOutOfBounds {
            width: if svg_w.is_finite() && svg_w >= 1.0 {
                svg_w.min(u32::MAX as f32) as u32
            } else {
                0
            },
            height: if svg_h.is_finite() && svg_h >= 1.0 {
                svg_h.min(u32::MAX as f32) as u32
            } else {
                0
            },
            max: MAX_SOURCE_DIM,
        });
    }

    // Cap expanded tree complexity and reject pattern paints as defense-in-depth.
    validate_svg_tree(&tree)?;

    let tgt_w = f32::from(opts.target_w);
    let tgt_h = f32::from(opts.target_h);

    let (scale_x, scale_y, tx, ty) = match opts.resize_mode {
        ResizeMode::Stretch => (tgt_w / svg_w, tgt_h / svg_h, 0.0, 0.0),
        ResizeMode::Contain => {
            let scale = (tgt_w / svg_w).min(tgt_h / svg_h);
            let offset_x = (tgt_w - svg_w * scale) * 0.5;
            let offset_y = (tgt_h - svg_h * scale) * 0.5;
            (scale, scale, offset_x, offset_y)
        }
        ResizeMode::Cover => {
            let scale = (tgt_w / svg_w).max(tgt_h / svg_h);
            let offset_x = (tgt_w - svg_w * scale) * 0.5;
            let offset_y = (tgt_h - svg_h * scale) * 0.5;
            (scale, scale, offset_x, offset_y)
        }
    };

    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
        || scale_x > MAX_SVG_SCALE
        || scale_y > MAX_SVG_SCALE
        || !tx.is_finite()
        || !ty.is_finite()
    {
        return Err(AssetError::SvgRender(
            "computed SVG transform scale or translation out of safe bounds".to_owned(),
        ));
    }

    let transform = Transform::from_scale(scale_x, scale_y).post_translate(tx, ty);

    let mut pixmap = Pixmap::new(u32::from(opts.target_w), u32::from(opts.target_h))
        .ok_or(AssetError::SizeOverflow)?;

    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Convert premultiplied RGBA from tiny-skia back to straight RGBA8888.
    let pixel_count = usize::from(opts.target_w) * usize::from(opts.target_h);
    let mut straight_rgba = Vec::with_capacity(pixel_count * 4);
    for px in pixmap.pixels() {
        let color = px.demultiply();
        straight_rgba.push(color.red());
        straight_rgba.push(color.green());
        straight_rgba.push(color.blue());
        straight_rgba.push(color.alpha());
    }

    encode_rgba_to_asset(&straight_rgba, cf, opts)
}

/// Build the complete protocol upload sequence (`AssetPutStart`, chunked `AssetPutChunk`s of
/// `<= MAX_ASSET_CHUNK` bytes, and `AssetPutCommit`) for an [`EncodedAsset`].
///
/// Validates internal asset integrity (`1..=MAX_TARGET_W` × `1..=MAX_TARGET_H`, non-empty `data`,
/// valid LVGL v9.3 header matching `format`/`width`/`height`/payload length,
/// `sha256_full == SHA256(data)`, and `hash16 == sha256_full[..16]`) so every emitted
/// [`Payload`] is guaranteed to pass [`openplaten_protocol::validate_envelope`].
pub fn build_asset_transfer_messages(asset: &EncodedAsset) -> Result<Vec<Payload>, AssetError> {
    if asset.width == 0
        || asset.height == 0
        || asset.width > MAX_TARGET_W
        || asset.height > MAX_TARGET_H
    {
        return Err(AssetError::InvalidTargetDimensions {
            width: asset.width,
            height: asset.height,
            max_w: MAX_TARGET_W,
            max_h: MAX_TARGET_H,
        });
    }
    if asset.data.is_empty() {
        return Err(AssetError::EmptyAsset);
    }

    let expected_cf = LvglColorFormat::try_from(asset.format)?;
    let header = parse_lvgl_header(&asset.data)?;
    if header.color_format()? != expected_cf {
        return Err(AssetError::InvalidLvglHeader(
            "header color format does not match EncodedAsset format",
        ));
    }
    if header.w != asset.width || header.h != asset.height {
        return Err(AssetError::InvalidLvglHeader(
            "header dimensions do not match EncodedAsset width/height",
        ));
    }
    if header.expected_total_bytes()? != asset.data.len() {
        return Err(AssetError::InvalidLvglHeader(
            "payload length does not match LVGL header dimensions and stride",
        ));
    }

    let total_len = u32::try_from(asset.data.len()).map_err(|_| AssetError::SizeOverflow)?;

    let computed_sha256: [u8; 32] = Sha256::digest(&asset.data).into();
    if computed_sha256 != asset.sha256_full || asset.hash16 != asset.sha256_full[..16] {
        return Err(AssetError::HashMismatch);
    }

    let chunk_count = asset.data.len().div_ceil(MAX_ASSET_CHUNK);
    let mut messages = Vec::with_capacity(chunk_count + 2);

    messages.push(Payload::AssetPutStart(AssetPutStart {
        hash16: asset.hash16,
        fmt: asset.format,
        width: asset.width,
        height: asset.height,
        total_len,
        target: asset.target,
        sha256_full: asset.sha256_full,
    }));

    let mut offset: u32 = 0;
    for chunk in asset.data.chunks(MAX_ASSET_CHUNK) {
        messages.push(Payload::AssetPutChunk(AssetPutChunk {
            hash16: asset.hash16,
            offset,
            data: chunk.to_vec(),
        }));
        offset = offset
            .checked_add(u32::try_from(chunk.len()).map_err(|_| AssetError::SizeOverflow)?)
            .ok_or(AssetError::SizeOverflow)?;
    }

    messages.push(Payload::AssetPutCommit(AssetPutCommit {
        hash16: asset.hash16,
    }));

    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_svg_tree_rejects_pattern_fill_and_stroke_defense_in_depth() {
        let pattern_fill_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
            <defs>
                <pattern id="p" width="4" height="4" patternUnits="userSpaceOnUse">
                    <rect width="2" height="2" fill="#ff0000"/>
                </pattern>
            </defs>
            <rect width="32" height="32" fill="url(#p)"/>
        </svg>"##;
        let tree_fill = usvg::Tree::from_data(pattern_fill_svg, &usvg::Options::default())
            .expect("parse pattern fill SVG");
        assert!(matches!(
            validate_svg_tree(&tree_fill),
            Err(AssetError::SvgRender(_))
        ));

        let pattern_stroke_svg =
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
            <defs>
                <pattern id="p" width="4" height="4" patternUnits="userSpaceOnUse">
                    <rect width="2" height="2" fill="#00ff00"/>
                </pattern>
            </defs>
            <rect width="32" height="32" fill="none" stroke="url(#p)" stroke-width="2"/>
        </svg>"##;
        let tree_stroke = usvg::Tree::from_data(pattern_stroke_svg, &usvg::Options::default())
            .expect("parse pattern stroke SVG");
        assert!(matches!(
            validate_svg_tree(&tree_stroke),
            Err(AssetError::SvgRender(_))
        ));
    }
}
