//! Hub-side LVGL v9.3 asset transcoder and bounded content-addressed store
//! (`docs/ARCHITECTURE.md` §5.2).
//!
//! Wraps [`openplaten_assets::AssetCache`] so the Hub can ingest PNG/JPEG/WebP/SVG bytes (capped at
//! [`MAX_HUB_ASSET_UPLOAD_BYTES`] = 4 MiB plus all `openplaten-assets` decompression-bomb and SVG
//! complexity limits), transcode them to LVGL v9.3 `RGB565` / planar `RGB565A8`, index them
//! by `hash16: [u8; 16]`, and expose deterministic metadata to the Control API and per-deck
//! Bulk-lane asset uploaders.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use openplaten_assets::{
    AssetCache, AssetCacheKey, AssetError, EncodedAsset, MAX_TARGET_H, MAX_TARGET_W, ResizeMode,
    TranscodeOptions, transcode_raster, transcode_svg,
};
use openplaten_protocol::{AssetFormat, AssetTarget};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum raw image/SVG upload size accepted by the Hub asset store (4 MiB).
pub const MAX_HUB_ASSET_UPLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Maximum transcoded LVGL binary size accepted for a single asset (512 KiB), matching
/// firmware's 1 MiB PSRAM cache pool so oversized assets fail fast at upload time.
pub const MAX_ENCODED_ASSET_BYTES: usize = 512 * 1024;

/// Default maximum asset width/height in pixels when omitted by API callers.
pub const DEFAULT_ASSET_MAX_DIM: u16 = 96;

/// Errors returned while ingesting, parsing, or transcoding Hub assets.
#[derive(Debug, Error)]
pub enum HubAssetError {
    /// Raw upload was empty.
    #[error("asset upload payload is empty")]
    EmptyUpload,

    /// Raw upload exceeded [`MAX_HUB_ASSET_UPLOAD_BYTES`].
    #[error("asset upload size {size} exceeds maximum {max} bytes")]
    UploadTooLarge { size: usize, max: usize },

    /// Unsupported or malformed MIME type.
    #[error("unsupported asset MIME type `{0}`")]
    UnsupportedMime(String),

    /// Invalid requested LVGL format string.
    #[error("unsupported LVGL format `{0}` (expected `rgb565` or `rgb565a8`)")]
    InvalidFormat(String),

    /// Invalid requested device cache target string.
    #[error("unsupported asset target `{0}` (expected `flash` or `psram`)")]
    InvalidTarget(String),

    /// Invalid `hash16` hex string.
    #[error("invalid hash16 hex `{0}` (expected 32 hex characters)")]
    InvalidHash16(String),

    /// Requested target dimensions were out of bounds.
    #[error("invalid target dimensions {width}x{height} (must be 1..={max_w} x 1..={max_h})")]
    InvalidDimensions {
        width: u16,
        height: u16,
        max_w: u16,
        max_h: u16,
    },

    /// Underlying `openplaten-assets` transcoding or safety error.
    #[error("asset transcode error: {0}")]
    Transcode(#[from] AssetError),

    /// Encoded asset exceeded the single-asset device PSRAM budget ([`MAX_ENCODED_ASSET_BYTES`]).
    #[error("encoded asset size {byte_len} exceeds device single-asset limit of {max_bytes} bytes")]
    EncodedAssetTooLarge { byte_len: usize, max_bytes: usize },

    /// Encoded asset exceeded the bounded LRU cache capacity.
    #[error("encoded asset size {byte_len} exceeds asset cache capacity {max_bytes} bytes")]
    CacheCapacityExceeded { byte_len: usize, max_bytes: usize },

    /// Internal asset cache mutex was poisoned.
    #[error("asset store mutex poisoned")]
    LockPoisoned,
}

/// Public metadata describing a transcoded LVGL asset cached by the Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetMetadata {
    /// 16-byte content-addressed cache key encoded as 32 lowercase hex characters.
    #[serde(rename = "hash16")]
    pub hash16_hex: String,
    /// Asset width in pixels.
    pub width: u16,
    /// Asset height in pixels.
    pub height: u16,
    /// LVGL v9.3 color format (`"rgb565"` or `"rgb565a8"`).
    pub format: String,
    /// Total encoded LVGL binary length in bytes (12-byte header + pixel planes).
    pub byte_len: usize,
}

impl AssetMetadata {
    /// Construct metadata from an [`EncodedAsset`].
    #[must_use]
    pub fn from_encoded(asset: &EncodedAsset) -> Self {
        Self {
            hash16_hex: hex::encode(asset.hash16),
            width: asset.width,
            height: asset.height,
            format: format_name(asset.format).to_owned(),
            byte_len: asset.data.len(),
        }
    }
}

/// Parameters controlling how raw image/SVG bytes are transcoded into an LVGL asset.
#[derive(Debug, Clone)]
pub struct IngestAssetOptions {
    /// Target canvas width in pixels (`1..=MAX_TARGET_W`).
    pub max_width: u16,
    /// Target canvas height in pixels (`1..=MAX_TARGET_H`).
    pub max_height: u16,
    /// Optional MIME hint (`image/png`, `image/jpeg`, `image/webp`, `image/svg+xml`).
    pub mime: Option<String>,
    /// Optional explicit output pixel format (`Rgb565` or `Rgb565a8`).
    /// Defaults to `Rgb565` for JPEG and `Rgb565a8` for PNG/WebP/SVG.
    pub format: Option<AssetFormat>,
    /// Target device storage (`AssetTarget::Flash` default for icons; `AssetTarget::Psram` for ephemeral).
    pub target: AssetTarget,
    /// Resize/fit strategy (default [`ResizeMode::Contain`]).
    pub resize_mode: ResizeMode,
}

impl Default for IngestAssetOptions {
    fn default() -> Self {
        Self {
            max_width: DEFAULT_ASSET_MAX_DIM,
            max_height: DEFAULT_ASSET_MAX_DIM,
            mime: None,
            format: None,
            target: AssetTarget::Flash,
            resize_mode: ResizeMode::Contain,
        }
    }
}

#[derive(Debug)]
struct AssetStoreInner {
    cache: AssetCache,
    by_hash16: HashMap<[u8; 16], AssetCacheKey>,
}

/// Thread-safe Hub asset store wrapping [`openplaten_assets::AssetCache`] with `hash16` lookup.
///
/// Synchronous mutex is NEVER held during CPU-intensive transcoding or across `.await`.
#[derive(Debug)]
pub struct HubAssetStore {
    inner: Mutex<AssetStoreInner>,
}

impl Default for HubAssetStore {
    fn default() -> Self {
        Self::new(AssetCache::default())
    }
}

impl HubAssetStore {
    /// Create a [`HubAssetStore`] backed by a custom-sized [`AssetCache`].
    #[must_use]
    pub fn new(cache: AssetCache) -> Self {
        Self {
            inner: Mutex::new(AssetStoreInner {
                cache,
                by_hash16: HashMap::new(),
            }),
        }
    }

    /// Ingest raw PNG, JPEG, WebP, or SVG bytes, transcode them into an LVGL v9.3 binary asset,
    /// store them in the bounded LRU cache indexed by `hash16`, and return [`AssetMetadata`].
    ///
    /// Call from `tokio::task::spawn_blocking` in async handlers so heavy image/SVG decoding
    /// never blocks the Tokio runtime.
    pub fn ingest(
        &self,
        raw_bytes: &[u8],
        opts: &IngestAssetOptions,
    ) -> Result<AssetMetadata, HubAssetError> {
        if raw_bytes.is_empty() {
            return Err(HubAssetError::EmptyUpload);
        }
        if raw_bytes.len() > MAX_HUB_ASSET_UPLOAD_BYTES {
            return Err(HubAssetError::UploadTooLarge {
                size: raw_bytes.len(),
                max: MAX_HUB_ASSET_UPLOAD_BYTES,
            });
        }
        if opts.max_width == 0
            || opts.max_height == 0
            || opts.max_width > MAX_TARGET_W
            || opts.max_height > MAX_TARGET_H
        {
            return Err(HubAssetError::InvalidDimensions {
                width: opts.max_width,
                height: opts.max_height,
                max_w: MAX_TARGET_W,
                max_h: MAX_TARGET_H,
            });
        }

        let kind = classify_source(raw_bytes, opts.mime.as_deref())?;
        let output_format = opts.format.unwrap_or(match kind {
            SourceKind::Jpeg => AssetFormat::Rgb565,
            SourceKind::PngOrWebp | SourceKind::Svg => AssetFormat::Rgb565a8,
        });

        let mut transcode_opts =
            TranscodeOptions::new(opts.max_width, opts.max_height, output_format, opts.target);
        transcode_opts.resize_mode = opts.resize_mode;
        let _ = transcode_opts.validate()?;

        let cache_key = AssetCacheKey::from_source(raw_bytes, transcode_opts);

        // Fast path: cache hit without re-decoding.
        {
            let mut guard = self.inner.lock().map_err(|_| HubAssetError::LockPoisoned)?;
            if let Some(hit) = guard.cache.get(&cache_key) {
                guard.by_hash16.insert(hit.hash16, cache_key);
                return Ok(AssetMetadata::from_encoded(&hit));
            }
        }

        // Slow path: decode + transcode WITHOUT holding the mutex.
        let encoded = match kind {
            SourceKind::Svg => transcode_svg(raw_bytes, transcode_opts)?,
            SourceKind::Jpeg | SourceKind::PngOrWebp => {
                transcode_raster(raw_bytes, transcode_opts)?
            }
        };

        let byte_len = encoded.data.len();
        if byte_len > MAX_ENCODED_ASSET_BYTES {
            return Err(HubAssetError::EncodedAssetTooLarge {
                byte_len,
                max_bytes: MAX_ENCODED_ASSET_BYTES,
            });
        }

        let meta = AssetMetadata::from_encoded(&encoded);
        let arc_asset = Arc::new(encoded);

        {
            let mut guard = self.inner.lock().map_err(|_| HubAssetError::LockPoisoned)?;
            if !guard.cache.insert(cache_key, Arc::clone(&arc_asset)) {
                return Err(HubAssetError::CacheCapacityExceeded {
                    byte_len,
                    max_bytes: guard.cache.max_bytes(),
                });
            }
            guard.by_hash16.insert(arc_asset.hash16, cache_key);
            // Prune any index entries whose underlying LRU slot was evicted.
            prune_evicted_keys(&mut guard);
        }

        Ok(meta)
    }

    /// Insert an already-encoded [`EncodedAsset`] directly (useful for startup reload or tests).
    pub fn insert_encoded(&self, asset: EncodedAsset) -> Result<AssetMetadata, HubAssetError> {
        let byte_len = asset.data.len();
        if byte_len > MAX_ENCODED_ASSET_BYTES {
            return Err(HubAssetError::EncodedAssetTooLarge {
                byte_len,
                max_bytes: MAX_ENCODED_ASSET_BYTES,
            });
        }

        let meta = AssetMetadata::from_encoded(&asset);
        let hash16 = asset.hash16;
        let opts = TranscodeOptions::new(asset.width, asset.height, asset.format, asset.target);
        let key = AssetCacheKey::new(asset.sha256_full, opts);
        let arc = Arc::new(asset);

        {
            let mut guard = self.inner.lock().map_err(|_| HubAssetError::LockPoisoned)?;
            if !guard.cache.insert(key, arc) {
                return Err(HubAssetError::CacheCapacityExceeded {
                    byte_len,
                    max_bytes: guard.cache.max_bytes(),
                });
            }
            guard.by_hash16.insert(hash16, key);
            prune_evicted_keys(&mut guard);
        }
        Ok(meta)
    }

    /// Look up a transcoded asset by its 16-byte `hash16` cache key, promoting LRU recency.
    #[must_use]
    pub fn get_by_hash16(&self, hash16: &[u8; 16]) -> Option<Arc<EncodedAsset>> {
        let mut guard = self.inner.lock().ok()?;
        let &key = guard.by_hash16.get(hash16)?;
        if let Some(asset) = guard.cache.get(&key) {
            return Some(asset);
        }
        guard.by_hash16.remove(hash16);
        None
    }

    /// Return deterministically sorted metadata for all currently cached assets.
    #[must_use]
    pub fn list_metadata(&self) -> Vec<AssetMetadata> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        prune_evicted_keys(&mut guard);

        let mut out = Vec::with_capacity(guard.by_hash16.len());
        for key in guard.by_hash16.values() {
            if let Some(asset) = guard.cache.peek(key) {
                out.push(AssetMetadata::from_encoded(&asset));
            }
        }
        out.sort_by(|a, b| a.hash16_hex.cmp(&b.hash16_hex));
        out
    }

    /// Number of assets currently available in the store.
    #[must_use]
    pub fn len(&self) -> usize {
        self.list_metadata().len()
    }

    /// Returns `true` if no assets are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn prune_evicted_keys(guard: &mut AssetStoreInner) {
    let cache = &guard.cache;
    guard.by_hash16.retain(|_, key| cache.peek(key).is_some());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    PngOrWebp,
    Jpeg,
    Svg,
}

fn classify_source(raw_bytes: &[u8], mime: Option<&str>) -> Result<SourceKind, HubAssetError> {
    if let Some(raw_mime) = mime {
        let normalized = raw_mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !normalized.is_empty() {
            return match normalized.as_str() {
                "image/png" | "image/webp" => Ok(SourceKind::PngOrWebp),
                "image/jpeg" | "image/jpg" => Ok(SourceKind::Jpeg),
                "image/svg+xml" => Ok(SourceKind::Svg),
                _ => Err(HubAssetError::UnsupportedMime(normalized)),
            };
        }
    }

    // Sniff magic bytes when MIME is omitted.
    if raw_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok(SourceKind::Jpeg);
    }
    if raw_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        || (raw_bytes.len() >= 12 && &raw_bytes[0..4] == b"RIFF" && &raw_bytes[8..12] == b"WEBP")
    {
        return Ok(SourceKind::PngOrWebp);
    }

    // UTF-8-safe SVG sniff (handles BOM, leading comments, `<?xml`, `<!DOCTYPE svg`, and
    // multibyte characters straddling the prefix boundary).
    let prefix_len = raw_bytes.len().min(1024);
    let head = String::from_utf8_lossy(&raw_bytes[..prefix_len]);
    let trimmed = head
        .trim_start_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
        .to_ascii_lowercase();
    if trimmed.starts_with("<svg")
        || trimmed.starts_with("<!doctype svg")
        || ((trimmed.starts_with("<?xml") || trimmed.starts_with("<!--"))
            && (trimmed.contains("<svg") || trimmed.contains("<!doctype svg")))
    {
        return Ok(SourceKind::Svg);
    }

    Ok(SourceKind::PngOrWebp)
}

/// Parse an optional LVGL format name (`"rgb565"` or `"rgb565a8"`).
pub fn parse_asset_format(raw: &str) -> Result<AssetFormat, HubAssetError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rgb565" => Ok(AssetFormat::Rgb565),
        "rgb565a8" => Ok(AssetFormat::Rgb565a8),
        other => Err(HubAssetError::InvalidFormat(other.to_owned())),
    }
}

/// Parse an optional device asset storage target (`"flash"` or `"psram"`).
pub fn parse_asset_target(raw: &str) -> Result<AssetTarget, HubAssetError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "flash" => Ok(AssetTarget::Flash),
        "psram" => Ok(AssetTarget::Psram),
        other => Err(HubAssetError::InvalidTarget(other.to_owned())),
    }
}

/// Parse a 32-character hex string into a 16-byte `hash16` asset key.
pub fn parse_hash16_hex(raw: &str) -> Result<[u8; 16], HubAssetError> {
    let trimmed = raw.trim();
    if trimmed.len() != 32 {
        return Err(HubAssetError::InvalidHash16(trimmed.to_owned()));
    }
    let decoded =
        hex::decode(trimmed).map_err(|_| HubAssetError::InvalidHash16(trimmed.to_owned()))?;
    decoded
        .try_into()
        .map_err(|_| HubAssetError::InvalidHash16(trimmed.to_owned()))
}

const fn format_name(fmt: AssetFormat) -> &'static str {
    match fmt {
        AssetFormat::Rgb565 => "rgb565",
        AssetFormat::Rgb565a8 => "rgb565a8",
        AssetFormat::Rgb565Lz4 => "rgb565_lz4",
        AssetFormat::Rgb565a8Lz4 => "rgb565a8_lz4",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingest_svg_and_lookup_by_hash16() {
        let store = HubAssetStore::default();
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
            <rect width="32" height="32" rx="6" fill="#2563EB"/>
        </svg>"##;

        let meta = store
            .ingest(
                svg,
                &IngestAssetOptions {
                    max_width: 48,
                    max_height: 48,
                    mime: Some("image/svg+xml".to_owned()),
                    ..IngestAssetOptions::default()
                },
            )
            .expect("ingest svg");

        assert_eq!(meta.width, 48);
        assert_eq!(meta.height, 48);
        assert_eq!(meta.format, "rgb565a8");
        assert_eq!(meta.hash16_hex.len(), 32);
        // 12-byte LVGL header + 48*48*2 RGB565 + 48*48*1 A8 = 6924 bytes
        assert_eq!(meta.byte_len, 12 + 48 * 48 * 3);

        let hash16 = parse_hash16_hex(&meta.hash16_hex).expect("valid hash16");
        let cached = store.get_by_hash16(&hash16).expect("cached asset");
        assert_eq!(cached.data.len(), meta.byte_len);

        // Second ingest hits LRU cache cleanly
        let meta2 = store
            .ingest(
                svg,
                &IngestAssetOptions {
                    max_width: 48,
                    max_height: 48,
                    mime: Some("image/svg+xml".to_owned()),
                    ..IngestAssetOptions::default()
                },
            )
            .expect("cached ingest");
        assert_eq!(meta2, meta);
        assert_eq!(store.list_metadata().len(), 1);
    }

    #[test]
    fn rejects_oversized_empty_bad_mime_and_bad_hash16() {
        let store = HubAssetStore::default();
        assert!(matches!(
            store.ingest(&[], &IngestAssetOptions::default()),
            Err(HubAssetError::EmptyUpload)
        ));
        let oversized = vec![0u8; MAX_HUB_ASSET_UPLOAD_BYTES + 1];
        assert!(matches!(
            store.ingest(&oversized, &IngestAssetOptions::default()),
            Err(HubAssetError::UploadTooLarge { .. })
        ));
        assert!(matches!(
            store.ingest(
                b"hello",
                &IngestAssetOptions {
                    mime: Some("application/octet-stream".to_owned()),
                    ..IngestAssetOptions::default()
                }
            ),
            Err(HubAssetError::UnsupportedMime(_))
        ));
        assert!(parse_hash16_hex("deadbeef").is_err());
        assert!(parse_hash16_hex(&"zz".repeat(16)).is_err());
    }

    #[test]
    fn svg_sniff_handles_comments_doctype_and_rejects_oversized_cache_budget() {
        let tiny_store = HubAssetStore::new(AssetCache::new(4, 64));
        let commented_svg = format!(
            "<!-- {} --><!DOCTYPE svg><svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\"><rect width=\"16\" height=\"16\" fill=\"#22C55E\"/></svg>",
            "🔥".repeat(140) // multibyte UTF-8 straddling byte 512!
        );
        // Oversized for 64-byte cache -> MUST return CacheCapacityExceeded (no unbounded fallback)
        assert!(matches!(
            tiny_store.ingest(
                commented_svg.as_bytes(),
                &IngestAssetOptions {
                    max_width: 16,
                    max_height: 16,
                    mime: None,
                    ..IngestAssetOptions::default()
                }
            ),
            Err(HubAssetError::CacheCapacityExceeded { .. })
        ));
        assert!(tiny_store.is_empty());

        // Default-sized store sniffs and transcodes the commented/DOCTYPE/UTF-8 SVG cleanly!
        let store = HubAssetStore::default();
        let meta = store
            .ingest(
                commented_svg.as_bytes(),
                &IngestAssetOptions {
                    max_width: 16,
                    max_height: 16,
                    mime: None,
                    ..IngestAssetOptions::default()
                },
            )
            .expect("utf8 commented svg with doctype");
        assert_eq!(meta.width, 16);
        assert_eq!(meta.format, "rgb565a8");

        // Single asset exceeding firmware 512 KiB single-asset budget (e.g. 500x500 RGB565A8 = 750 KiB)
        // must be rejected cleanly with EncodedAssetTooLarge!
        assert!(matches!(
            store.ingest(
                commented_svg.as_bytes(),
                &IngestAssetOptions {
                    max_width: 500,
                    max_height: 500,
                    mime: Some("image/svg+xml".to_owned()),
                    ..IngestAssetOptions::default()
                }
            ),
            Err(HubAssetError::EncodedAssetTooLarge { .. })
        ));
    }
}
