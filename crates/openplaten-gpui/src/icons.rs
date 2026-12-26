//! Native GPU-rendered Lucide SVG icon asset source, background fetcher, and searchable
//! icon picker state/filtering for `openplaten`.
//!
//! Architecture:
//! - [`HubIconAssetSource`] implements [`gpui::AssetSource`] backed by an in-memory
//!   `Arc<RwLock<HashMap<String, Vec<u8>>>>` cache keyed by `"lucide/{name}.svg"`.
//! - `AssetSource::load` NEVER performs blocking network I/O on the UI thread: it immediately
//!   returns `Ok(Some(Cow::Owned(bytes)))` on cache hit or `Ok(None)` on cache miss.
//! - Callers invoke background batches on `cx.background_executor()`, insert valid SVG bytes
//!   into the cache, and call `cx.notify()` so GPUI rasterizes the SVG into its GPU sprite atlas.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use gpui::prelude::*;
use gpui::{
    AnyElement, AssetSource, Context, ScrollHandle, SharedString, Svg, div, px, rgb, rgba, svg,
};
use gpui_component::{IconName, IconNamed as _};
use gpui_kit_assets::Assets as KitAssets;

use crate::hub_client::{
    HubClient, HubClientError, IconCatalogItem, IconSpec, MAX_RGB_COLOR, MetaWidgetTemplate,
    SceneDocument, normalize_icon_name,
};

/// Minimum configurable Lucide icon size in logical pixels.
pub const ICON_MIN_SIZE_PX: u16 = 16;

/// Maximum configurable Lucide icon size in logical pixels.
pub const ICON_MAX_SIZE_PX: u16 = 96;

/// Default Lucide icon size in logical pixels when `IconSpec::size_px` is `None`.
pub const ICON_DEFAULT_SIZE_PX: u16 = 24;

/// Default stroke width (`2.0` encoded as `x10 = 20`).
pub const ICON_DEFAULT_STROKE_X10: u8 = 20;

/// Supported stroke width presets (`1.5`, `2.0`, `2.5`).
pub const ICON_STROKE_PRESETS: [(&str, u8); 3] = [("1.5", 15), ("2.0", 20), ("2.5", 25)];

/// Category filter chips displayed in the Searchable Lucide Icon Picker.
pub const ICON_PICKER_CATEGORIES: [&str; 10] = [
    "All",
    "media",
    "audio",
    "system",
    "arrows",
    "communication",
    "layout",
    "files",
    "alerts",
    "devices",
];

/// Curated dark-studio tint swatches for Lucide icon coloring.
pub const ICON_TINT_SWATCHES: [(&str, u32); 8] = [
    ("Snow", 0x00F8_FAFC),
    ("Muted", 0x0094_A3B8),
    ("Sky", 0x0038_BDF8),
    ("Cobalt", 0x003B_82F6),
    ("Green", 0x0022_C55E),
    ("Amber", 0x00F5_9E0B),
    ("Red", 0x00EF_4444),
    ("Purple", 0x00A8_55F7),
];

/// Default page size of visible tiles in the Icon Picker grid.
pub const ICON_PICKER_PAGE_STEP: usize = 72;

/// Maximum SVGs fetched in a single background batch so the Hub stays responsive.
pub const ICON_FETCH_BATCH_SIZE: usize = 36;

/// Upper bound on cached Lucide SVGs retained in memory.
const MAX_CACHED_SVGS: usize = 3000;

/// Upper bound on recorded failed/missing icon names retained in memory.
const MAX_FAILED_ICONS: usize = 2048;

/// Which icon slot is currently targeted by the Inspector's Icon Picker & State editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconSlot {
    Default,
    Active,
}

/// Non-blocking [`gpui::AssetSource`] serving Lucide SVGs cached from `openplaten-hub`.
#[derive(Clone)]
pub struct HubIconAssetSource {
    cache: Arc<RwLock<HashMap<String, Vec<u8>>>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    failed: Arc<Mutex<HashSet<String>>>,
    client: HubClient,
}

impl HubIconAssetSource {
    /// Create a new [`HubIconAssetSource`] bound to the given loopback [`HubClient`].
    #[must_use]
    pub fn new(client: HubClient) -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            failed: Arc::new(Mutex::new(HashSet::new())),
            client,
        }
    }

    /// Canonical cache key (`"lucide/{name}.svg"`).
    #[must_use]
    pub fn cache_key(name: &str) -> String {
        let norm = normalize_icon_name(name);
        format!("lucide/{norm}.svg")
    }

    /// GPUI asset path for an [`IconSpec`], encoding non-default stroke width cleanly so GPUI's
    /// sprite atlas caches each stroke width independently.
    #[must_use]
    pub fn asset_path_for_spec(spec: &IconSpec) -> String {
        let norm = normalize_icon_name(&spec.name);
        match spec.stroke_width_x10 {
            Some(sw) if sw > 0 && sw != ICON_DEFAULT_STROKE_X10 => {
                format!("lucide/{norm}@sw{sw}.svg")
            }
            _ => format!("lucide/{norm}.svg"),
        }
    }

    /// Returns `true` if the raw SVG bytes for `name` are currently cached in memory.
    #[must_use]
    pub fn is_cached(&self, name: &str) -> bool {
        let key = Self::cache_key(name);
        self.cache
            .read()
            .is_ok_and(|guard| guard.contains_key(&key))
    }

    /// Insert raw SVG bytes for `name` directly into the in-memory cache (bounded to `MAX_CACHED_SVGS`).
    pub fn insert_svg(&self, name: &str, bytes: Vec<u8>) {
        let key = Self::cache_key(name);
        if let Ok(mut guard) = self.cache.write()
            && (guard.contains_key(&key) || guard.len() < MAX_CACHED_SVGS)
        {
            guard.insert(key, bytes);
        }
    }

    /// Clear permanent failure markers (e.g. after manual Refresh or Hub reconnect).
    pub fn clear_failed(&self) {
        if let Ok(mut guard) = self.failed.lock() {
            guard.clear();
        }
    }

    /// Select up to `max_batch` uncached icon names that are not already in-flight or failed,
    /// marking them as in-flight atomically so duplicate background fetches are prevented.
    #[must_use]
    pub fn take_missing_for_fetch(&self, names: &[String], max_batch: usize) -> Vec<String> {
        if names.is_empty() || max_batch == 0 {
            return Vec::new();
        }
        let mut chosen = Vec::new();
        let Ok(cache) = self.cache.read() else {
            return chosen;
        };
        let Ok(failed) = self.failed.lock() else {
            return chosen;
        };
        let Ok(mut in_flight) = self.in_flight.lock() else {
            return chosen;
        };

        for raw in names {
            if chosen.len() >= max_batch {
                break;
            }
            let norm = normalize_icon_name(raw);
            if norm.is_empty() {
                continue;
            }
            let key = format!("lucide/{norm}.svg");
            if cache.contains_key(&key) || failed.contains(&norm) || in_flight.contains(&norm) {
                continue;
            }
            in_flight.insert(norm.clone());
            chosen.push(norm);
        }
        chosen
    }

    /// Fetch a batch of Lucide SVGs synchronously on a background executor thread, storing valid
    /// `<svg...>` payloads in the cache and clearing in-flight flags. Aborts the remaining batch
    /// immediately on transport or auth errors while clearing all remaining names from `in_flight`.
    /// Returns the number of newly cached icons.
    #[must_use]
    pub fn fetch_batch_blocking(&self, names: &[String]) -> usize {
        let mut newly_cached = 0usize;
        for (idx, name) in names.iter().enumerate() {
            let result = self.client.fetch_icon_svg(name);
            match result {
                Ok(bytes) if looks_like_svg(&bytes) => {
                    self.insert_svg(name, bytes);
                    newly_cached += 1;
                }
                Ok(_)
                | Err(
                    HubClientError::InvalidIconName(_)
                    | HubClientError::ApiError { status: 404, .. },
                ) => {
                    if let Ok(mut guard) = self.failed.lock()
                        && guard.len() < MAX_FAILED_ICONS
                    {
                        guard.insert(name.clone());
                    }
                }
                Err(HubClientError::Transport(_) | HubClientError::AuthError { .. }) => {
                    // Abort remaining batch immediately so offline/unauth states never storm the Hub,
                    // and clear ALL remaining unattempted names from `in_flight` so nothing leaks.
                    if let Ok(mut guard) = self.in_flight.lock() {
                        for rem in &names[idx..] {
                            guard.remove(rem);
                        }
                    }
                    break;
                }
                Err(_) => {
                    // Transient non-404 API error: leave out of `failed` so reconnect retries.
                }
            }
            if let Ok(mut guard) = self.in_flight.lock() {
                guard.remove(name);
            }
        }
        newly_cached
    }
}

impl AssetSource for HubIconAssetSource {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let (base_key, stroke_override) = parse_lucide_asset_path(path);
        let bytes = {
            let Ok(guard) = self.cache.read() else {
                return Ok(None);
            };
            guard.get(base_key.as_ref()).cloned()
        };

        let Some(raw) = bytes else {
            return Ok(None);
        };

        if let Some(sw_x10) = stroke_override {
            Ok(Some(Cow::Owned(apply_stroke_width_override(&raw, sw_x10))))
        } else {
            Ok(Some(Cow::Owned(raw)))
        }
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let Ok(guard) = self.cache.read() else {
            return Ok(Vec::new());
        };
        let keys = guard
            .keys()
            .filter(|k| k.starts_with(path))
            .cloned()
            .map(SharedString::from)
            .collect();
        Ok(keys)
    }
}

/// Combined [`gpui::AssetSource`] routing `"lucide/..."` requests to [`HubIconAssetSource`] and
/// all other paths (`"icons/..."`) to `gpui-kit-assets`'s bundled Lucide icon pack.
#[derive(Clone)]
pub struct CombinedAssetSource {
    hub: HubIconAssetSource,
}

impl CombinedAssetSource {
    /// Wrap a [`HubIconAssetSource`] together with `gpui-kit-assets`'s bundled UI icons.
    #[must_use]
    pub const fn new(hub: HubIconAssetSource) -> Self {
        Self { hub }
    }
}

const OPENPLATEN_BRAND_SVG: &[u8] =
    include_bytes!("../../../assets/branding/openplaten-dock-mono.svg");

impl AssetSource for CombinedAssetSource {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if path == "branding/openplaten-dock-mono.svg" {
            return Ok(Some(Cow::Borrowed(OPENPLATEN_BRAND_SVG)));
        }
        if path.starts_with("lucide/") {
            return self.hub.load(path);
        }
        match KitAssets.load(path) {
            Ok(found) => Ok(found),
            Err(_) => self.hub.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut items = KitAssets.list(path).unwrap_or_default();
        if let Ok(mut hub_items) = self.hub.list(path) {
            items.append(&mut hub_items);
        }
        Ok(items)
    }
}

/// Render the official `OpenPlaten` 8B silhouette/strokes mark at `size_px` tinted with `color_rgb`.
#[must_use]
pub fn brand_icon(size_px: f32, color_rgb: u32) -> Svg {
    svg()
        .path("branding/openplaten-dock-mono.svg")
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(rgb(color_rgb & MAX_RGB_COLOR))
}

/// Render a crisp bundled Lucide UI icon (from `gpui-kit-assets`) at `size_px` tinted with `color_rgb`.
#[must_use]
pub fn ui_icon(name: IconName, size_px: f32, color_rgb: u32) -> Svg {
    svg()
        .path(name.path())
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(rgb(color_rgb & MAX_RGB_COLOR))
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let prefix_len = bytes.len().min(256);
    let head = String::from_utf8_lossy(&bytes[..prefix_len]);
    head.contains("<svg")
}

/// Split `"lucide/play@sw15.svg"` into `("lucide/play.svg", Some(15))`, or pass plain paths through.
fn parse_lucide_asset_path(path: &str) -> (Cow<'_, str>, Option<u8>) {
    if let Some(rest) = path.strip_prefix("lucide/")
        && let Some(stem) = rest.strip_suffix(".svg")
        && let Some((name, sw_part)) = stem.split_once("@sw")
        && let Ok(sw) = sw_part.parse::<u8>()
        && sw > 0
    {
        return (Cow::Owned(format!("lucide/{name}.svg")), Some(sw));
    }
    (Cow::Borrowed(path), None)
}

/// Rewrite `stroke-width="..."` inside a Lucide SVG payload to match `stroke_width_x10`
/// (clamped to `10..=30`, i.e., `1.0..=3.0`, matching `openplaten-assets`).
#[must_use]
pub fn apply_stroke_width_override(svg_bytes: &[u8], stroke_width_x10: u8) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(svg_bytes) else {
        return svg_bytes.to_vec();
    };
    let sw_clamped = stroke_width_x10.clamp(10, 30);
    let whole = sw_clamped / 10;
    let frac = sw_clamped % 10;
    let replacement = if frac == 0 {
        format!("stroke-width=\"{whole}\"")
    } else {
        format!("stroke-width=\"{whole}.{frac}\"")
    };

    if let Some(pos) = text.find("stroke-width=\"") {
        let after_prefix = pos + "stroke-width=\"".len();
        if let Some(end_quote_rel) = text[after_prefix..].find('"') {
            let end_idx = after_prefix + end_quote_rel + 1;
            let mut out = String::with_capacity(text.len() + 8);
            out.push_str(&text[..pos]);
            out.push_str(&replacement);
            out.push_str(&text[end_idx..]);
            return out.into_bytes();
        }
    }

    // Fallback: inject attribute right after `<svg` if missing
    if let Some(svg_pos) = text.find("<svg") {
        let insert_at = svg_pos + "<svg".len();
        let mut out = String::with_capacity(text.len() + replacement.len() + 1);
        out.push_str(&text[..insert_at]);
        out.push(' ');
        out.push_str(&replacement);
        out.push_str(&text[insert_at..]);
        return out.into_bytes();
    }

    svg_bytes.to_vec()
}

/// Render a Lucide [`IconSpec`] on GPU via [`gpui::svg()`], scaling its pixel size by `scale`.
/// Falls back to a compact subtle placeholder ring while its SVG is being fetched asynchronously.
#[must_use]
pub fn render_lucide_icon(
    spec: &IconSpec,
    default_size_px: f32,
    scale: f32,
    default_color_rgb: u32,
    asset_source: &HubIconAssetSource,
) -> AnyElement {
    let logical_sz = spec.size_px.map_or(default_size_px, f32::from);
    let sz = (logical_sz * scale).clamp(10.0, 96.0);
    let color = spec.color_rgb.unwrap_or(default_color_rgb) & MAX_RGB_COLOR;
    let path = HubIconAssetSource::asset_path_for_spec(spec);

    if asset_source.is_cached(&spec.name) {
        svg()
            .path(path)
            .size(px(sz))
            .flex_shrink_0()
            .text_color(rgb(color))
            .into_any_element()
    } else {
        // Subtle crisp placeholder while background fetch completes (milliseconds on loopback)
        div()
            .size(px(sz))
            .flex_shrink_0()
            .rounded_sm()
            .border_1()
            .border_color(rgba((color << 8) | 0x55))
            .bg(rgba((color << 8) | 0x18))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .size(px((sz * 0.35).clamp(3.0, 10.0)))
                    .rounded_full()
                    .bg(rgba((color << 8) | 0x88)),
            )
            .into_any_element()
    }
}

/// Interactive state for the Searchable Lucide Icon Picker shared across Deck & Studio inspectors.
pub struct IconPickerState {
    pub open: bool,
    pub slot: IconSlot,
    pub catalog: Vec<IconCatalogItem>,
    pub catalog_loaded: bool,
    pub catalog_fetching: bool,
    pub query: String,
    pub category: String,
    pub visible_limit: usize,
    pub grid_scroll: ScrollHandle,
}

impl IconPickerState {
    /// Construct a fresh [`IconPickerState`] seeded with a compact built-in fallback catalog
    /// until `GET /api/v1/icons?limit=2500` completes.
    #[must_use]
    pub fn new<V: 'static>(_cx: &mut Context<V>) -> Self {
        Self {
            open: false,
            slot: IconSlot::Default,
            catalog: fallback_icon_catalog(),
            catalog_loaded: false,
            catalog_fetching: false,
            query: String::new(),
            category: "All".to_owned(),
            visible_limit: ICON_PICKER_PAGE_STEP,
            grid_scroll: ScrollHandle::new(),
        }
    }

    /// Replace the local catalog with the authoritative Hub response.
    pub fn apply_catalog(&mut self, items: Vec<IconCatalogItem>) {
        if !items.is_empty() {
            self.catalog = items;
            self.catalog_loaded = true;
        }
        self.catalog_fetching = false;
    }

    /// Filtered catalog slice matching current `query` and `category`.
    #[must_use]
    pub fn filtered_items(&self) -> Vec<&IconCatalogItem> {
        filter_icon_catalog(&self.catalog, &self.query, &self.category)
    }

    /// Names of icons currently visible on the active Icon Picker page (for background pre-fetch).
    #[must_use]
    pub fn visible_icon_names(&self) -> Vec<String> {
        if !self.open {
            return Vec::new();
        }
        self.filtered_items()
            .into_iter()
            .take(self.visible_limit)
            .map(|item| item.name.clone())
            .collect()
    }
}

/// Filter Lucide catalog items locally by case-insensitive `query` (name, tags, categories)
/// and optional `category` chip (`"All"` disables category filtering), ranking exact and prefix
/// name matches first.
#[must_use]
pub fn filter_icon_catalog<'a>(
    items: &'a [IconCatalogItem],
    query: &str,
    category: &str,
) -> Vec<&'a IconCatalogItem> {
    let q = query.trim().to_ascii_lowercase();
    let cat = category.trim().to_ascii_lowercase();
    let filter_cat = !cat.is_empty() && cat != "all";

    let mut ranked: Vec<(u8, &'a IconCatalogItem)> = Vec::new();
    for item in items {
        if filter_cat {
            let cat_match = item
                .categories
                .iter()
                .any(|c| c.to_ascii_lowercase().contains(&cat))
                || item
                    .tags
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(&cat))
                || item.name.to_ascii_lowercase().contains(&cat);
            if !cat_match {
                continue;
            }
        }

        if q.is_empty() {
            ranked.push((3, item));
            continue;
        }

        let name_lower = item.name.to_ascii_lowercase();
        if name_lower == q {
            ranked.push((0, item));
        } else if name_lower.starts_with(&q) {
            ranked.push((1, item));
        } else if name_lower.contains(&q) {
            ranked.push((2, item));
        } else if item
            .tags
            .iter()
            .any(|t| t.to_ascii_lowercase().contains(&q))
            || item
                .categories
                .iter()
                .any(|c| c.to_ascii_lowercase().contains(&q))
        {
            ranked.push((3, item));
        }
    }

    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    ranked.into_iter().map(|(_, item)| item).collect()
}

/// Collect a deduplicated list of every Lucide icon name referenced in the active [`SceneDocument`]
/// and the active [`MetaWidgetTemplate`] Studio draft (both `icon` and `active_icon`).
#[must_use]
pub fn collect_referenced_icon_names(
    scene: Option<&SceneDocument>,
    studio_draft: &MetaWidgetTemplate,
) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();

    let mut push_spec = |spec: &Option<IconSpec>| {
        if let Some(s) = spec {
            let norm = normalize_icon_name(&s.name);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    };

    if let Some(sc) = scene {
        for tab in &sc.tabs {
            for w in &tab.widgets {
                push_spec(&w.icon);
                push_spec(&w.active_icon);
                for n in &w.nodes {
                    push_spec(&n.icon);
                    push_spec(&n.active_icon);
                }
            }
        }
    }

    for n in &studio_draft.nodes {
        push_spec(&n.icon);
        push_spec(&n.active_icon);
    }

    out
}

/// Curated fallback list of common Lucide icons shown before `GET /api/v1/icons?limit=2500` arrives.
#[must_use]
pub fn fallback_icon_catalog() -> Vec<IconCatalogItem> {
    const SEED: [(&str, &[&str], &[&str]); 50] = [
        ("play", &["start", "resume", "music"], &["media", "audio"]),
        ("pause", &["hold", "stop", "music"], &["media", "audio"]),
        ("square", &["stop", "record"], &["media"]),
        ("skip-back", &["previous", "track"], &["media", "audio"]),
        ("skip-forward", &["next", "track"], &["media", "audio"]),
        ("fast-forward", &["seek", "speed"], &["media"]),
        ("rewind", &["seek", "back"], &["media"]),
        ("repeat", &["loop", "playlist"], &["media"]),
        ("shuffle", &["random", "playlist"], &["media"]),
        ("music", &["song", "spotify", "audio"], &["media", "audio"]),
        ("volume-2", &["sound", "speaker", "loud"], &["audio"]),
        ("volume-1", &["sound", "speaker", "low"], &["audio"]),
        ("volume-x", &["mute", "silent", "off"], &["audio"]),
        ("mic", &["microphone", "voice", "record"], &["audio"]),
        ("mic-off", &["mute", "microphone"], &["audio"]),
        (
            "headphones",
            &["audio", "output", "music"],
            &["audio", "devices"],
        ),
        ("speaker", &["audio", "output"], &["audio", "devices"]),
        (
            "sliders-horizontal",
            &["mixer", "eq", "settings"],
            &["audio", "system"],
        ),
        ("power", &["shutdown", "toggle", "on"], &["system"]),
        ("settings", &["gear", "config", "preferences"], &["system"]),
        ("refresh-cw", &["reload", "sync"], &["system", "arrows"]),
        ("terminal", &["shell", "cli", "console"], &["system"]),
        (
            "cpu",
            &["processor", "stats", "hardware"],
            &["system", "devices"],
        ),
        ("hard-drive", &["disk", "storage"], &["system", "devices"]),
        ("activity", &["pulse", "telemetry", "monitor"], &["system"]),
        ("gauge", &["meter", "speed", "performance"], &["system"]),
        ("clock", &["time", "rtc", "schedule"], &["system"]),
        ("sun", &["brightness", "light", "day"], &["system"]),
        ("moon", &["dark", "sleep", "night"], &["system"]),
        ("lock", &["security", "screen"], &["system", "alerts"]),
        ("unlock", &["open", "security"], &["system"]),
        ("wifi", &["network", "wireless"], &["devices", "system"]),
        (
            "wifi-off",
            &["offline", "disconnect"],
            &["devices", "alerts"],
        ),
        ("usb", &["serial", "cable", "port"], &["devices"]),
        ("monitor", &["display", "screen", "pc"], &["devices"]),
        ("laptop", &["computer", "host", "target"], &["devices"]),
        ("keyboard", &["hotkey", "macro", "input"], &["devices"]),
        ("camera", &["obs", "video", "stream"], &["media", "devices"]),
        (
            "video",
            &["stream", "obs", "record"],
            &["media", "communication"],
        ),
        (
            "video-off",
            &["camera", "mute"],
            &["media", "communication"],
        ),
        (
            "bell",
            &["notification", "alert"],
            &["alerts", "communication"],
        ),
        (
            "bell-off",
            &["dnd", "silent", "mute"],
            &["alerts", "communication"],
        ),
        ("alert-triangle", &["warning", "danger"], &["alerts"]),
        ("check", &["ok", "confirm", "active"], &["alerts", "system"]),
        ("x", &["close", "cancel", "clear"], &["alerts", "system"]),
        ("arrow-up", &["up", "increase"], &["arrows"]),
        ("arrow-down", &["down", "decrease"], &["arrows"]),
        (
            "folder",
            &["directory", "files", "layer"],
            &["files", "layout"],
        ),
        ("layout-grid", &["deck", "tiles", "grid"], &["layout"]),
        (
            "home",
            &["main", "house", "dashboard"],
            &["layout", "system"],
        ),
    ];

    SEED.iter()
        .map(|(name, tags, cats)| IconCatalogItem {
            name: (*name).to_owned(),
            tags: tags.iter().map(|s| (*s).to_owned()).collect(),
            categories: cats.iter().map(|s| (*s).to_owned()).collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::hub_client::{
        BearerToken, CompositeNode, CompositeNodeKind, LoopbackHubUrl, MetaWidgetSource, TabDef,
        TabScope, WidgetDef, WidgetKind,
    };

    fn dummy_source() -> HubIconAssetSource {
        let url = LoopbackHubUrl::parse("http://127.0.0.1:4170").expect("url");
        let tok = BearerToken::from_raw("test-tok".to_owned()).expect("tok");
        HubIconAssetSource::new(HubClient::new(url, tok))
    }

    #[test]
    fn asset_source_loads_cached_svg_non_blocking_and_rewrites_stroke_width() {
        let src = dummy_source();
        // Miss returns Ok(None) immediately without blocking
        assert!(src.load("lucide/play.svg").expect("load miss").is_none());

        let sample_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" stroke="currentColor" stroke-width="2"><polygon points="5 3 19 12 5 21 5 3"/></svg>"#;
        src.insert_svg("lucide:Play", sample_svg.to_vec());

        assert!(src.is_cached("play"));
        let hit = src
            .load("lucide/play.svg")
            .expect("load hit")
            .expect("bytes");
        assert_eq!(hit.as_ref(), sample_svg);

        // Stroke width variant `@sw15` rewrites `stroke-width="2"` -> `stroke-width="1.5"`
        let sw15 = src
            .load("lucide/play@sw15.svg")
            .expect("load sw15")
            .expect("sw15 bytes");
        let sw15_str = String::from_utf8_lossy(&sw15);
        assert!(sw15_str.contains(r#"stroke-width="1.5""#));

        // `@sw25` -> `stroke-width="2.5"`
        let sw25 = src
            .load("lucide/play@sw25.svg")
            .expect("load sw25")
            .expect("sw25 bytes");
        let sw25_str = String::from_utf8_lossy(&sw25);
        assert!(sw25_str.contains(r#"stroke-width="2.5""#));

        let listed = src.list("lucide/").expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].as_ref(), "lucide/play.svg");
    }

    #[test]
    fn take_missing_for_fetch_deduplicates_cached_and_inflight_names() {
        let src = dummy_source();
        src.insert_svg("play", b"<svg></svg>".to_vec());

        let req = vec![
            "play".to_owned(),
            "lucide:pause".to_owned(),
            "pause".to_owned(),
            "volume-2".to_owned(),
            "mic".to_owned(),
        ];
        let batch1 = src.take_missing_for_fetch(&req, 2);
        assert_eq!(batch1, vec!["pause".to_owned(), "volume-2".to_owned()]);

        // `pause` and `volume-2` are now marked in-flight, so next call picks `mic` only
        let batch2 = src.take_missing_for_fetch(&req, 10);
        assert_eq!(batch2, vec!["mic".to_owned()]);
    }

    #[test]
    fn fetch_batch_blocking_clears_all_remaining_inflight_on_transport_error() {
        // Bind then drop an ephemeral port so connections fail fast with ConnectionRefused
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);

        let url = LoopbackHubUrl::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let tok = BearerToken::from_raw("test-tok".to_owned()).expect("tok");
        let src = HubIconAssetSource::new(HubClient::with_timeout(
            url,
            tok,
            std::time::Duration::from_millis(200),
        ));

        let req = vec!["play".to_owned(), "pause".to_owned(), "mic".to_owned()];
        let batch = src.take_missing_for_fetch(&req, 10);
        assert_eq!(batch.len(), 3);

        // Transport error aborts early and must clear ALL 3 names from `in_flight`
        assert_eq!(src.fetch_batch_blocking(&batch), 0);

        // Next call must see all 3 names as retryable (none stuck in `in_flight` or `failed`)
        let retry = src.take_missing_for_fetch(&req, 10);
        assert_eq!(retry, req);
    }

    #[test]
    fn filter_icon_catalog_ranks_exact_prefix_contains_and_filters_category() {
        let items = fallback_icon_catalog();

        let vol = filter_icon_catalog(&items, "vol", "audio");
        assert_ne!(vol.len(), 0);
        assert!(vol.iter().all(|i| i.name.starts_with("volume-")));

        let exact = filter_icon_catalog(&items, "play", "All");
        assert_eq!(exact.first().map(|i| i.name.as_str()), Some("play"));

        let tag_match = filter_icon_catalog(&items, "spotify", "All");
        assert!(tag_match.iter().any(|i| i.name == "music"));

        let cat_only = filter_icon_catalog(&items, "", "devices");
        assert!(cat_only.iter().any(|i| i.name == "usb"));
        assert!(!cat_only.iter().any(|i| i.name == "shuffle"));
    }

    #[test]
    fn collect_referenced_icon_names_deduplicates_scene_and_studio_icons() {
        let mut comp_node = CompositeNode::new(CompositeNodeKind::Button, Some(0));
        comp_node.icon = Some(IconSpec::named("play"));
        comp_node.active_icon = Some(IconSpec::named("pause"));

        let scene = SceneDocument {
            revision: 1,
            name: "Deck".to_owned(),
            screen_w: 1024,
            screen_h: 600,
            long_press_ms: 500,
            active_tab: "main".to_owned(),
            theme: None,
            tabs: vec![TabDef {
                id: "main".to_owned(),
                title: "Main".to_owned(),
                scope: TabScope::Global,
                target_id: None,
                cols: 5,
                rows: 4,
                widgets: vec![WidgetDef {
                    id: "b1".to_owned(),
                    kind: WidgetKind::Button,
                    label: "Mute".to_owned(),
                    sublabel: None,
                    row: 0,
                    col: 0,
                    row_span: 1,
                    col_span: 1,
                    bg_rgb: None,
                    fg_rgb: None,
                    min_value: None,
                    max_value: None,
                    value: None,
                    long_press_ms: None,
                    img_hash16: None,
                    icon: Some(IconSpec::named("lucide:volume-2")),
                    active_icon: Some(IconSpec::named("volume-x")),
                    active_label: Some("Muted".to_owned()),
                    active_bg_rgb: None,
                    active_fg_rgb: None,
                    bind: None,
                    radius_px: None,
                    border_px: None,
                    border_rgb: None,
                    nodes: vec![comp_node.clone()],
                    template_id: None,
                    template_revision: None,
                    template_node_ids: BTreeMap::new(),
                    extra: BTreeMap::new(),
                }],
                extra: BTreeMap::new(),
            }],
            actions: BTreeMap::new(),
            extra: BTreeMap::new(),
        };

        let mut studio_node = CompositeNode::new(CompositeNodeKind::Button, Some(0));
        studio_node.icon = Some(IconSpec::named("mic"));
        studio_node.active_icon = Some(IconSpec::named("play")); // duplicate
        let draft = MetaWidgetTemplate {
            id: "tpl".to_owned(),
            name: "Tpl".to_owned(),
            description: String::new(),
            default_col_span: 2,
            default_row_span: 2,
            bg_rgb: None,
            fg_rgb: None,
            nodes: vec![
                CompositeNode::new(CompositeNodeKind::Col, None),
                studio_node,
            ],
            default_actions: BTreeMap::new(),
            source: MetaWidgetSource::User,
            has_builtin_default: false,
            lua_code: None,
            revision: 0,
            extra: BTreeMap::new(),
        };

        let names = collect_referenced_icon_names(Some(&scene), &draft);
        assert_eq!(
            names,
            vec![
                "volume-2".to_owned(),
                "volume-x".to_owned(),
                "play".to_owned(),
                "pause".to_owned(),
                "mic".to_owned(),
            ]
        );
    }
}
