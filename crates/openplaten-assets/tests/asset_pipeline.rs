use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::{ImageFormat, Rgba, RgbaImage};
use openplaten_assets::{
    AssetCache, AssetCacheKey, AssetError, DEFAULT_STRIDE_ALIGN, EncodedAsset,
    LVGL_COLOR_FORMAT_RGB565, LVGL_COLOR_FORMAT_RGB565A8, LVGL_IMAGE_HEADER_MAGIC,
    LVGL_IMAGE_HEADER_SIZE, LvglColorFormat, MAX_INPUT_BYTES, MAX_SOURCE_DIM, MAX_SVG_INPUT_BYTES,
    MAX_SVG_USE_ELEMENTS, MAX_TARGET_H, MAX_TARGET_W, ResizeMode, TranscodeOptions,
    build_asset_transfer_messages, encode_rgb565, encode_rgb565a8, parse_lvgl_header,
    rgb888_to_rgb565, transcode_raster, transcode_svg,
};
use openplaten_protocol::{
    AssetFormat, AssetTarget, Envelope, MAX_ASSET_CHUNK, Payload, decode_envelope, encode_envelope,
    validate_envelope,
};
use sha2::{Digest, Sha256};

fn encode_png(img: &RgbaImage) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png)
        .expect("PNG encoding in test must succeed");
    buf.into_inner()
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);

    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^= 0xFFFF_FFFF;
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Build a tiny valid-looking PNG header whose IHDR declares arbitrary `(width, height)`
/// without allocating a giant pixel buffer — simulates a classic PNG decompression bomb.
fn crafted_png_header_bomb(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    // Standard 8-byte PNG signature
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace

    push_png_chunk(&mut out, *b"IHDR", &ihdr);
    push_png_chunk(&mut out, *b"IDAT", &[]);
    push_png_chunk(&mut out, *b"IEND", &[]);
    out
}

#[test]
fn rgb565_exact_bit_packing_and_header_layout() {
    assert_eq!(rgb888_to_rgb565(255, 0, 0), 0xF800);
    assert_eq!(rgb888_to_rgb565(0, 255, 0), 0x07E0);
    assert_eq!(rgb888_to_rgb565(0, 0, 255), 0x001F);
    assert_eq!(rgb888_to_rgb565(255, 255, 255), 0xFFFF);
    assert_eq!(rgb888_to_rgb565(0, 0, 0), 0x0000);

    // 5x1 strip: Red, Green, Blue, White, Black (all opaque)
    let rgba: Vec<u8> = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 255, 255],
        [0, 0, 0, 255],
    ]
    .into_iter()
    .flatten()
    .collect();

    let encoded = encode_rgb565(&rgba, 5, 1, 1).expect("encode_rgb565");
    assert_eq!(encoded.len(), LVGL_IMAGE_HEADER_SIZE + 10);

    // Verify exact 12-byte little-endian lv_image_header_t
    assert_eq!(
        &encoded[..LVGL_IMAGE_HEADER_SIZE],
        &[
            LVGL_IMAGE_HEADER_MAGIC,  // magic = 0x19
            LVGL_COLOR_FORMAT_RGB565, // cf = 0x12
            0x00,
            0x00, // flags = 0
            0x05,
            0x00, // w = 5
            0x01,
            0x00, // h = 1
            0x0A,
            0x00, // stride = 10
            0x00,
            0x00, // reserved_2 = 0
        ]
    );

    let header = parse_lvgl_header(&encoded).expect("parse header");
    assert_eq!(header.magic, 0x19);
    assert_eq!(header.cf, 0x12);
    assert_eq!(header.flags, 0);
    assert_eq!(header.w, 5);
    assert_eq!(header.h, 1);
    assert_eq!(header.stride, 10);
    assert_eq!(header.reserved_2, 0);
    assert_eq!(header.color_format().unwrap(), LvglColorFormat::Rgb565);
    assert_eq!(header.alpha_stride().unwrap(), None);
    assert_eq!(header.expected_total_bytes().unwrap(), encoded.len());

    // Exact little-endian pixel bytes
    assert_eq!(
        &encoded[LVGL_IMAGE_HEADER_SIZE..],
        &[
            0x00, 0xF8, // Red 0xF800
            0xE0, 0x07, // Green 0x07E0
            0x1F, 0x00, // Blue 0x001F
            0xFF, 0xFF, // White 0xFFFF
            0x00, 0x00, // Black 0x0000
        ]
    );
}

#[test]
fn rgb565_alpha_blending_over_black_and_stride_padding() {
    // 3x2 image with stride_align = 4 -> row bytes = 6 -> aligned stride = 8 (2 pad bytes/row)
    let rgba: Vec<u8> = [
        // Row 0: fully transparent red -> black, ~50% red, opaque blue
        [255, 0, 0, 0],
        [255, 0, 0, 128],
        [0, 0, 255, 255],
        // Row 1: opaque white, ~50% green, fully transparent white -> black
        [255, 255, 255, 255],
        [0, 255, 0, 128],
        [255, 255, 255, 0],
    ]
    .into_iter()
    .flatten()
    .collect();

    let encoded = encode_rgb565(&rgba, 3, 2, 4).expect("encode_rgb565 aligned");
    let header = parse_lvgl_header(&encoded).expect("parse header");
    assert_eq!(header.stride, 8);
    assert_eq!(encoded.len(), LVGL_IMAGE_HEADER_SIZE + 2 * 8);

    let pixels = &encoded[LVGL_IMAGE_HEADER_SIZE..];
    // Row 0
    assert_eq!(u16::from_le_bytes([pixels[0], pixels[1]]), 0x0000);
    assert_eq!(
        u16::from_le_bytes([pixels[2], pixels[3]]),
        rgb888_to_rgb565(128, 0, 0)
    );
    assert_eq!(u16::from_le_bytes([pixels[4], pixels[5]]), 0x001F);
    // Row 0 padding bytes must be zero
    assert_eq!(&pixels[6..8], &[0x00, 0x00]);

    // Row 1
    assert_eq!(u16::from_le_bytes([pixels[8], pixels[9]]), 0xFFFF);
    assert_eq!(
        u16::from_le_bytes([pixels[10], pixels[11]]),
        rgb888_to_rgb565(0, 128, 0)
    );
    assert_eq!(u16::from_le_bytes([pixels[12], pixels[13]]), 0x0000);
    // Row 1 padding bytes must be zero
    assert_eq!(&pixels[14..16], &[0x00, 0x00]);
}

#[test]
fn planar_rgb565a8_exact_layout_and_stride_padding() {
    // 3x2 image with stride_align = 4:
    // - rgb565_stride = align_up(6, 4) = 8 (2 zero pad bytes per row)
    // - alpha_stride  = 8 / 2 = 4          (1 zero pad byte per row)
    // Total = 12 (header) + 2*8 (RGB565 plane) + 2*4 (A8 plane) = 36 bytes
    let rgba: Vec<u8> = [
        // Row 0
        [255, 0, 0, 255],   // opaque red
        [0, 255, 0, 128],   // semi-transparent green (straight RGB preserved!)
        [255, 255, 255, 0], // fully transparent -> RGB zeroed, alpha = 0
        // Row 1
        [0, 0, 255, 64],      // quarter-opaque blue
        [255, 255, 255, 200], // semi-opaque white
        [0, 0, 0, 255],       // opaque black
    ]
    .into_iter()
    .flatten()
    .collect();

    let encoded = encode_rgb565a8(&rgba, 3, 2, 4).expect("encode_rgb565a8");
    assert_eq!(encoded.len(), LVGL_IMAGE_HEADER_SIZE + 2 * 8 + 2 * 4);

    let header = parse_lvgl_header(&encoded).expect("parse header");
    assert_eq!(header.magic, LVGL_IMAGE_HEADER_MAGIC);
    assert_eq!(header.cf, LVGL_COLOR_FORMAT_RGB565A8);
    assert_eq!(header.flags, 0);
    assert_eq!(header.w, 3);
    assert_eq!(header.h, 2);
    assert_eq!(header.stride, 8);
    assert_eq!(header.reserved_2, 0);
    assert_eq!(header.color_format().unwrap(), LvglColorFormat::Rgb565a8);
    assert_eq!(header.alpha_stride().unwrap(), Some(4));
    assert_eq!(header.expected_total_bytes().unwrap(), 36);

    // Plane 1: RGB565 bytes [12..28]
    let rgb_plane = &encoded[12..28];
    assert_eq!(
        rgb_plane,
        &[
            // Row 0: Red, Green (straight!), Transparent->0, 2 pad bytes
            0x00, 0xF8, 0xE0, 0x07, 0x00, 0x00, 0x00, 0x00,
            // Row 1: Blue, White, Black, 2 pad bytes
            0x1F, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00,
        ]
    );

    // Plane 2: A8 bytes [28..36]
    let alpha_plane = &encoded[28..36];
    assert_eq!(
        alpha_plane,
        &[
            // Row 0 alphas + 1 pad byte
            255, 128, 0, 0, // Row 1 alphas + 1 pad byte
            64, 200, 255, 0,
        ]
    );

    // Also verify 64-byte cache-line alignment for RGB565A8
    let aligned64 = encode_rgb565a8(&rgba, 3, 2, 64).expect("encode_rgb565a8 align=64");
    let hdr64 = parse_lvgl_header(&aligned64).expect("parse 64-aligned header");
    assert_eq!(hdr64.stride, 64);
    assert_eq!(hdr64.alpha_stride().unwrap(), Some(32));
    assert_eq!(aligned64.len(), 12 + 2 * 64 + 2 * 32);
    // All padding bytes in row 0 RGB plane [18..76] and row 0 A8 plane [143..172] are zero
    assert!(aligned64[12 + 6..12 + 64].iter().all(|&b| b == 0));
    assert!(
        aligned64[12 + 128 + 3..12 + 128 + 32]
            .iter()
            .all(|&b| b == 0)
    );
}

#[test]
fn parse_lvgl_header_rejects_malformed_headers() {
    assert!(matches!(
        parse_lvgl_header(&[0x19; 11]),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    let valid = encode_rgb565(&[255, 0, 0, 255], 1, 1, 1).unwrap();

    // Bad magic
    let mut bad_magic = valid.clone();
    bad_magic[0] = 0x18;
    assert!(matches!(
        parse_lvgl_header(&bad_magic),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Unsupported color format
    let mut bad_cf = valid.clone();
    bad_cf[1] = 0x10; // ARGB8888 not supported
    assert!(matches!(
        parse_lvgl_header(&bad_cf),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Non-zero flags (uncompressed formats require flags == 0)
    let mut bad_flags = valid.clone();
    bad_flags[2] = 0x01;
    assert!(matches!(
        parse_lvgl_header(&bad_flags),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Zero width
    let mut zero_w = valid.clone();
    zero_w[4] = 0;
    zero_w[5] = 0;
    assert!(matches!(
        parse_lvgl_header(&zero_w),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Non-zero reserved_2
    let mut bad_reserved = valid.clone();
    bad_reserved[10] = 1;
    assert!(matches!(
        parse_lvgl_header(&bad_reserved),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Stride smaller than w * 2
    let mut bad_stride = valid.clone();
    bad_stride[8] = 1;
    bad_stride[9] = 0;
    assert!(matches!(
        parse_lvgl_header(&bad_stride),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Odd stride for RGB565A8
    let mut odd_a8 = encode_rgb565a8(&[255, 0, 0, 255], 1, 1, 1).unwrap();
    odd_a8[8] = 3; // >= w*2 (2) but odd
    assert!(matches!(
        parse_lvgl_header(&odd_a8),
        Err(AssetError::InvalidLvglHeader(_))
    ));
}

#[test]
fn png_transcode_and_transfer_messages_validate_and_reassemble() {
    // 96x64 PNG with distinct color quadrants & semi-transparent pixels
    let mut img = RgbaImage::new(96, 64);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = if x < 48 && y < 32 {
            Rgba([255, 0, 0, 255])
        } else if x >= 48 && y < 32 {
            Rgba([0, 255, 0, 192])
        } else if x < 48 {
            Rgba([0, 0, 255, 128])
        } else {
            Rgba([255, 255, 255, 0])
        };
    }
    let png_bytes = encode_png(&img);

    for (format, target, mode, align) in [
        (
            AssetFormat::Rgb565,
            AssetTarget::Psram,
            ResizeMode::Contain,
            1,
        ),
        (
            AssetFormat::Rgb565a8,
            AssetTarget::Flash,
            ResizeMode::Cover,
            4,
        ),
        (
            AssetFormat::Rgb565a8,
            AssetTarget::Psram,
            ResizeMode::Stretch,
            64,
        ),
    ] {
        let opts = TranscodeOptions {
            target_w: 80,
            target_h: 64,
            format,
            target,
            resize_mode: mode,
            stride_align: align,
        };

        let asset = transcode_raster(&png_bytes, opts).expect("transcode_raster");
        assert_eq!(asset.width, 80);
        assert_eq!(asset.height, 64);
        assert_eq!(asset.format, format);
        assert_eq!(asset.target, target);
        assert_eq!(asset.hash16, asset.sha256_full[..16]);

        let header = parse_lvgl_header(&asset.data).expect("valid LVGL header");
        assert_eq!(header.w, 80);
        assert_eq!(header.h, 64);
        assert_eq!(header.expected_total_bytes().unwrap(), asset.data.len());

        let payloads = build_asset_transfer_messages(&asset).expect("build messages");
        // Must have Start + >=2 Chunks (asset > 2048 bytes) + Commit
        assert!(payloads.len() >= 4);

        let mut reassembled = Vec::new();
        let mut expected_offset = 0u32;

        for (i, payload) in payloads.iter().enumerate() {
            let env = Envelope::new((i as u64) + 1, None, payload.clone());
            validate_envelope(&env).expect("envelope must pass openplaten-protocol validation");

            let wire = encode_envelope(&env).expect("encode_envelope must succeed");
            let decoded = decode_envelope(&wire).expect("decode_envelope must round-trip");
            assert_eq!(decoded, env);

            match &decoded.payload {
                Payload::AssetPutStart(start) => {
                    assert_eq!(i, 0);
                    assert_eq!(start.hash16, asset.hash16);
                    assert_eq!(start.sha256_full, asset.sha256_full);
                    assert_eq!(start.fmt, format);
                    assert_eq!(start.target, target);
                    assert_eq!(start.width, 80);
                    assert_eq!(start.height, 64);
                    assert_eq!(start.total_len as usize, asset.data.len());
                }
                Payload::AssetPutChunk(chunk) => {
                    assert!(i > 0 && i < payloads.len() - 1);
                    assert_eq!(chunk.hash16, asset.hash16);
                    assert_eq!(chunk.offset, expected_offset);
                    assert!((1..=MAX_ASSET_CHUNK).contains(&chunk.data.len()));
                    reassembled.extend_from_slice(&chunk.data);
                    expected_offset += chunk.data.len() as u32;
                }
                Payload::AssetPutCommit(commit) => {
                    assert_eq!(i, payloads.len() - 1);
                    assert_eq!(commit.hash16, asset.hash16);
                }
                other => panic!("unexpected payload variant: {other:?}"),
            }
        }

        assert_eq!(reassembled, asset.data);
        let digest: [u8; 32] = Sha256::digest(&reassembled).into();
        assert_eq!(digest, asset.sha256_full);
        assert_eq!(&digest[..16], &asset.hash16);
    }
}

#[test]
fn jpeg_transcode_succeeds_and_extreme_aspect_cover_stays_bounded() {
    // 256x16 extreme aspect ratio image transcoded with Cover to 64x64
    let mut img = RgbaImage::new(256, 16);
    for (x, _y, px) in img.enumerate_pixels_mut() {
        // Center region green, outer edges red
        *px = if (120..136).contains(&x) {
            Rgba([0, 255, 0, 255])
        } else {
            Rgba([255, 0, 0, 255])
        };
    }

    let mut jpeg_buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .to_rgb8()
        .write_to(&mut jpeg_buf, ImageFormat::Jpeg)
        .expect("JPEG encode");

    let opts = TranscodeOptions {
        target_w: 64,
        target_h: 64,
        format: AssetFormat::Rgb565,
        target: AssetTarget::Psram,
        resize_mode: ResizeMode::Cover,
        stride_align: DEFAULT_STRIDE_ALIGN,
    };

    let asset = transcode_raster(jpeg_buf.get_ref(), opts).expect("transcode JPEG");
    let hdr = parse_lvgl_header(&asset.data).expect("valid LVGL header");
    assert_eq!(hdr.w, 64);
    assert_eq!(hdr.h, 64);
    assert_eq!(hdr.stride, 128);
    assert_eq!(asset.data.len(), 12 + 64 * 128);
}

#[test]
fn svg_transcodes_to_valid_transparent_rgb565a8_asset() {
    // 64x64 transparent SVG with an opaque pure red circle in the center
    // and a 50%-opacity pure blue square in the bottom-right corner.
    let svg =
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
        <circle cx="32" cy="32" r="16" fill="#ff0000" />
        <rect x="48" y="48" width="12" height="12" fill="#0000ff" fill-opacity="0.5" />
    </svg>"##;

    let opts = TranscodeOptions {
        target_w: 64,
        target_h: 64,
        format: AssetFormat::Rgb565a8,
        target: AssetTarget::Flash,
        resize_mode: ResizeMode::Contain,
        stride_align: 4,
    };

    let asset = transcode_svg(svg, opts).expect("transcode_svg");
    assert_eq!(asset.width, 64);
    assert_eq!(asset.height, 64);
    assert_eq!(asset.format, AssetFormat::Rgb565a8);
    assert_eq!(asset.hash16, asset.sha256_full[..16]);

    let hdr = parse_lvgl_header(&asset.data).expect("parse header");
    assert_eq!(hdr.cf, LVGL_COLOR_FORMAT_RGB565A8);
    assert_eq!(hdr.stride, 128);
    assert_eq!(hdr.alpha_stride().unwrap(), Some(64));
    assert_eq!(hdr.expected_total_bytes().unwrap(), asset.data.len());

    let rgb_plane = &asset.data[LVGL_IMAGE_HEADER_SIZE..LVGL_IMAGE_HEADER_SIZE + 64 * 128];
    let alpha_plane = &asset.data[LVGL_IMAGE_HEADER_SIZE + 64 * 128..];

    // Top-left corner (0, 0) must be completely transparent
    assert_eq!(alpha_plane[0], 0);
    assert_eq!(u16::from_le_bytes([rgb_plane[0], rgb_plane[1]]), 0x0000);

    // Center pixel (32, 32) must be opaque pure red (0xF800)
    let center_rgb_off = 32 * 128 + 32 * 2;
    let center_alpha = alpha_plane[32 * 64 + 32];
    let center_rgb = u16::from_le_bytes([rgb_plane[center_rgb_off], rgb_plane[center_rgb_off + 1]]);
    assert_eq!(center_alpha, 255);
    assert_eq!(center_rgb, 0xF800);

    // Semi-transparent blue square at (54, 54): alpha ~128, straight blue demultiplied cleanly (0x001F)
    let blue_rgb_off = 54 * 128 + 54 * 2;
    let blue_alpha = alpha_plane[54 * 64 + 54];
    let blue_rgb = u16::from_le_bytes([rgb_plane[blue_rgb_off], rgb_plane[blue_rgb_off + 1]]);
    assert!(
        (120..=136).contains(&blue_alpha),
        "expected ~50% alpha, got {blue_alpha}"
    );
    assert_eq!(
        blue_rgb, 0x001F,
        "demultiplied straight blue should stay pure 0x001F, got 0x{blue_rgb:04X}"
    );

    // Verify transfer messages validate cleanly
    let msgs = build_asset_transfer_messages(&asset).expect("build SVG transfer messages");
    for (idx, payload) in msgs.into_iter().enumerate() {
        let env = Envelope::new((idx as u64) + 1, None, payload);
        validate_envelope(&env).expect("SVG asset envelope must validate");
    }
}

#[test]
fn rejects_decompression_bombs_oversized_inputs_and_invalid_options() {
    let valid_opts = TranscodeOptions::new(64, 64, AssetFormat::Rgb565, AssetTarget::Psram);

    // Empty inputs
    assert!(matches!(
        transcode_raster(&[], valid_opts),
        Err(AssetError::EmptyInput)
    ));
    assert!(matches!(
        transcode_svg(&[], valid_opts),
        Err(AssetError::EmptyInput)
    ));

    // Input exceeding MAX_INPUT_BYTES
    let huge = vec![0u8; MAX_INPUT_BYTES + 1];
    assert!(matches!(
        transcode_raster(&huge, valid_opts),
        Err(AssetError::InputTooLarge { .. })
    ));
    assert!(matches!(
        transcode_svg(&huge, valid_opts),
        Err(AssetError::InputTooLarge { .. })
    ));

    // PNG header decompression bomb (declares 5000x5000 in 33 bytes!)
    let bomb = crafted_png_header_bomb(MAX_SOURCE_DIM + 1, MAX_SOURCE_DIM + 1);
    assert!(matches!(
        transcode_raster(&bomb, valid_opts),
        Err(AssetError::SourceDimensionsOutOfBounds {
            width: 4097,
            height: 4097,
            max: MAX_SOURCE_DIM
        })
    ));

    // Oversized SVG viewport
    let big_svg =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="5000" height="5000"><rect width="10" height="10"/></svg>"#;
    assert!(matches!(
        transcode_svg(big_svg, valid_opts),
        Err(AssetError::SourceDimensionsOutOfBounds { .. })
    ));

    // Malformed SVG
    assert!(matches!(
        transcode_svg(b"<not valid svg", valid_opts),
        Err(AssetError::SvgRender(_))
    ));

    // Invalid target dimensions
    for (w, h) in [
        (0, 64),
        (64, 0),
        (MAX_TARGET_W + 1, 64),
        (64, MAX_TARGET_H + 1),
    ] {
        let bad_opts = TranscodeOptions::new(w, h, AssetFormat::Rgb565, AssetTarget::Psram);
        assert!(matches!(
            transcode_raster(&[1, 2, 3], bad_opts),
            Err(AssetError::InvalidTargetDimensions { .. })
        ));
    }

    // Invalid stride alignments
    for bad_align in [0, 3, 5, 128] {
        let mut bad_opts = valid_opts;
        bad_opts.stride_align = bad_align;
        assert!(matches!(
            transcode_raster(&[1, 2, 3], bad_opts),
            Err(AssetError::InvalidStrideAlign { .. })
        ));
    }

    // Unsupported compressed formats
    for unsupported in [AssetFormat::Rgb565Lz4, AssetFormat::Rgb565a8Lz4] {
        let bad_opts = TranscodeOptions::new(32, 32, unsupported, AssetTarget::Psram);
        assert!(matches!(
            transcode_raster(&[1, 2, 3], bad_opts),
            Err(AssetError::UnsupportedFormat(fmt)) if fmt == unsupported
        ));
    }

    // Tampered EncodedAsset rejected by build_asset_transfer_messages
    let mut tampered = EncodedAsset {
        hash16: [0xAA; 16],
        sha256_full: [0xAA; 32],
        format: AssetFormat::Rgb565,
        target: AssetTarget::Psram,
        width: 2,
        height: 2,
        data: encode_rgb565(&[0u8; 16], 2, 2, 1).unwrap(),
    };
    assert!(matches!(
        build_asset_transfer_messages(&tampered),
        Err(AssetError::HashMismatch)
    ));
    tampered.data.clear();
    assert!(matches!(
        build_asset_transfer_messages(&tampered),
        Err(AssetError::EmptyAsset)
    ));
}

fn make_test_asset(fill: u8, size: u16) -> EncodedAsset {
    let rgba = vec![fill; usize::from(size) * usize::from(size) * 4];
    let data = encode_rgb565(&rgba, size, size, 1).unwrap();
    let sha256_full: [u8; 32] = Sha256::digest(&data).into();
    let mut hash16 = [0u8; 16];
    hash16.copy_from_slice(&sha256_full[..16]);
    EncodedAsset {
        hash16,
        sha256_full,
        format: AssetFormat::Rgb565,
        target: AssetTarget::Psram,
        width: size,
        height: size,
        data,
    }
}

#[test]
fn lru_cache_hit_promotion_and_eviction_behavior() {
    let opts = TranscodeOptions::new(8, 8, AssetFormat::Rgb565, AssetTarget::Psram);
    let key_a = AssetCacheKey::from_source(b"icon-a", opts);
    let key_b = AssetCacheKey::from_source(b"icon-b", opts);
    let key_c = AssetCacheKey::from_source(b"icon-c", opts);

    // Entry-count LRU eviction
    let mut cache = AssetCache::new(2, 1024 * 1024);
    assert!(cache.is_empty());

    let asset_a = Arc::new(make_test_asset(10, 8));
    let asset_b = Arc::new(make_test_asset(20, 8));
    let asset_c = Arc::new(make_test_asset(30, 8));

    assert!(cache.insert(key_a, Arc::clone(&asset_a)));
    assert!(cache.insert(key_b, Arc::clone(&asset_b)));
    assert_eq!(cache.len(), 2);

    // Touch A so B becomes least-recently-used
    let hit_a = cache.get(&key_a).expect("hit A");
    assert_eq!(hit_a.sha256_full, asset_a.sha256_full);
    assert_eq!(cache.hits(), 1);
    assert_eq!(cache.misses(), 0);

    // Insert C -> evicts B, keeps A and C
    assert!(cache.insert(key_c, Arc::clone(&asset_c)));
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.evictions(), 1);
    assert!(cache.get(&key_b).is_none());
    assert_eq!(cache.misses(), 1);
    assert!(cache.peek(&key_a).is_some());
    assert!(cache.peek(&key_c).is_some());

    // Byte-budget eviction: each 8x8 RGB565 asset is 12 + 128 = 140 bytes
    let mut byte_cache = AssetCache::new(16, 280);
    assert!(byte_cache.insert(key_a, Arc::clone(&asset_a)));
    assert!(byte_cache.insert(key_b, Arc::clone(&asset_b)));
    assert_eq!(byte_cache.total_bytes(), 280);

    // Inserting C (140 bytes) must evict A to stay <= 280 bytes
    assert!(byte_cache.insert(key_c, Arc::clone(&asset_c)));
    assert_eq!(byte_cache.total_bytes(), 280);
    assert_eq!(byte_cache.evictions(), 1);
    assert!(byte_cache.peek(&key_a).is_none());
    assert!(byte_cache.peek(&key_b).is_some());
    assert!(byte_cache.peek(&key_c).is_some());

    // Oversized item (> max_bytes) must NOT store and must NOT wipe existing entries
    let giant = Arc::new(make_test_asset(99, 32)); // 12 + 2048 = 2060 bytes > 280
    let key_giant = AssetCacheKey::from_source(b"giant", opts);
    assert!(!byte_cache.insert(key_giant, giant));
    assert_eq!(byte_cache.len(), 2);
    assert!(byte_cache.peek(&key_b).is_some());
    assert!(byte_cache.peek(&key_c).is_some());
}

#[test]
fn lru_cache_get_or_try_insert_updates_remove_and_disabled_mode() {
    let opts = TranscodeOptions::new(8, 8, AssetFormat::Rgb565, AssetTarget::Psram);
    let key_a = AssetCacheKey::from_source(b"icon-a", opts);
    let key_b = AssetCacheKey::from_source(b"icon-b", opts);
    let key_c = AssetCacheKey::from_source(b"icon-c", opts);

    let asset_a = Arc::new(make_test_asset(10, 8));
    let asset_b = Arc::new(make_test_asset(20, 8));
    let asset_c = Arc::new(make_test_asset(30, 8));

    // get_or_try_insert_with runs producer only once per (source, opts)
    let calls = AtomicUsize::new(0);
    let mut compute_cache = AssetCache::default();
    let opts_a8 = TranscodeOptions::new(8, 8, AssetFormat::Rgb565a8, AssetTarget::Flash);
    let key_same_src_diff_opts = AssetCacheKey::from_source(b"icon-a", opts_a8);

    let first = compute_cache
        .get_or_try_insert_with(key_a, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(make_test_asset(42, 8))
        })
        .expect("first compute");
    let second = compute_cache
        .get_or_try_insert_with(key_a, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(make_test_asset(99, 8))
        })
        .expect("cache hit");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(&first, &second));

    // Different TranscodeOptions with same source bytes must not collide
    let third = compute_cache
        .get_or_try_insert_with(key_same_src_diff_opts, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(make_test_asset(77, 8))
        })
        .expect("different options miss");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_ne!(first.sha256_full, third.sha256_full);

    // Disabled cache (0 capacity) acts cleanly as no-op
    let mut disabled = AssetCache::new(0, 0);
    assert!(!disabled.insert(key_a, Arc::clone(&asset_a)));
    assert!(disabled.is_empty());
    assert!(disabled.get(&key_a).is_none());

    // Update existing key with larger asset triggers byte-budget eviction of older entry,
    // plus remove() and clear() maintain exact byte accounting.
    let mut update_cache = AssetCache::new(4, 300);
    assert!(update_cache.insert(key_a, Arc::clone(&asset_a))); // 140 B
    assert!(update_cache.insert(key_b, Arc::clone(&asset_b))); // 140 B (total 280 B)
    let bigger_a = Arc::new(make_test_asset(55, 10)); // 12 + 200 = 212 B
    assert!(update_cache.insert(key_a, Arc::clone(&bigger_a))); // promotes A, evicts B -> 212 B
    assert_eq!(update_cache.len(), 1);
    assert_eq!(update_cache.total_bytes(), 212);
    assert!(update_cache.peek(&key_b).is_none());
    assert_eq!(
        update_cache.remove(&key_a).unwrap().sha256_full,
        bigger_a.sha256_full
    );
    assert!(update_cache.is_empty());
    assert_eq!(update_cache.total_bytes(), 0);
    assert!(update_cache.insert(key_c, Arc::clone(&asset_c)));
    update_cache.clear();
    assert!(update_cache.is_empty());
    assert_eq!(update_cache.total_bytes(), 0);
}

#[test]
fn chunk_boundaries_webp_and_encoder_edge_cases() {
    // WebP lossless round-trip through transcode_raster
    let mut img = RgbaImage::new(32, 32);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = if (x + y) % 2 == 0 {
            Rgba([255, 0, 0, 255])
        } else {
            Rgba([0, 0, 0, 0])
        };
    }
    let mut webp_buf = Cursor::new(Vec::new());
    img.write_to(&mut webp_buf, ImageFormat::WebP)
        .expect("WebP encode");

    let opts = TranscodeOptions::new(32, 32, AssetFormat::Rgb565a8, AssetTarget::Flash);
    let asset = transcode_raster(webp_buf.get_ref(), opts).expect("transcode WebP");
    let hdr = parse_lvgl_header(&asset.data).expect("valid WebP header");
    assert_eq!(hdr.w, 32);
    assert_eq!(hdr.h, 32);
    assert_eq!(hdr.cf, LVGL_COLOR_FORMAT_RGB565A8);

    // Exact MAX_ASSET_CHUNK boundary (2048 bytes):
    // 12-byte header + 2036 bytes pixel data = 2048 bytes -> exactly 1 chunk!
    // 1018 x 1 RGB565 (align=1): 12 + 2036 = 2048 bytes.
    let rgba_exact = vec![0xFFu8; 1018 * 4];
    let data_exact = encode_rgb565(&rgba_exact, 1018, 1, 1).unwrap();
    assert_eq!(data_exact.len(), MAX_ASSET_CHUNK);
    let sha_exact: [u8; 32] = Sha256::digest(&data_exact).into();
    let mut hash16_exact = [0u8; 16];
    hash16_exact.copy_from_slice(&sha_exact[..16]);
    let exact_asset = EncodedAsset {
        hash16: hash16_exact,
        sha256_full: sha_exact,
        format: AssetFormat::Rgb565,
        target: AssetTarget::Psram,
        width: 1018,
        height: 1,
        data: data_exact,
    };
    let msgs_exact = build_asset_transfer_messages(&exact_asset).unwrap();
    assert_eq!(msgs_exact.len(), 3); // Start + 1 Chunk (2048B) + Commit
    for (i, payload) in msgs_exact.into_iter().enumerate() {
        validate_envelope(&Envelope::new((i as u64) + 1, None, payload)).unwrap();
    }

    // One pixel wider (1019 x 1 RGB565 -> 2050 bytes -> 2 chunks: 2048B + 2B)
    let rgba_over = vec![0xFFu8; 1019 * 4];
    let data_over = encode_rgb565(&rgba_over, 1019, 1, 1).unwrap();
    assert_eq!(data_over.len(), MAX_ASSET_CHUNK + 2);
    let sha_over: [u8; 32] = Sha256::digest(&data_over).into();
    let mut hash16_over = [0u8; 16];
    hash16_over.copy_from_slice(&sha_over[..16]);
    let over_asset = EncodedAsset {
        hash16: hash16_over,
        sha256_full: sha_over,
        format: AssetFormat::Rgb565,
        target: AssetTarget::Psram,
        width: 1019,
        height: 1,
        data: data_over,
    };
    let msgs_over = build_asset_transfer_messages(&over_asset).unwrap();
    assert_eq!(msgs_over.len(), 4); // Start + 2 Chunks + Commit
    for (i, payload) in msgs_over.into_iter().enumerate() {
        validate_envelope(&Envelope::new((i as u64) + 1, None, payload)).unwrap();
    }

    // Wrong RGBA buffer length rejected
    assert!(matches!(
        encode_rgb565(&[0u8; 12], 2, 2, 1),
        Err(AssetError::InvalidRgbaBufferLen {
            actual: 12,
            expected: 16,
            width: 2,
            height: 2
        })
    ));
    assert!(matches!(
        encode_rgb565a8(&[0u8; 15], 2, 2, 1),
        Err(AssetError::InvalidRgbaBufferLen {
            actual: 15,
            expected: 16,
            width: 2,
            height: 2
        })
    ));
}

#[test]
fn svg_security_blocks_svgz_lfi_unc_data_uri_subnormals_and_use_fanout() {
    let opts = TranscodeOptions::new(32, 32, AssetFormat::Rgb565a8, AssetTarget::Psram);

    // 1. Gzip-compressed SVGZ rejected before usvg inflation
    let svgz_magic = [0x1F, 0x8B, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert!(matches!(
        transcode_svg(&svgz_magic, opts),
        Err(AssetError::SvgRender(_))
    ));

    // 2. Oversized SVG exceeding MAX_SVG_INPUT_BYTES (1 MiB) rejected
    let oversized_svg = vec![b' '; MAX_SVG_INPUT_BYTES + 1];
    assert!(matches!(
        transcode_svg(&oversized_svg, opts),
        Err(AssetError::InputTooLarge {
            max: MAX_SVG_INPUT_BYTES,
            ..
        })
    ));

    // 3. External file LFI, Windows UNC NTLM leak, and embedded data: raster bomb all blocked
    let hostile_hrefs_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 32 32">
        <image href="C:\Windows\win.ini" x="0" y="0" width="32" height="32" />
        <image href="\\127.0.0.1\nonexistent\leak.png" x="0" y="0" width="32" height="32" />
        <image href="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC" x="0" y="0" width="32" height="32" />
    </svg>"#;
    let safe_asset = transcode_svg(hostile_hrefs_svg, opts)
        .expect("hostile image hrefs should be safely ignored");
    // Every pixel must remain fully transparent (none of the images loaded/decoded)
    let pixel_bytes = &safe_asset.data[LVGL_IMAGE_HEADER_SIZE..];
    assert!(
        pixel_bytes.iter().all(|&b| b == 0),
        "blocked <image> elements must not paint any pixels"
    );

    // 4. Subnormal / sub-pixel SVG dimensions rejected before computing transforms
    let subnormal_svg =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="1e-38" height="1e-38"><rect width="1" height="1"/></svg>"#;
    assert!(matches!(
        transcode_svg(subnormal_svg, opts),
        Err(AssetError::SourceDimensionsOutOfBounds { .. })
    ));

    let tiny_svg =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="0.5" height="32"><rect width="1" height="1"/></svg>"#;
    assert!(matches!(
        transcode_svg(tiny_svg, opts),
        Err(AssetError::SourceDimensionsOutOfBounds { .. })
    ));

    // 5. <use> exponential fan-out exceeding MAX_SVG_NODES (4096) rejected before render
    let fanout_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
        <defs>
            <rect id="n0" width="1" height="1" fill="#ff0000" />
            <g id="n1">
                <use href="#n0"/><use href="#n0"/><use href="#n0"/><use href="#n0"/>
                <use href="#n0"/><use href="#n0"/><use href="#n0"/><use href="#n0"/>
            </g>
            <g id="n2">
                <use href="#n1"/><use href="#n1"/><use href="#n1"/><use href="#n1"/>
                <use href="#n1"/><use href="#n1"/><use href="#n1"/><use href="#n1"/>
            </g>
            <g id="n3">
                <use href="#n2"/><use href="#n2"/><use href="#n2"/><use href="#n2"/>
                <use href="#n2"/><use href="#n2"/><use href="#n2"/><use href="#n2"/>
            </g>
            <g id="n4">
                <use href="#n3"/><use href="#n3"/><use href="#n3"/><use href="#n3"/>
                <use href="#n3"/><use href="#n3"/><use href="#n3"/><use href="#n3"/>
            </g>
        </defs>
        <use href="#n4" />
    </svg>"##;
    assert!(matches!(
        transcode_svg(fanout_svg, opts),
        Err(AssetError::SvgRender(_))
    ));
}

#[test]
fn svg_prescan_blocks_patterns_and_excessive_use_elements() {
    let opts = TranscodeOptions::new(32, 32, AssetFormat::Rgb565a8, AssetTarget::Psram);

    // <pattern> elements rejected pre-parse (case-insensitive & namespace-prefixed)
    let pattern_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
        <defs>
            <pattern id="p" width="4" height="4" patternUnits="userSpaceOnUse">
                <rect width="2" height="2" fill="#ff0000" />
            </pattern>
        </defs>
        <rect width="32" height="32" fill="url(#p)" />
    </svg>"##;
    assert!(matches!(
        transcode_svg(pattern_svg, opts),
        Err(AssetError::SvgRender(msg)) if msg.contains("pattern")
    ));

    let namespaced_pattern_svg =
        br#"<svg:svg xmlns:svg="http://www.w3.org/2000/svg" width="32" height="32">
        <svg:PATTERN id="p" width="4" height="4" />
    </svg:svg>"#;
    assert!(matches!(
        transcode_svg(namespaced_pattern_svg, opts),
        Err(AssetError::SvgRender(msg)) if msg.contains("pattern")
    ));

    // > MAX_SVG_USE_ELEMENTS (128) raw <use> occurrences rejected pre-parse
    let mut too_many_uses = String::from(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><defs><rect id="r" width="1" height="1" fill="#ff0000"/></defs>"##,
    );
    for _ in 0..=MAX_SVG_USE_ELEMENTS {
        too_many_uses.push_str(r##"<USE href="#r"/>"##);
    }
    too_many_uses.push_str("</svg>");
    assert!(matches!(
        transcode_svg(too_many_uses.as_bytes(), opts),
        Err(AssetError::SvgRender(msg)) if msg.contains("<use>")
    ));

    // Exact boundary: MAX_SVG_USE_ELEMENTS (128) flat <use> elements succeeds
    let mut exact_uses = String::from(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><defs><rect id="r" width="1" height="1" fill="#ff0000"/></defs>"##,
    );
    for _ in 0..MAX_SVG_USE_ELEMENTS {
        exact_uses.push_str(r##"<use href="#r"/>"##);
    }
    exact_uses.push_str("</svg>");
    assert!(transcode_svg(exact_uses.as_bytes(), opts).is_ok());
}

#[test]
fn build_asset_transfer_messages_rejects_tampered_lvgl_headers() {
    let rehash = |mut asset: EncodedAsset| -> EncodedAsset {
        let sha: [u8; 32] = Sha256::digest(&asset.data).into();
        asset.sha256_full = sha;
        asset.hash16.copy_from_slice(&sha[..16]);
        asset
    };

    let base = make_test_asset(0x80, 8);
    assert!(build_asset_transfer_messages(&base).is_ok());

    // Header format mismatch (RGB565 header inside asset claiming RGB565A8)
    let mut wrong_fmt = base.clone();
    wrong_fmt.format = AssetFormat::Rgb565a8;
    assert!(matches!(
        build_asset_transfer_messages(&rehash(wrong_fmt)),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Header dimensions mismatch (header says 8x8, struct claims 4x8)
    let mut wrong_dims = base.clone();
    wrong_dims.width = 4;
    assert!(matches!(
        build_asset_transfer_messages(&rehash(wrong_dims)),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Payload length mismatch (trailing extra byte appended to valid LVGL payload)
    let mut extra_byte = base.clone();
    extra_byte.data.push(0x00);
    assert!(matches!(
        build_asset_transfer_messages(&rehash(extra_byte)),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Non-zero flags in header rejected even with valid hash
    let mut nonzero_flags = base.clone();
    nonzero_flags.data[2] = 0x01;
    assert!(matches!(
        build_asset_transfer_messages(&rehash(nonzero_flags)),
        Err(AssetError::InvalidLvglHeader(_))
    ));

    // Dimensions exceeding MAX_TARGET_W / MAX_TARGET_H rejected
    let mut over_max_w = base;
    over_max_w.width = MAX_TARGET_W + 1;
    assert!(matches!(
        build_asset_transfer_messages(&over_max_w),
        Err(AssetError::InvalidTargetDimensions { .. })
    ));
}
