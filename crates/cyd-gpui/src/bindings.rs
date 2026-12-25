//! Canonical Live Data Binding catalog and live preview resolution for Deck Console & Studio.

use crate::hub_client::{DeviceSnapshot, LiveStateSnapshot};

/// Category grouping for the Live Data Binding picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingCategory {
    Media,
    Audio,
    System,
    Clock,
    HostDeck,
    Rex,
}

impl BindingCategory {
    /// Human-readable category heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Media => "Now Playing",
            Self::Audio => "Audio",
            Self::System => "System",
            Self::Clock => "Clock",
            Self::HostDeck => "Host & Deck",
            Self::Rex => "Rex Agents",
        }
    }
}

/// Format a binding key into a friendly plain-English label (e.g. `"Now Playing · Track Title"`),
/// falling back to the raw key for custom `lua:` keys.
#[must_use]
pub fn friendly_binding_label(key: &str) -> String {
    let trimmed = key.trim();
    if let Some(spec) = DATA_BINDINGS.iter().find(|s| s.key == trimmed) {
        if spec.label.contains(" · ") {
            spec.label.to_owned()
        } else {
            format!("{} · {}", spec.category.label(), spec.label)
        }
    } else {
        trimmed.to_owned()
    }
}

/// Metadata describing one canonical `bind` key supported by `cyd-hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataBindingSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub category: BindingCategory,
    pub sample_value: &'static str,
}

/// Complete catalog of canonical live data binding keys matching `cyd-hub`.
pub const DATA_BINDINGS: &[DataBindingSpec] = &[
    DataBindingSpec {
        key: "media.card",
        label: "Media Card (Full)",
        category: BindingCategory::Media,
        sample_value: "Now Playing",
    },
    DataBindingSpec {
        key: "media.title",
        label: "Track Title",
        category: BindingCategory::Media,
        sample_value: "Midnight City",
    },
    DataBindingSpec {
        key: "media.artist",
        label: "Artist",
        category: BindingCategory::Media,
        sample_value: "M83",
    },
    DataBindingSpec {
        key: "media.album",
        label: "Album",
        category: BindingCategory::Media,
        sample_value: "Hurry Up",
    },
    DataBindingSpec {
        key: "media.art",
        label: "Album Art",
        category: BindingCategory::Media,
        sample_value: "art",
    },
    DataBindingSpec {
        key: "media.progress",
        label: "Track Progress",
        category: BindingCategory::Media,
        sample_value: "42%",
    },
    DataBindingSpec {
        key: "media.time_elapsed",
        label: "Elapsed Time",
        category: BindingCategory::Media,
        sample_value: "1:38",
    },
    DataBindingSpec {
        key: "media.time_total",
        label: "Total Duration",
        category: BindingCategory::Media,
        sample_value: "4:03",
    },
    DataBindingSpec {
        key: "media.is_playing",
        label: "Playing State",
        category: BindingCategory::Media,
        sample_value: "Playing",
    },
    DataBindingSpec {
        key: "audio.volume_pct",
        label: "Volume %",
        category: BindingCategory::Audio,
        sample_value: "72%",
    },
    DataBindingSpec {
        key: "audio.volume_level",
        label: "Volume Level (0..1000)",
        category: BindingCategory::Audio,
        sample_value: "720",
    },
    DataBindingSpec {
        key: "audio.muted",
        label: "Muted State",
        category: BindingCategory::Audio,
        sample_value: "Live",
    },
    DataBindingSpec {
        key: "sys.cpu_pct",
        label: "CPU %",
        category: BindingCategory::System,
        sample_value: "24%",
    },
    DataBindingSpec {
        key: "sys.cpu_bar",
        label: "CPU Bar",
        category: BindingCategory::System,
        sample_value: "24%",
    },
    DataBindingSpec {
        key: "sys.ram_pct",
        label: "RAM %",
        category: BindingCategory::System,
        sample_value: "58%",
    },
    DataBindingSpec {
        key: "sys.ram_bar",
        label: "RAM Bar",
        category: BindingCategory::System,
        sample_value: "58%",
    },
    DataBindingSpec {
        key: "sys.ram_used_gb",
        label: "RAM Used GB",
        category: BindingCategory::System,
        sample_value: "18.4 GB",
    },
    DataBindingSpec {
        key: "clock.time",
        label: "Clock Time",
        category: BindingCategory::Clock,
        sample_value: "14:32",
    },
    DataBindingSpec {
        key: "clock.date",
        label: "Clock Date",
        category: BindingCategory::Clock,
        sample_value: "Fri, Dec 25",
    },
    DataBindingSpec {
        key: "host.active_target",
        label: "Active Target",
        category: BindingCategory::HostDeck,
        sample_value: "local",
    },
    DataBindingSpec {
        key: "deck.battery_pct",
        label: "Deck Battery %",
        category: BindingCategory::HostDeck,
        sample_value: "88%",
    },
    DataBindingSpec {
        key: "deck.wifi_rssi",
        label: "Deck Wi-Fi RSSI",
        category: BindingCategory::HostDeck,
        sample_value: "-54 dBm",
    },
    DataBindingSpec {
        key: "rex.waiting_count",
        label: "Rex · Waiting Count",
        category: BindingCategory::Rex,
        sample_value: "0",
    },
    DataBindingSpec {
        key: "rex.waiting_label",
        label: "Rex · Waiting Status",
        category: BindingCategory::Rex,
        sample_value: "All clear",
    },
    DataBindingSpec {
        key: "rex.waiting_active",
        label: "Rex · Waiting Alert (Active)",
        category: BindingCategory::Rex,
        sample_value: "Idle",
    },
    DataBindingSpec {
        key: "rex.summary",
        label: "Rex · Agent Summary",
        category: BindingCategory::Rex,
        sample_value: "0 waiting · 0 working",
    },
];

/// Format milliseconds as `M:SS` (e.g. `98_000` -> `"1:38"`).
#[must_use]
pub fn format_duration_mm_ss(ms: u64) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

/// Resolve a binding key into live display text using `GET /api/v1/live-state` and the connected
/// deck's telemetry snapshot.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn resolve_live_binding_text(
    bind: &str,
    live: &LiveStateSnapshot,
    device: Option<&DeviceSnapshot>,
) -> Option<String> {
    let key = bind.trim();
    match key {
        "media.title" | "media.card" => Some(
            live.media
                .title
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Nothing Playing")
                .to_owned(),
        ),
        "media.artist" => Some(
            live.media
                .artist
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_owned(),
        ),
        "media.album" => Some(
            live.media
                .album
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_owned(),
        ),
        "media.art" => Some(if live.media.art_hash16_hex.is_some() {
            "Cover".to_owned()
        } else {
            "No Art".to_owned()
        }),
        "media.progress" => Some(format!(
            "{}%",
            live.media.progress_permille.clamp(0, 1000) / 10
        )),
        "media.time_elapsed" => Some(
            live.media
                .position_ms
                .map_or_else(|| "—".to_owned(), format_duration_mm_ss),
        ),
        "media.time_total" => Some(
            live.media
                .duration_ms
                .map_or_else(|| "—".to_owned(), format_duration_mm_ss),
        ),
        "media.is_playing" => Some(if live.media.is_playing {
            "Playing".to_owned()
        } else {
            "Paused".to_owned()
        }),
        "audio.volume_pct" => Some(
            live.volume_pct
                .map_or_else(|| "—".to_owned(), |v| format!("{v}%")),
        ),
        "audio.volume_level" => Some(
            live.volume_pct
                .map_or_else(|| "—".to_owned(), |v| format!("{}", u16::from(v) * 10)),
        ),
        "audio.muted" => Some(if live.muted.unwrap_or(false) {
            "Muted".to_owned()
        } else {
            "Unmuted".to_owned()
        }),
        "sys.cpu_pct" | "sys.cpu_bar" => Some(
            live.cpu_pct
                .map_or_else(|| "—".to_owned(), |v| format!("{v:.0}%")),
        ),
        "sys.ram_pct" | "sys.ram_bar" => Some(
            live.ram_pct
                .map_or_else(|| "—".to_owned(), |v| format!("{v}%")),
        ),
        "sys.ram_used_gb" => Some(
            live.ram_used_gb
                .map_or_else(|| "—".to_owned(), |v| format!("{v:.1} GB")),
        ),
        "clock.time" => {
            if live.clock_time.is_empty() {
                None
            } else {
                Some(live.clock_time.clone())
            }
        }
        "clock.date" => {
            if live.clock_date.is_empty() {
                None
            } else {
                Some(live.clock_date.clone())
            }
        }
        "host.active_target" => live.active_target.clone(),
        "deck.battery_pct" => device
            .and_then(|d| d.latest_telemetry.as_ref())
            .and_then(|t| t.power.state_of_charge)
            .map(|soc| format!("{soc}%")),
        "deck.wifi_rssi" => device
            .and_then(|d| d.latest_telemetry.as_ref())
            .and_then(|t| t.wifi_rssi_dbm)
            .map(|dbm| format!("{dbm} dBm")),
        "rex.waiting_count" => Some(
            live.rex
                .as_ref()
                .map_or_else(|| "0".to_owned(), |r| r.blocked_count.to_string()),
        ),
        "rex.waiting_label" => Some(
            live.rex
                .as_ref()
                .filter(|r| !r.waiting_label.is_empty())
                .map_or_else(|| "All clear".to_owned(), |r| r.waiting_label.clone()),
        ),
        "rex.waiting_active" => Some(if live.rex.as_ref().is_some_and(|r| r.blocked_count > 0) {
            "Waiting".to_owned()
        } else {
            "Idle".to_owned()
        }),
        "rex.summary" => Some(
            live.rex
                .as_ref()
                .filter(|r| !r.summary.is_empty())
                .map_or_else(|| "No Rex agents".to_owned(), |r| r.summary.clone()),
        ),
        other if other.starts_with("lua:") => Some(other.to_owned()),
        _ => None,
    }
}

/// Resolve a numeric binding key into a `0..=1000` permille value for `Slider` / `Bar` previews.
#[must_use]
pub fn resolve_live_binding_permille(bind: &str, live: &LiveStateSnapshot) -> Option<i32> {
    match bind.trim() {
        "media.progress" => Some(live.media.progress_permille.clamp(0, 1000)),
        "audio.volume_level" | "audio.volume_pct" => {
            live.volume_pct.map(|v| i32::from(v.min(100)) * 10)
        }
        "sys.cpu_bar" | "sys.cpu_pct" => live
            .cpu_pct
            .map(|v| (v.clamp(0.0, 100.0) * 10.0).round() as i32),
        "sys.ram_bar" | "sys.ram_pct" => live.ram_pct.map(|v| i32::from(v.min(100)) * 10),
        _ => None,
    }
}

/// Resolve a boolean state binding key (`media.is_playing`, `audio.muted`, `rex.waiting_active`)
/// for Active-state preview.
#[must_use]
pub fn resolve_live_binding_active(bind: &str, live: &LiveStateSnapshot) -> Option<bool> {
    match bind.trim() {
        "media.is_playing" => Some(live.media.is_playing),
        "audio.muted" => live.muted,
        "rex.waiting_active" => Some(live.rex.as_ref().is_some_and(|r| r.blocked_count > 0)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_client::{LiveMediaSnapshot, LiveRexSnapshot};

    #[test]
    fn resolves_live_text_permille_and_boolean_bindings() {
        let live = LiveStateSnapshot {
            clock_time: "09:45".to_owned(),
            clock_date: "Fri, Dec 25".to_owned(),
            cpu_pct: Some(34.6),
            ram_pct: Some(52),
            ram_used_gb: Some(16.7),
            volume_pct: Some(68),
            muted: Some(true),
            active_target: Some("workstation".to_owned()),
            media: LiveMediaSnapshot {
                title: Some("Starlight".to_owned()),
                artist: Some("Muse".to_owned()),
                album: Some("Black Holes".to_owned()),
                is_playing: true,
                progress_permille: 425,
                position_ms: Some(98_000),
                duration_ms: Some(240_000),
                art_hash16_hex: None,
            },
            rex: None,
        };

        assert_eq!(
            resolve_live_binding_text("media.title", &live, None).as_deref(),
            Some("Starlight")
        );
        assert_eq!(
            resolve_live_binding_text("media.artist", &live, None).as_deref(),
            Some("Muse")
        );
        assert_eq!(
            resolve_live_binding_text("media.time_elapsed", &live, None).as_deref(),
            Some("1:38")
        );
        assert_eq!(
            resolve_live_binding_text("media.time_total", &live, None).as_deref(),
            Some("4:00")
        );
        assert_eq!(
            resolve_live_binding_text("sys.cpu_pct", &live, None).as_deref(),
            Some("35%")
        );
        assert_eq!(
            resolve_live_binding_text("sys.ram_used_gb", &live, None).as_deref(),
            Some("16.7 GB")
        );
        assert_eq!(
            resolve_live_binding_text("audio.volume_pct", &live, None).as_deref(),
            Some("68%")
        );
        assert_eq!(
            resolve_live_binding_text("host.active_target", &live, None).as_deref(),
            Some("workstation")
        );
        assert_eq!(
            resolve_live_binding_text("lua:obs.scene", &live, None).as_deref(),
            Some("lua:obs.scene")
        );

        assert_eq!(
            resolve_live_binding_permille("media.progress", &live),
            Some(425)
        );
        assert_eq!(
            resolve_live_binding_permille("audio.volume_level", &live),
            Some(680)
        );
        assert_eq!(
            resolve_live_binding_permille("sys.cpu_bar", &live),
            Some(346)
        );
        assert_eq!(
            resolve_live_binding_active("media.is_playing", &live),
            Some(true)
        );
        assert_eq!(
            resolve_live_binding_active("audio.muted", &live),
            Some(true)
        );
        assert_eq!(
            resolve_live_binding_permille("sys.ram_bar", &live),
            Some(520)
        );

        let empty = LiveStateSnapshot::default();
        assert_eq!(
            resolve_live_binding_text("media.time_elapsed", &empty, None).as_deref(),
            Some("—")
        );
        assert_eq!(
            resolve_live_binding_text("media.time_total", &empty, None).as_deref(),
            Some("—")
        );
        assert_eq!(
            resolve_live_binding_text("sys.ram_pct", &empty, None).as_deref(),
            Some("—")
        );
    }

    #[test]
    fn resolves_rex_agent_bindings_and_active_flag() {
        let live = LiveStateSnapshot {
            rex: Some(LiveRexSnapshot {
                blocked_count: 2,
                working_count: 3,
                done_count: 1,
                error_count: 0,
                waiting_label: "2 waiting".to_owned(),
                summary: "2 waiting · 3 working".to_owned(),
            }),
            ..LiveStateSnapshot::default()
        };
        let empty = LiveStateSnapshot::default();

        assert_eq!(
            resolve_live_binding_text("rex.waiting_count", &live, None).as_deref(),
            Some("2")
        );
        assert_eq!(
            resolve_live_binding_text("rex.waiting_label", &live, None).as_deref(),
            Some("2 waiting")
        );
        assert_eq!(
            resolve_live_binding_text("rex.waiting_active", &live, None).as_deref(),
            Some("Waiting")
        );
        assert_eq!(
            resolve_live_binding_text("rex.summary", &live, None).as_deref(),
            Some("2 waiting · 3 working")
        );
        assert_eq!(
            resolve_live_binding_active("rex.waiting_active", &live),
            Some(true)
        );
        assert_eq!(
            resolve_live_binding_active("rex.waiting_active", &empty),
            Some(false)
        );
        assert_eq!(
            friendly_binding_label("rex.waiting_label"),
            "Rex · Waiting Status"
        );
    }
}
