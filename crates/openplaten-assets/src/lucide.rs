//! Offline Lucide icon catalog, search index, SVG renderer, and LVGL `RGB565A8` transcoder.
//!
//! Embeds the gzipped offline Lucide icon pack (`data/lucide-pack.json.gz`), lazily decompressing
//! and parsing it once into a process-global [`OnceLock`].

use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::OnceLock;

use flate2::read::GzDecoder;
use openplaten_protocol::{AssetFormat, AssetTarget};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::AssetError;
use crate::transcode::{EncodedAsset, TranscodeOptions, transcode_svg};

/// Maximum valid Lucide icon name length in ASCII bytes.
pub const MAX_ICON_NAME_LEN: usize = 64;

/// Minimum transcoded icon canvas size in pixels.
pub const MIN_ICON_SIZE_PX: u16 = 16;

/// Maximum transcoded icon canvas size in pixels.
pub const MAX_ICON_SIZE_PX: u16 = 96;

/// Default transcoded icon canvas size in pixels.
pub const DEFAULT_ICON_SIZE_PX: u16 = 36;

/// Minimum SVG stroke width multiplied by 10 (`1.0`).
pub const MIN_STROKE_WIDTH_X10: u8 = 10;

/// Maximum SVG stroke width multiplied by 10 (`3.0`).
pub const MAX_STROKE_WIDTH_X10: u8 = 30;

/// Default SVG stroke width multiplied by 10 (`2.0`).
pub const DEFAULT_STROKE_WIDTH_X10: u8 = 20;

/// Maximum number of results returned by [`search_icons`].
pub const MAX_ICON_SEARCH_LIMIT: usize = 2500;

/// 24-bit RGB bitmask (`0x00RRGGBB`).
const RGB_MASK: u32 = 0x00FF_FFFF;

static LUCIDE_PACK_GZ: &[u8] = include_bytes!("../data/lucide-pack.json.gz");

/// Canonical Lucide icon reference stored on widgets, composite nodes, and patches.
///
/// Deserializes from either:
/// - string shorthand (`"play"` or `"lucide:play"`), or
/// - structured object (`{ "name": "play", "color_rgb": 3718648, "size_px": 28, "stroke_width_x10": 20 }`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct IconSpec {
    /// Normalized Lucide icon name (optional `"lucide:"` prefix stripped).
    pub name: String,
    /// Optional 24-bit RGB stroke color (`0x00RRGGBB`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_rgb: Option<u32>,
    /// Optional square target canvas size in pixels (`16..=96`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_px: Option<u16>,
    /// Optional SVG stroke width multiplied by 10 (`10..=30`, default `20` = `2.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_width_x10: Option<u8>,
}

impl IconSpec {
    /// Create a minimal [`IconSpec`] using default color, size, and stroke width.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        let raw = name.into();
        let trimmed = raw.trim();
        let normalized = trimmed.strip_prefix("lucide:").unwrap_or(trimmed);
        Self {
            name: normalized.to_owned(),
            color_rgb: None,
            size_px: None,
            stroke_width_x10: None,
        }
    }

    /// Create an [`IconSpec`] with explicit 24-bit RGB color and pixel size.
    #[must_use]
    pub fn with_style(name: impl Into<String>, color_rgb: u32, size_px: u16) -> Self {
        let mut spec = Self::new(name);
        spec.color_rgb = Some(color_rgb & RGB_MASK);
        spec.size_px = Some(size_px);
        spec
    }
}

fn strip_lucide_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("lucide:")
        .unwrap_or(trimmed)
        .to_owned()
}

impl<'de> Deserialize<'de> for IconSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct IconSpecVisitor;

        impl<'de> Visitor<'de> for IconSpecVisitor {
            type Value = IconSpec;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a Lucide icon name string or an icon spec object")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(IconSpec {
                    name: strip_lucide_prefix(value),
                    color_rgb: None,
                    size_px: None,
                    stroke_width_x10: None,
                })
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                self.visit_str(&value)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut name: Option<String> = None;
                let mut color_rgb: Option<u32> = None;
                let mut size_px: Option<u16> = None;
                let mut stroke_width_x10: Option<u8> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            let raw: String = map.next_value()?;
                            name = Some(strip_lucide_prefix(&raw));
                        }
                        "color_rgb" => {
                            if color_rgb.is_some() {
                                return Err(de::Error::duplicate_field("color_rgb"));
                            }
                            color_rgb = map.next_value()?;
                        }
                        "size_px" => {
                            if size_px.is_some() {
                                return Err(de::Error::duplicate_field("size_px"));
                            }
                            size_px = map.next_value()?;
                        }
                        "stroke_width_x10" => {
                            if stroke_width_x10.is_some() {
                                return Err(de::Error::duplicate_field("stroke_width_x10"));
                            }
                            stroke_width_x10 = map.next_value()?;
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                let name = name.ok_or_else(|| de::Error::missing_field("name"))?;
                Ok(IconSpec {
                    name,
                    color_rgb,
                    size_px,
                    stroke_width_x10,
                })
            }
        }

        deserializer.deserialize_any(IconSpecVisitor)
    }
}

/// Single icon search hit returned by [`search_icons`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconSearchItem {
    /// Canonical Lucide icon name (e.g. `"play"`).
    pub name: String,
    /// Searchable tags associated with this icon.
    pub tags: Vec<String>,
    /// Category names associated with this icon.
    pub categories: Vec<String>,
}

/// Paginated search response returned by [`search_icons`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconSearchResult {
    /// Embedded Lucide pack version (e.g. `"1.96.0"`).
    pub version: String,
    /// Total matching icons before `offset` / `limit` pagination.
    pub total: usize,
    /// All available catalog categories.
    pub categories: Vec<String>,
    /// Paginated, relevance-ranked icon items.
    pub items: Vec<IconSearchItem>,
}

#[derive(Debug, Deserialize)]
struct RawPack {
    version: String,
    categories: Vec<String>,
    icons: BTreeMap<String, RawIconEntry>,
}

#[derive(Debug, Deserialize)]
struct RawIconEntry {
    #[serde(default)]
    t: Vec<String>,
    #[serde(default)]
    c: Vec<usize>,
    b: String,
}

#[derive(Debug)]
struct LucideIconEntry {
    tags: Vec<String>,
    tags_lower: Vec<String>,
    category_indices: Vec<usize>,
    body: String,
}

#[derive(Debug)]
struct LucideCatalog {
    version: String,
    categories: Vec<String>,
    icons: BTreeMap<String, LucideIconEntry>,
}

static CATALOG: OnceLock<LucideCatalog> = OnceLock::new();

fn load_embedded_catalog() -> LucideCatalog {
    let mut decoder = GzDecoder::new(LUCIDE_PACK_GZ);
    let mut json_buf = String::new();
    if let Err(err) = decoder.read_to_string(&mut json_buf) {
        tracing::error!(error = %err, "failed to decompress embedded lucide-pack.json.gz");
        return LucideCatalog {
            version: String::new(),
            categories: Vec::new(),
            icons: BTreeMap::new(),
        };
    }

    let raw: RawPack = match serde_json::from_str(&json_buf) {
        Ok(pack) => pack,
        Err(err) => {
            tracing::error!(error = %err, "failed to parse embedded lucide-pack.json.gz");
            return LucideCatalog {
                version: String::new(),
                categories: Vec::new(),
                icons: BTreeMap::new(),
            };
        }
    };

    let icons = raw
        .icons
        .into_iter()
        .map(|(name, entry)| {
            let tags_lower = entry.t.iter().map(|t| t.to_ascii_lowercase()).collect();
            (
                name,
                LucideIconEntry {
                    tags: entry.t,
                    tags_lower,
                    category_indices: entry.c,
                    body: entry.b,
                },
            )
        })
        .collect();

    LucideCatalog {
        version: raw.version,
        categories: raw.categories,
        icons,
    }
}

fn catalog() -> &'static LucideCatalog {
    CATALOG.get_or_init(load_embedded_catalog)
}

/// Normalize and validate a raw Lucide icon name.
///
/// Trims surrounding whitespace, strips an optional `"lucide:"` prefix, and verifies that the
/// resulting name is `1..=64` bytes of lowercase ASCII letters, digits, or `-`.
#[must_use]
pub fn normalize_icon_name(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let name = trimmed.strip_prefix("lucide:").unwrap_or(trimmed);
    if name.is_empty() || name.len() > MAX_ICON_NAME_LEN {
        return None;
    }
    if name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        Some(name)
    } else {
        None
    }
}

/// Return `true` if `name` (with optional `"lucide:"` prefix) exists in the embedded Lucide pack.
#[must_use]
pub fn lucide_exists(name: &str) -> bool {
    let Some(norm) = normalize_icon_name(name) else {
        return false;
    };
    catalog().icons.contains_key(norm)
}

/// Return the embedded Lucide pack version string (e.g. `"1.96.0"`).
#[must_use]
pub fn lucide_version() -> &'static str {
    &catalog().version
}

/// Return the ordered list of Lucide icon categories in the embedded pack.
#[must_use]
pub fn lucide_categories() -> &'static [String] {
    &catalog().categories
}

/// Search the embedded Lucide catalog with optional query, optional category filter, and pagination.
///
/// Relevance ranking for non-empty queries (case-insensitive):
/// 1. Exact icon name match
/// 2. Icon name prefix match
/// 3. Icon name substring match
/// 4. Exact tag match
/// 5. Tag substring match
///
/// Ties are broken deterministically by icon name ascending. `limit` is clamped to `1..=2500`.
#[must_use]
pub fn search_icons(
    query: Option<&str>,
    category: Option<&str>,
    limit: usize,
    offset: usize,
) -> IconSearchResult {
    let cat = catalog();
    let clamped_limit = limit.clamp(1, MAX_ICON_SEARCH_LIMIT);

    let category_filter_idx = category
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|wanted| {
            cat.categories
                .iter()
                .position(|c| c.eq_ignore_ascii_case(wanted))
        });

    if matches!(category_filter_idx, Some(None)) {
        return IconSearchResult {
            version: cat.version.clone(),
            total: 0,
            categories: cat.categories.clone(),
            items: Vec::new(),
        };
    }
    let required_cat_idx = category_filter_idx.flatten();

    let norm_query = query.map(str::trim).filter(|s| !s.is_empty()).map(|q| {
        let lower = q.to_ascii_lowercase();
        lower
            .strip_prefix("lucide:")
            .map_or(lower.clone(), str::to_owned)
    });

    let mut ranked: Vec<(u8, &str, &LucideIconEntry)> = Vec::new();
    for (name, entry) in &cat.icons {
        if let Some(cat_idx) = required_cat_idx
            && !entry.category_indices.contains(&cat_idx)
        {
            continue;
        }

        let rank = if let Some(ref q) = norm_query {
            if name == q {
                0
            } else if name.starts_with(q.as_str()) {
                1
            } else if name.contains(q.as_str()) {
                2
            } else if entry.tags_lower.iter().any(|t| t == q) {
                3
            } else if entry.tags_lower.iter().any(|t| t.contains(q.as_str())) {
                4
            } else {
                continue;
            }
        } else {
            0
        };

        ranked.push((rank, name.as_str(), entry));
    }

    if norm_query.is_some() {
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    }

    let total = ranked.len();
    let items = ranked
        .into_iter()
        .skip(offset)
        .take(clamped_limit)
        .map(|(_, name, entry)| {
            let categories = entry
                .category_indices
                .iter()
                .filter_map(|&idx| cat.categories.get(idx).cloned())
                .collect();
            IconSearchItem {
                name: name.to_owned(),
                tags: entry.tags.clone(),
                categories,
            }
        })
        .collect();

    IconSearchResult {
        version: cat.version.clone(),
        total,
        categories: cat.categories.clone(),
        items,
    }
}

fn format_stroke_width(clamped_x10: u8) -> String {
    let whole = clamped_x10 / 10;
    let frac = clamped_x10 % 10;
    if frac == 0 {
        format!("{whole}")
    } else {
        format!("{whole}.{frac}")
    }
}

/// Render a standalone SVG document for Lucide icon `name`.
///
/// - Clamps `stroke_width_x10` to `10..=30` (default `20` -> `"2"`).
/// - When `color_rgb` is `Some(rgb)`, emits BOTH `color="#{rgb:06x}"` AND `stroke="#{rgb:06x}"`
///   on the root `<svg>` element so `usvg 0.45.1` resolves strokes and `currentColor` cleanly.
/// - When `color_rgb` is `None`, emits `color="currentColor" stroke="currentColor"`.
pub fn render_lucide_svg(
    name: &str,
    color_rgb: Option<u32>,
    stroke_width_x10: Option<u8>,
) -> Result<String, AssetError> {
    let Some(norm) = normalize_icon_name(name) else {
        return Err(AssetError::UnknownIcon(name.to_owned()));
    };
    let Some(entry) = catalog().icons.get(norm) else {
        return Err(AssetError::UnknownIcon(norm.to_owned()));
    };

    let sw_clamped = stroke_width_x10
        .unwrap_or(DEFAULT_STROKE_WIDTH_X10)
        .clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10);
    let sw_str = format_stroke_width(sw_clamped);
    let color_str = match color_rgb {
        Some(rgb) => format!("#{:06x}", rgb & RGB_MASK),
        None => "currentColor".to_owned(),
    };

    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"none\" color=\"{color_str}\" stroke=\"{color_str}\" stroke-width=\"{sw_str}\" stroke-linecap=\"round\" stroke-linejoin=\"round\">{}</svg>",
        entry.body
    ))
}

/// Render and transcode a Lucide icon directly into an LVGL v9.3 planar `RGB565A8` [`EncodedAsset`].
///
/// Clamps `size_px` to `16..=96`, clamps `stroke_width_x10` to `10..=30`, and masks `color_rgb`
/// to `0x00FF_FFFF`.
pub fn transcode_lucide_icon(
    name: &str,
    color_rgb: u32,
    size_px: u16,
    stroke_width_x10: u8,
) -> Result<EncodedAsset, AssetError> {
    let masked_rgb = color_rgb & RGB_MASK;
    let clamped_size = size_px.clamp(MIN_ICON_SIZE_PX, MAX_ICON_SIZE_PX);
    let clamped_sw = stroke_width_x10.clamp(MIN_STROKE_WIDTH_X10, MAX_STROKE_WIDTH_X10);

    let svg = render_lucide_svg(name, Some(masked_rgb), Some(clamped_sw))?;
    let opts = TranscodeOptions::new(
        clamped_size,
        clamped_size,
        AssetFormat::Rgb565a8,
        AssetTarget::Flash,
    );
    transcode_svg(svg.as_bytes(), opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lvgl::{LVGL_IMAGE_HEADER_SIZE, parse_lvgl_header};

    #[test]
    fn embedded_pack_loads_expected_version_categories_and_icons() {
        assert_eq!(lucide_version(), "1.96.0");
        assert_eq!(
            lucide_categories(),
            &[
                "media",
                "audio",
                "system",
                "arrows",
                "communication",
                "layout",
                "files",
                "alerts",
                "devices",
            ]
        );
        let all = search_icons(None, None, MAX_ICON_SEARCH_LIMIT, 0);
        assert_eq!(all.total, 2212);
        assert_eq!(all.items.len(), 2212);
        assert!(lucide_exists("play"));
        assert!(lucide_exists("lucide:play"));
        assert!(lucide_exists("  lucide:volume-2  "));
        assert!(!lucide_exists("does-not-exist-xyz"));
        assert!(!lucide_exists(""));
        assert!(!lucide_exists("../etc/passwd"));
    }

    #[test]
    fn normalize_icon_name_handles_prefix_whitespace_and_invalid_chars() {
        assert_eq!(normalize_icon_name("play"), Some("play"));
        assert_eq!(normalize_icon_name("lucide:play"), Some("play"));
        assert_eq!(normalize_icon_name("  lucide:volume-2  "), Some("volume-2"));
        assert_eq!(normalize_icon_name(""), None);
        assert_eq!(normalize_icon_name("lucide:"), None);
        assert_eq!(normalize_icon_name("Play"), None);
        assert_eq!(normalize_icon_name("play_pause"), None);
        assert_eq!(normalize_icon_name("play.svg"), None);
        assert_eq!(normalize_icon_name(&"a".repeat(65)), None);
        assert_eq!(normalize_icon_name(&"a".repeat(64)).map(str::len), Some(64));
    }

    #[test]
    fn icon_spec_deserializes_string_shorthand_and_full_object_preserving_raw_rgb() {
        let short: IconSpec = serde_json::from_str("\"play\"").expect("short");
        assert_eq!(
            short,
            IconSpec {
                name: "play".to_owned(),
                color_rgb: None,
                size_px: None,
                stroke_width_x10: None,
            }
        );

        let prefixed: IconSpec = serde_json::from_str("\"lucide:volume-2\"").expect("prefixed");
        assert_eq!(prefixed.name, "volume-2");

        let obj: IconSpec = serde_json::from_str(
            r#"{"name":"lucide:play","color_rgb":3718648,"size_px":28,"stroke_width_x10":20}"#,
        )
        .expect("object");
        assert_eq!(obj.name, "play");
        assert_eq!(obj.color_rgb, Some(0x0038_BDF8));
        assert_eq!(obj.size_px, Some(28));
        assert_eq!(obj.stroke_width_x10, Some(20));

        // Out-of-range color_rgb is preserved by Deserialize so callers can reject > 0x00FFFFFF
        let out_of_range: IconSpec =
            serde_json::from_str(r#"{"name":"play","color_rgb":4281908728}"#)
                .expect("raw u32 deserializes");
        assert_eq!(out_of_range.color_rgb, Some(0xFF38_BDF8));

        // Roundtrip serialize -> deserialize
        let serialized = serde_json::to_string(&obj).expect("serialize");
        let roundtrip: IconSpec = serde_json::from_str(&serialized).expect("roundtrip");
        assert_eq!(roundtrip, obj);
    }

    #[test]
    fn search_icons_ranks_exact_prefix_substring_and_tags_deterministically() {
        let res = search_icons(Some("play"), None, 50, 0);
        assert!(res.total > 5);
        assert_eq!(res.items[0].name, "play");

        // All prefix matches appear before non-prefix name matches
        let first_non_prefix = res
            .items
            .iter()
            .position(|it| !it.name.starts_with("play"))
            .unwrap_or(res.items.len());
        for it in &res.items[..first_non_prefix] {
            assert!(it.name.starts_with("play"));
        }

        // Category filter + pagination + limit clamp
        let audio = search_icons(None, Some("audio"), 10, 0);
        assert!(audio.total > 10);
        assert_eq!(audio.items.len(), 10);
        assert!(
            audio
                .items
                .iter()
                .all(|it| it.categories.iter().any(|c| c == "audio"))
        );

        let page2 = search_icons(None, Some("audio"), 10, 10);
        assert_eq!(page2.total, audio.total);
        assert_ne!(page2.items[0].name, audio.items[0].name);

        // Limit 0 clamps to 1
        let clamped_min = search_icons(None, None, 0, 0);
        assert_eq!(clamped_min.items.len(), 1);

        // Unknown category returns empty cleanly
        let unknown_cat = search_icons(None, Some("nonexistent-category"), 10, 0);
        assert_eq!(unknown_cat.total, 0);
        assert_eq!(unknown_cat.items.len(), 0);
    }

    #[test]
    fn render_lucide_svg_formats_stroke_and_sets_color_and_stroke_attributes() {
        let colored = render_lucide_svg("lucide:play", Some(0xFF38_BDF8), Some(18)).expect("svg");
        assert!(colored.contains("color=\"#38bdf8\""));
        assert!(colored.contains("stroke=\"#38bdf8\""));
        assert!(colored.contains("stroke-width=\"1.8\""));
        assert!(colored.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(colored.ends_with("</svg>"));

        let default_svg = render_lucide_svg("play", None, None).expect("default svg");
        assert!(default_svg.contains("color=\"currentColor\""));
        assert!(default_svg.contains("stroke=\"currentColor\""));
        assert!(default_svg.contains("stroke-width=\"2\""));

        // Clamped stroke width extremes
        let thin = render_lucide_svg("play", None, Some(1)).expect("thin");
        assert!(thin.contains("stroke-width=\"1\""));
        let thick = render_lucide_svg("play", None, Some(99)).expect("thick");
        assert!(thick.contains("stroke-width=\"3\""));

        assert!(matches!(
            render_lucide_svg("not-a-real-icon", None, None),
            Err(AssetError::UnknownIcon(_))
        ));
    }

    #[test]
    fn transcode_lucide_icon_play_sky_blue_renders_rgb565a8_with_true_stroke_color() {
        let asset = transcode_lucide_icon("play", 0x0038_BDF8, 32, 20).expect("transcode play");
        assert_eq!(asset.format, AssetFormat::Rgb565a8);
        assert_eq!(asset.width, 32);
        assert_eq!(asset.height, 32);

        let header = parse_lvgl_header(&asset.data).expect("valid LVGL header");
        assert_eq!(header.w, 32);
        assert_eq!(header.h, 32);
        assert_eq!(
            header.expected_total_bytes().expect("size"),
            asset.data.len()
        );

        let pixel_count = 32usize * 32usize;
        let rgb_plane =
            &asset.data[LVGL_IMAGE_HEADER_SIZE..LVGL_IMAGE_HEADER_SIZE + pixel_count * 2];
        let alpha_plane = &asset.data[LVGL_IMAGE_HEADER_SIZE + pixel_count * 2..];
        assert_eq!(alpha_plane.len(), pixel_count);

        // Target color #38BDF8 -> R=0x38 (56), G=0xBD (189), B=0xF8 (248).
        let mut opaque_colored_pixels = 0usize;
        let mut transparent_pixels = 0usize;

        for idx in 0..pixel_count {
            let alpha = alpha_plane[idx];
            if alpha == 0 {
                transparent_pixels += 1;
                continue;
            }
            if alpha >= 200 {
                let px565 = u16::from_le_bytes([rgb_plane[idx * 2], rgb_plane[idx * 2 + 1]]);
                let r = (((px565 >> 11) & 0x1F) * 255 / 31) as i32;
                let g = (((px565 >> 5) & 0x3F) * 255 / 63) as i32;
                let b = ((px565 & 0x1F) * 255 / 31) as i32;
                assert!(
                    (r - 0x38).abs() <= 12 && (g - 0xBD).abs() <= 12 && (b - 0xF8).abs() <= 12,
                    "decoded pixel #{idx} (alpha={alpha}) RGB=({r},{g},{b}) did not match #38BDF8 (0x38,0xBD,0xF8)"
                );
                opaque_colored_pixels += 1;
            }
        }

        assert!(
            opaque_colored_pixels >= 20,
            "expected visible opaque #38BDF8 stroke pixels, got {opaque_colored_pixels}"
        );
        assert!(
            transparent_pixels >= 500,
            "expected transparent icon background pixels, got {transparent_pixels}"
        );
    }

    #[test]
    fn transcode_lucide_icon_clamps_dimensions_and_rejects_unknown() {
        let small = transcode_lucide_icon("play", 0x00FF_FFFF, 4, 20).expect("clamp min");
        assert_eq!(small.width, MIN_ICON_SIZE_PX);
        assert_eq!(small.height, MIN_ICON_SIZE_PX);

        let large = transcode_lucide_icon("play", 0x00FF_FFFF, 400, 20).expect("clamp max");
        assert_eq!(large.width, MAX_ICON_SIZE_PX);
        assert_eq!(large.height, MAX_ICON_SIZE_PX);

        assert!(matches!(
            transcode_lucide_icon("totally-missing-icon", 0x00FF_FFFF, 32, 20),
            Err(AssetError::UnknownIcon(_))
        ));
    }
}
