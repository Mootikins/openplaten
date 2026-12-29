//! Atomic JSON persistence for the active [`SceneDocument`] and paired devices metadata
//! (`docs/ARCHITECTURE.md` §5, §7).
//!
//! Every write uses a crash-safe temp-file -> flush -> `sync_all` -> atomic `rename` sequence
//! inside the same directory so a power loss or crash mid-write never corrupts `scene.json`
//! or `devices.json`. Secrets (PSKs, API tokens) are never written to plaintext logs or to
//! `devices.json`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use openplaten_assets::{EncodedAsset, parse_lvgl_header};
use openplaten_protocol::{
    AssetFormat, AssetTarget, MAX_PROVISION_PSK_LEN, MIN_PSK_LEN, Psk, WidgetDelta,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::assets::MAX_ENCODED_ASSET_BYTES;
use crate::config::PairedDevice;
use crate::meta_widgets::{
    MAX_USER_META_WIDGETS, MetaWidgetSource, MetaWidgetTemplate, is_builtin_meta_widget_id,
    validate_meta_widget_template,
};
use crate::scene::{SceneDocument, SceneError};

/// Built-in default scene profile identifier persisted at `<data_dir>/scene.json`.
pub const DEFAULT_PROFILE_ID: &str = "default";

/// Subdirectory under `--data-dir` storing additional named scene profiles (`<id>.json`).
pub const SCENES_DIR_NAME: &str = "scenes";

/// Maximum byte length of a named scene profile slug (`[a-z0-9][a-z0-9_-]{0,47}`).
pub const MAX_PROFILE_ID_LEN: usize = 48;

/// Maximum total number of named scene profiles (including `"default"`).
pub const MAX_PROFILES: usize = 32;

/// Filename for the persisted active scene document inside `--data-dir`.
pub const SCENE_FILE_NAME: &str = "scene.json";

/// Filename for the persisted non-secret paired device metadata inside `--data-dir`.
pub const DEVICES_FILE_NAME: &str = "devices.json";

/// Filename for the persisted dynamically paired device PSKs inside `--data-dir`.
pub const PAIRED_DEVICE_KEYS_FILE_NAME: &str = "paired_device_keys.json";

/// Filename for persisted user-created composable meta-widget templates inside `--data-dir`.
pub const META_WIDGETS_FILE_NAME: &str = "meta_widgets.json";

/// Subdirectory under `--data-dir` storing persisted transcoded LVGL v9.3 `.lvgl` asset blobs.
pub const ASSETS_DIR_NAME: &str = "assets";

/// Current on-disk schema version for `devices.json`.
pub const DEVICES_SCHEMA_VERSION: u32 = 1;

/// Current on-disk schema version for `paired_device_keys.json`.
pub const PAIRED_DEVICE_KEYS_SCHEMA_VERSION: u32 = 1;

/// Current on-disk schema version for `meta_widgets.json`.
pub const META_WIDGETS_SCHEMA_VERSION: u32 = 1;

/// Maximum JSON store file size read from disk (256 KiB).
pub const MAX_STORE_FILE_BYTES: u64 = 256 * 1024;

/// Maximum number of persisted `.lvgl` asset files kept on disk under `<data_dir>/assets/`.
pub const MAX_PERSISTED_ASSETS: usize = 64;

/// Maximum total byte footprint of persisted `.lvgl` assets on disk (16 MiB).
pub const MAX_PERSISTED_ASSETS_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Errors returned while loading or atomically persisting Hub state.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Filesystem I/O failure.
    #[error("store I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("store JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Persisted or candidate scene failed semantic validation.
    #[error("scene validation error: {0}")]
    InvalidScene(#[from] SceneError),

    /// On-disk JSON file exceeded [`MAX_STORE_FILE_BYTES`].
    #[error("persisted store file `{path}` exceeds maximum size of {max} bytes")]
    FileTooLarge { path: PathBuf, max: u64 },

    /// Persisted `devices.json` carries an unsupported `schema_version`.
    #[error("unsupported devices.json schema_version {0} (expected {DEVICES_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion(u32),

    /// Persisted or candidate LVGL asset blob failed integrity validation.
    #[error("invalid LVGL asset blob: {0}")]
    InvalidAsset(String),

    /// Persisted or candidate meta-widget template failed validation.
    #[error("invalid meta-widget template: {0}")]
    InvalidMetaWidget(String),

    /// Persisted paired device key entry failed validation.
    #[error("invalid paired device key entry: {0}")]
    InvalidPairedDeviceKey(String),

    /// Named scene profile ID failed validation or violated default-profile rules.
    #[error("invalid scene profile: {0}")]
    InvalidProfile(String),
}

/// Validates a scene profile slug (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn validate_profile_id(id: &str) -> Result<(), StoreError> {
    if id.is_empty() || id.len() > MAX_PROFILE_ID_LEN {
        return Err(StoreError::InvalidProfile(format!(
            "profile id must be 1..={MAX_PROFILE_ID_LEN} ASCII characters matching [a-z0-9][a-z0-9_-]*"
        )));
    }
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return Err(StoreError::InvalidProfile(
            "profile id cannot be empty".to_owned(),
        ));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(StoreError::InvalidProfile(format!(
            "profile id `{id}` must start with ASCII lowercase letter or digit"
        )));
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
        return Err(StoreError::InvalidProfile(format!(
            "profile id `{id}` may only contain ASCII [a-z0-9_-]"
        )));
    }
    Ok(())
}

/// Normalizes an optional device scene profile assignment: `None` or `Some("default")`
/// becomes `Ok(None)` (meaning the built-in `"default"` profile).
pub fn normalize_opt_profile_id(profile: Option<&str>) -> Result<Option<String>, StoreError> {
    match profile {
        None | Some(DEFAULT_PROFILE_ID) => Ok(None),
        Some(id) => {
            validate_profile_id(id)?;
            Ok(Some(id.to_owned()))
        }
    }
}

/// Per-device idle backlight / display sleep policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplaySleepMode {
    /// Dim after `dim_timeout_s`, then blank/sleep backlight after `blank_timeout_s`.
    #[default]
    Sleep,
    /// Dim after `dim_timeout_s`, never blank backlight completely.
    DimOnly,
    /// Keep backlight at `brightness_pct` continuously.
    AlwaysOn,
}

impl DisplaySleepMode {
    /// Wire integer code matching firmware `__display_sleep_mode` (`0 = sleep`, `1 = dim_only`, `2 = always_on`).
    #[must_use]
    pub const fn wire_code(self) -> i32 {
        match self {
            Self::Sleep => 0,
            Self::DimOnly => 1,
            Self::AlwaysOn => 2,
        }
    }

    /// Canonical `snake_case` string label matching JSON serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::DimOnly => "dim_only",
            Self::AlwaysOn => "always_on",
        }
    }
}

/// Persisted per-device display power / backlight policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceDisplayPowerConfig {
    /// Sleep behavior mode (`"sleep"` | `"dim_only"` | `"always_on"`).
    pub mode: DisplaySleepMode,
    /// Active backlight brightness percentage (`10..=100`, default `100`).
    pub brightness_pct: u8,
    /// Idle dimmed backlight brightness percentage (`1..=100`, default `25`).
    pub idle_dim_pct: u8,
    /// Seconds of inactivity before dimming (`5..=3600`, default `30`).
    pub dim_timeout_s: u32,
    /// Seconds of inactivity before blanking/sleeping (`10..=7200`, default `60`).
    pub blank_timeout_s: u32,
}

impl Default for DeviceDisplayPowerConfig {
    fn default() -> Self {
        Self {
            mode: DisplaySleepMode::Sleep,
            brightness_pct: 100,
            idle_dim_pct: 25,
            dim_timeout_s: 30,
            blank_timeout_s: 60,
        }
    }
}

impl DeviceDisplayPowerConfig {
    /// Validate all numeric bounds for display power settings.
    pub fn validate(&self) -> Result<(), String> {
        if !(10..=100).contains(&self.brightness_pct) {
            return Err("brightness_pct must be in 10..=100".to_owned());
        }
        if !(1..=100).contains(&self.idle_dim_pct) {
            return Err("idle_dim_pct must be in 1..=100".to_owned());
        }
        if !(5..=3600).contains(&self.dim_timeout_s) {
            return Err("dim_timeout_s must be in 5..=3600".to_owned());
        }
        if !(10..=7200).contains(&self.blank_timeout_s) {
            return Err("blank_timeout_s must be in 10..=7200".to_owned());
        }
        Ok(())
    }

    /// Encode this policy into the 5 synthetic system [`WidgetDelta`] entries consumed by deck firmware.
    #[must_use]
    pub fn to_widget_deltas(&self) -> Vec<WidgetDelta> {
        let make = |id: &str, val: i32| WidgetDelta {
            widget_id: id.to_owned(),
            label: None,
            sublabel: None,
            bg_rgb: None,
            fg_rgb: None,
            value: Some(val),
            sparkline_push: None,
            img_hash16: None,
            active: None,
            visible: None,
            enabled: None,
        };
        vec![
            make("__brightness", i32::from(self.brightness_pct)),
            make("__dim_timeout_s", self.dim_timeout_s.cast_signed()),
            make("__blank_timeout_s", self.blank_timeout_s.cast_signed()),
            make("__idle_dim_pct", i32::from(self.idle_dim_pct)),
            make("__display_sleep_mode", self.mode.wire_code()),
        ]
    }
}

/// Non-secret paired device metadata persisted in `devices.json`.
///
/// Pre-shared keys are intentionally excluded from this metadata file and never logged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDeviceMeta {
    /// Persistent device identifier (`Hello.device_id`).
    pub device_id: String,
    /// Human-readable device display name.
    pub name: String,
    /// Optional assigned named scene profile ID (`None` means built-in `"default"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_profile: Option<String>,
    /// Per-device display backlight / sleep policy.
    #[serde(default)]
    pub display_power: DeviceDisplayPowerConfig,
}

impl From<&PairedDevice> for PairedDeviceMeta {
    fn from(dev: &PairedDevice) -> Self {
        Self {
            device_id: dev.device_id.clone(),
            name: dev.name.clone(),
            scene_profile: None,
            display_power: DeviceDisplayPowerConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDevicesFile {
    schema_version: u32,
    devices: Vec<PairedDeviceMeta>,
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct PersistedPairedDeviceKey {
    device_id: String,
    name: String,
    psk_hex: String,
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct PersistedPairedDeviceKeysFile {
    schema_version: u32,
    devices: Vec<PersistedPairedDeviceKey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedMetaWidgetsFile {
    schema_version: u32,
    templates: Vec<MetaWidgetTemplate>,
}

#[derive(Debug, Deserialize)]
struct RawPersistedMetaWidgetsFile {
    schema_version: u32,
    templates: Vec<serde_json::Value>,
}

/// Crash-safe atomic JSON file store rooted at a single data directory.
#[derive(Debug, Clone)]
pub struct HubStore {
    data_dir: PathBuf,
}

impl HubStore {
    /// Open or initialize a [`HubStore`] at `data_dir`, creating the directory with restrictive
    /// permissions (`0700` on Unix) if it does not yet exist.
    pub fn new(data_dir: PathBuf) -> Result<Self, StoreError> {
        ensure_private_dir(&data_dir)?;
        Ok(Self { data_dir })
    }

    /// Resolve a sensible per-user default application data directory for `openplaten-hub`.
    ///
    /// - Windows: `%LOCALAPPDATA%\openplaten` (fallback `%APPDATA%\openplaten`, then `.openplaten`)
    /// - macOS: `$HOME/Library/Application Support/openplaten`
    /// - Linux/other: `$XDG_DATA_HOME/openplaten` or `$HOME/.local/share/openplaten`
    #[must_use]
    pub fn default_data_dir() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Some(dir) = std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .or_else(|| std::env::var_os("APPDATA").filter(|v| !v.is_empty()))
            {
                return PathBuf::from(dir).join("openplaten");
            }
            PathBuf::from(".openplaten")
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("openplaten");
            }
            PathBuf::from(".openplaten")
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(xdg).join("openplaten");
            }
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("openplaten");
            }
            PathBuf::from(".openplaten")
        }
    }

    /// Root data directory path.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Path to `scene.json`.
    #[must_use]
    pub fn scene_path(&self) -> PathBuf {
        self.data_dir.join(SCENE_FILE_NAME)
    }

    /// Path to `<data_dir>/scenes/`.
    #[must_use]
    pub fn scenes_dir(&self) -> PathBuf {
        self.data_dir.join(SCENES_DIR_NAME)
    }

    /// Resolve the on-disk JSON path for `profile_id` (`"default"` -> `scene.json`, others ->
    /// `scenes/<profile_id>.json`).
    pub fn profile_scene_path(&self, profile_id: &str) -> Result<PathBuf, StoreError> {
        validate_profile_id(profile_id)?;
        if profile_id == DEFAULT_PROFILE_ID {
            Ok(self.scene_path())
        } else {
            Ok(self.scenes_dir().join(format!("{profile_id}.json")))
        }
    }

    /// Path to `devices.json`.
    #[must_use]
    pub fn devices_path(&self) -> PathBuf {
        self.data_dir.join(DEVICES_FILE_NAME)
    }

    /// Path to `paired_device_keys.json`.
    #[must_use]
    pub fn paired_device_keys_path(&self) -> PathBuf {
        self.data_dir.join(PAIRED_DEVICE_KEYS_FILE_NAME)
    }

    /// Path to `meta_widgets.json`.
    #[must_use]
    pub fn meta_widgets_path(&self) -> PathBuf {
        self.data_dir.join(META_WIDGETS_FILE_NAME)
    }

    /// Path to `<data_dir>/assets/`.
    #[must_use]
    pub fn assets_dir(&self) -> PathBuf {
        self.data_dir.join(ASSETS_DIR_NAME)
    }

    /// Atomically persist a validated LVGL v9.3 [`EncodedAsset`] blob to
    /// `<data_dir>/assets/<hash16>.lvgl`, enforcing bounded on-disk asset count
    /// (`MAX_PERSISTED_ASSETS = 64`) and total bytes (`MAX_PERSISTED_ASSETS_TOTAL_BYTES = 16 MiB`).
    pub fn save_asset_blob(&self, asset: &EncodedAsset) -> Result<(), StoreError> {
        if asset.data.is_empty() || asset.data.len() > MAX_ENCODED_ASSET_BYTES {
            return Err(StoreError::InvalidAsset(format!(
                "asset byte length {} outside 1..={MAX_ENCODED_ASSET_BYTES}",
                asset.data.len()
            )));
        }
        let header = parse_lvgl_header(&asset.data)
            .map_err(|err| StoreError::InvalidAsset(err.to_string()))?;
        let expected_len = header
            .expected_total_bytes()
            .map_err(|err| StoreError::InvalidAsset(err.to_string()))?;
        if expected_len != asset.data.len() {
            return Err(StoreError::InvalidAsset(
                "asset payload length mismatches LVGL header".to_owned(),
            ));
        }
        let actual_sha: [u8; 32] = Sha256::digest(&asset.data).into();
        if actual_sha != asset.sha256_full || asset.hash16 != actual_sha[..16] {
            return Err(StoreError::InvalidAsset(
                "asset SHA-256 or hash16 mismatch".to_owned(),
            ));
        }

        let dir = self.assets_dir();
        ensure_private_dir(&dir)?;
        let file_name = format!("{}.lvgl", hex::encode(asset.hash16));
        let dest = dir.join(&file_name);
        atomic_write_bytes(&dest, &asset.data)?;
        prune_persisted_assets(&dir, &file_name);
        Ok(())
    }

    /// Load all valid persisted `.lvgl` asset blobs from `<data_dir>/assets/` (newest first,
    /// capped at [`MAX_PERSISTED_ASSETS`] and [`MAX_PERSISTED_ASSETS_TOTAL_BYTES`]), skipping
    /// any corrupt/tampered files safely.
    pub fn load_asset_blobs(&self) -> Result<Vec<EncodedAsset>, StoreError> {
        let dir = self.assets_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut files: Vec<(PathBuf, String, SystemTime, u64)> = Vec::new();
        for entry in fs::read_dir(&dir)?.filter_map(Result::ok) {
            let path = entry.path();
            if !path.is_file()
                || path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_none_or(|e| !e.eq_ignore_ascii_case("lvgl"))
            {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.len() != 32 {
                continue;
            }
            let stem_hex = stem.to_ascii_lowercase();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((path, stem_hex, mtime, meta.len()));
        }

        // Load newest assets first so restarts retain the most recent icons within bounds.
        files.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));

        let mut loaded = Vec::new();
        let mut total_bytes: usize = 0;

        for (path, stem_hex, _, len_hint) in files {
            if loaded.len() >= MAX_PERSISTED_ASSETS {
                break;
            }
            if len_hint == 0 || len_hint > (MAX_ENCODED_ASSET_BYTES as u64) {
                tracing::warn!(path = %path.display(), len = len_hint, "skipping out-of-bounds persisted asset");
                continue;
            }
            let Ok(data) = read_bounded_bytes(&path, MAX_ENCODED_ASSET_BYTES as u64) else {
                tracing::warn!(path = %path.display(), "skipping unreadable persisted asset");
                continue;
            };
            if total_bytes.saturating_add(data.len()) > MAX_PERSISTED_ASSETS_TOTAL_BYTES {
                break;
            }
            let Ok(header) = parse_lvgl_header(&data) else {
                tracing::warn!(path = %path.display(), "skipping persisted asset with invalid LVGL header");
                continue;
            };
            let Ok(cf) = header.color_format() else {
                continue;
            };
            if header.expected_total_bytes().ok() != Some(data.len()) {
                tracing::warn!(path = %path.display(), "skipping truncated/corrupt persisted asset");
                continue;
            }
            let sha256_full: [u8; 32] = Sha256::digest(&data).into();
            let mut hash16 = [0u8; 16];
            hash16.copy_from_slice(&sha256_full[..16]);
            if hex::encode(hash16) != stem_hex {
                tracing::warn!(path = %path.display(), "skipping persisted asset whose filename hash16 mismatches content");
                continue;
            }

            total_bytes += data.len();
            loaded.push(EncodedAsset {
                hash16,
                sha256_full,
                format: AssetFormat::from(cf),
                target: AssetTarget::Flash,
                width: header.w,
                height: header.h,
                data,
            });
        }

        Ok(loaded)
    }

    /// Load and validate `scene.json` if present, returning `Ok(None)` if not yet persisted.
    pub fn load_scene(&self) -> Result<Option<SceneDocument>, StoreError> {
        let path = self.scene_path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = read_bounded_utf8(&path, MAX_STORE_FILE_BYTES)?;
        let doc: SceneDocument = serde_json::from_str(&raw)?;
        doc.validate()?;
        Ok(Some(doc))
    }

    /// Validate and atomically persist `scene` to `scene.json`.
    pub fn save_scene(&self, scene: &SceneDocument) -> Result<(), StoreError> {
        scene.validate()?;
        atomic_write_json(&self.scene_path(), scene)
    }

    /// Load and validate the scene JSON for `profile_id`, returning `Ok(None)` when absent.
    pub fn load_profile_scene(
        &self,
        profile_id: &str,
    ) -> Result<Option<SceneDocument>, StoreError> {
        let path = self.profile_scene_path(profile_id)?;
        if !path.exists() {
            return Ok(None);
        }
        let raw = read_bounded_utf8(&path, MAX_STORE_FILE_BYTES)?;
        let doc: SceneDocument = serde_json::from_str(&raw)?;
        doc.validate()?;
        Ok(Some(doc))
    }

    /// Validate and atomically persist `scene` for `profile_id` (`"default"` writes `scene.json`,
    /// named profiles write `scenes/<profile_id>.json`).
    pub fn save_profile_scene(
        &self,
        profile_id: &str,
        scene: &SceneDocument,
    ) -> Result<(), StoreError> {
        let path = self.profile_scene_path(profile_id)?;
        scene.validate()?;
        if profile_id != DEFAULT_PROFILE_ID {
            ensure_private_dir(&self.scenes_dir())?;
        }
        atomic_write_json(&path, scene)
    }

    /// Delete a non-default named profile file `<data_dir>/scenes/<profile_id>.json`.
    /// Returns `Ok(true)` if the file existed and was removed, `Ok(false)` if absent.
    pub fn delete_profile_scene(&self, profile_id: &str) -> Result<bool, StoreError> {
        validate_profile_id(profile_id)?;
        if profile_id == DEFAULT_PROFILE_ID {
            return Err(StoreError::InvalidProfile(
                "cannot delete the built-in `default` profile".to_owned(),
            ));
        }
        let path = self.scenes_dir().join(format!("{profile_id}.json"));
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    /// Load all valid non-default named profile scenes from `<data_dir>/scenes/*.json`, skipping
    /// invalid filenames, `"default.json"`, or corrupt scene documents with a warning.
    pub fn load_all_profile_scenes(&self) -> Result<BTreeMap<String, SceneDocument>, StoreError> {
        let dir = self.scenes_dir();
        if !dir.exists() {
            return Ok(BTreeMap::new());
        }
        let mut profiles = BTreeMap::new();
        for entry in fs::read_dir(&dir)?.filter_map(Result::ok) {
            let path = entry.path();
            if !path.is_file()
                || path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_none_or(|e| !e.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem == DEFAULT_PROFILE_ID || validate_profile_id(stem).is_err() {
                tracing::warn!(
                    path = %path.display(),
                    "skipping invalid named profile filename"
                );
                continue;
            }
            if profiles.len() >= MAX_PROFILES.saturating_sub(1) {
                tracing::warn!(
                    limit = MAX_PROFILES,
                    "ignoring additional named profiles beyond limit"
                );
                break;
            }
            match self.load_profile_scene(stem) {
                Ok(Some(doc)) => {
                    profiles.insert(stem.to_owned(), doc);
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        profile_id = stem,
                        error = %err,
                        "skipping invalid persisted profile scene"
                    );
                }
            }
        }
        Ok(profiles)
    }

    /// Load persisted paired device metadata from `devices.json` if present.
    pub fn load_paired_devices(&self) -> Result<Option<Vec<PairedDeviceMeta>>, StoreError> {
        let path = self.devices_path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = read_bounded_utf8(&path, MAX_STORE_FILE_BYTES)?;
        let parsed: PersistedDevicesFile = serde_json::from_str(&raw)?;
        if parsed.schema_version != DEVICES_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion(parsed.schema_version));
        }
        Ok(Some(parsed.devices))
    }

    /// Atomically persist non-secret paired device metadata to `devices.json`.
    pub fn save_paired_devices(&self, devices: &[PairedDeviceMeta]) -> Result<(), StoreError> {
        let payload = PersistedDevicesFile {
            schema_version: DEVICES_SCHEMA_VERSION,
            devices: devices.to_vec(),
        };
        atomic_write_json(&self.devices_path(), &payload)
    }

    /// Load dynamically paired device PSKs from `paired_device_keys.json`.
    ///
    /// Returns `Ok(Vec::new())` when `paired_device_keys.json` does not yet exist.
    /// Zeroizes raw file contents and per-entry hex strings immediately after decoding each [`Psk`].
    pub fn load_paired_device_keys(&self) -> Result<Vec<PairedDevice>, StoreError> {
        let path = self.paired_device_keys_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = read_bounded_utf8_zeroizing(&path, MAX_STORE_FILE_BYTES)?;
        let mut parsed: PersistedPairedDeviceKeysFile = serde_json::from_str(&raw)?;
        drop(raw);

        if parsed.schema_version != PAIRED_DEVICE_KEYS_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion(parsed.schema_version));
        }

        let mut devices = Vec::with_capacity(parsed.devices.len());
        for entry in &mut parsed.devices {
            let decode_res = hex::decode(entry.psk_hex.trim());
            entry.psk_hex.zeroize();

            let mut key_bytes = decode_res.map_err(|_| {
                StoreError::InvalidPairedDeviceKey(format!(
                    "device `{}` has malformed hex PSK",
                    entry.device_id
                ))
            })?;

            if !(MIN_PSK_LEN..=MAX_PROVISION_PSK_LEN).contains(&key_bytes.len()) {
                let len = key_bytes.len();
                key_bytes.zeroize();
                return Err(StoreError::InvalidPairedDeviceKey(format!(
                    "device `{}` PSK length {len} outside {MIN_PSK_LEN}..={MAX_PROVISION_PSK_LEN} bytes",
                    entry.device_id
                )));
            }

            let psk = match Psk::new(std::mem::take(&mut key_bytes)) {
                Ok(psk) => psk,
                Err(err) => {
                    key_bytes.zeroize();
                    return Err(StoreError::InvalidPairedDeviceKey(format!(
                        "device `{}` invalid PSK: {err}",
                        entry.device_id
                    )));
                }
            };

            let paired = PairedDevice::new(&entry.device_id, psk, &entry.name).map_err(|err| {
                StoreError::InvalidPairedDeviceKey(format!(
                    "device `{}` invalid metadata: {err}",
                    entry.device_id
                ))
            })?;
            devices.push(paired);
        }

        Ok(devices)
    }

    /// Atomically persist dynamically paired device PSKs to `paired_device_keys.json`
    /// (`0o600` on Unix), zeroizing temporary serialized buffers and hex strings immediately.
    pub fn save_paired_device_keys(&self, devices: &[PairedDevice]) -> Result<(), StoreError> {
        let payload = PersistedPairedDeviceKeysFile {
            schema_version: PAIRED_DEVICE_KEYS_SCHEMA_VERSION,
            devices: devices
                .iter()
                .map(|dev| PersistedPairedDeviceKey {
                    device_id: dev.device_id.clone(),
                    name: dev.name.clone(),
                    psk_hex: hex::encode(dev.psk.as_bytes()),
                })
                .collect(),
        };
        let serialized = Zeroizing::new(serde_json::to_vec_pretty(&payload)?);
        drop(payload);

        if (serialized.len() as u64) > MAX_STORE_FILE_BYTES {
            return Err(StoreError::FileTooLarge {
                path: self.paired_device_keys_path(),
                max: MAX_STORE_FILE_BYTES,
            });
        }
        atomic_write_bytes(&self.paired_device_keys_path(), &serialized)
    }

    /// Load and validate persisted user meta-widget templates from `meta_widgets.json` if present.
    ///
    /// - Individual corrupt/invalid template entries are skipped with a warning so remaining valid
    ///   user templates survive intact.
    /// - If the file itself is unreadable, oversized, unparseable JSON, or carries an unsupported
    ///   `schema_version`, it is quarantined aside to `meta_widgets.json.bad-<unix_secs>` so a
    ///   subsequent `PUT`/`DELETE` never silently overwrites the user's original file.
    pub fn load_meta_widgets(&self) -> Result<Option<Vec<MetaWidgetTemplate>>, StoreError> {
        let path = self.meta_widgets_path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = match read_bounded_utf8(&path, MAX_STORE_FILE_BYTES) {
            Ok(s) => s,
            Err(err) => {
                quarantine_corrupt_file(&path);
                return Err(err);
            }
        };
        let parsed: RawPersistedMetaWidgetsFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(err) => {
                quarantine_corrupt_file(&path);
                return Err(StoreError::Json(err));
            }
        };
        if parsed.schema_version != META_WIDGETS_SCHEMA_VERSION {
            quarantine_corrupt_file(&path);
            return Err(StoreError::UnsupportedSchemaVersion(parsed.schema_version));
        }

        let mut validated = Vec::with_capacity(parsed.templates.len().min(MAX_USER_META_WIDGETS));
        let mut seen = std::collections::HashSet::with_capacity(
            parsed.templates.len().min(MAX_USER_META_WIDGETS),
        );

        for (idx, raw_tpl) in parsed.templates.into_iter().enumerate() {
            if validated.len() >= MAX_USER_META_WIDGETS {
                tracing::warn!(
                    limit = MAX_USER_META_WIDGETS,
                    "ignoring persisted meta-widget templates beyond maximum limit"
                );
                break;
            }
            let mut tpl: MetaWidgetTemplate = match serde_json::from_value(raw_tpl) {
                Ok(t) => t,
                Err(err) => {
                    tracing::warn!(
                        index = idx,
                        error = %err,
                        "skipping corrupt persisted meta-widget template entry"
                    );
                    continue;
                }
            };
            tpl.source = MetaWidgetSource::User;
            tpl.has_builtin_default = is_builtin_meta_widget_id(&tpl.id);
            if let Err(err) = validate_meta_widget_template(&tpl) {
                tracing::warn!(
                    id = %tpl.id,
                    error = %err,
                    "skipping invalid persisted meta-widget template entry"
                );
                continue;
            }
            if !seen.insert(tpl.id.clone()) {
                tracing::warn!(
                    id = %tpl.id,
                    "skipping duplicate persisted meta-widget template entry"
                );
                continue;
            }
            validated.push(tpl);
        }
        Ok(Some(validated))
    }

    /// Validate and atomically persist user meta-widget templates to `meta_widgets.json`,
    /// enforcing the [`MAX_STORE_FILE_BYTES`] (256 KiB) cap before replacing the file.
    pub fn save_meta_widgets(&self, templates: &[MetaWidgetTemplate]) -> Result<(), StoreError> {
        if templates.len() > MAX_USER_META_WIDGETS {
            return Err(StoreError::InvalidMetaWidget(format!(
                "meta-widget template count ({}) exceeds limit ({MAX_USER_META_WIDGETS})",
                templates.len()
            )));
        }
        let mut seen = std::collections::HashSet::with_capacity(templates.len());
        let mut normalized = Vec::with_capacity(templates.len());
        for tpl in templates {
            let mut copy = tpl.clone();
            copy.source = MetaWidgetSource::User;
            copy.has_builtin_default = is_builtin_meta_widget_id(&copy.id);
            validate_meta_widget_template(&copy)
                .map_err(|err| StoreError::InvalidMetaWidget(err.to_string()))?;
            if !seen.insert(copy.id.clone()) {
                return Err(StoreError::InvalidMetaWidget(format!(
                    "duplicate meta-widget id `{}`",
                    copy.id
                )));
            }
            normalized.push(copy);
        }
        let payload = PersistedMetaWidgetsFile {
            schema_version: META_WIDGETS_SCHEMA_VERSION,
            templates: normalized,
        };
        let bytes = serde_json::to_vec_pretty(&payload)?;
        if (bytes.len() as u64) > MAX_STORE_FILE_BYTES {
            return Err(StoreError::FileTooLarge {
                path: self.meta_widgets_path(),
                max: MAX_STORE_FILE_BYTES,
            });
        }
        atomic_write_bytes(&self.meta_widgets_path(), &bytes)
    }
}

fn quarantine_corrupt_file(path: &Path) {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(META_WIDGETS_FILE_NAME);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut dest = parent.join(format!("{file_name}.bad-{unix_secs}"));
    if dest.exists() {
        dest = parent.join(format!("{file_name}.bad-{unix_secs}-{}", Uuid::new_v4()));
    }
    match fs::rename(path, &dest) {
        Ok(()) => {
            tracing::warn!(
                src = %path.display(),
                quarantined = %dest.display(),
                "quarantined corrupt store file to preserve backup"
            );
        }
        Err(err) => {
            tracing::warn!(
                src = %path.display(),
                dest = %dest.display(),
                error = %err,
                "failed to quarantine corrupt store file"
            );
        }
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), std::io::Error> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, StoreError> {
    let file = File::open(path)?;
    if file.metadata()?.len() > max_bytes {
        return Err(StoreError::FileTooLarge {
            path: path.to_path_buf(),
            max: max_bytes,
        });
    }
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(StoreError::FileTooLarge {
            path: path.to_path_buf(),
            max: max_bytes,
        });
    }
    Ok(buf)
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, StoreError> {
    let buf = read_bounded_bytes(path, max_bytes)?;
    String::from_utf8(buf).map_err(|err| {
        StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid UTF-8 in {}: {err}", path.display()),
        ))
    })
}

fn read_bounded_utf8_zeroizing(
    path: &Path,
    max_bytes: u64,
) -> Result<Zeroizing<String>, StoreError> {
    let buf = read_bounded_bytes(path, max_bytes)?;
    match String::from_utf8(buf) {
        Ok(s) => Ok(Zeroizing::new(s)),
        Err(err) => {
            let msg = format!("invalid UTF-8 in {}: {err}", path.display());
            let mut raw = err.into_bytes();
            raw.zeroize();
            Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                msg,
            )))
        }
    }
}

fn prune_persisted_assets(dir: &Path, keep_file_name: &str) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(PathBuf, String, SystemTime, usize)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            if !path.is_file()
                || path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_none_or(|ext| !ext.eq_ignore_ascii_case("lvgl"))
            {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_owned();
            let meta = e.metadata().ok()?;
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            Some((path, name, mtime, len))
        })
        .collect();

    let mut total_bytes: usize = entries
        .iter()
        .fold(0usize, |acc, e| acc.saturating_add(e.3));
    if entries.len() <= MAX_PERSISTED_ASSETS && total_bytes <= MAX_PERSISTED_ASSETS_TOTAL_BYTES {
        return;
    }

    // Oldest first for deterministic disk eviction.
    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = entries.len();
    for (path, name, _, len) in entries {
        if remaining <= MAX_PERSISTED_ASSETS && total_bytes <= MAX_PERSISTED_ASSETS_TOTAL_BYTES {
            break;
        }
        if name == keep_file_name {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt as _;
    use std::thread;
    use std::time::Duration;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const MAX_ATTEMPTS: usize = 5;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    fn to_wide_nul(path: &OsStr) -> Vec<u16> {
        path.encode_wide().chain(std::iter::once(0)).collect()
    }

    let src_w = to_wide_nul(src.as_os_str());
    let dst_w = to_wide_nul(dst.as_os_str());
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;

    for attempt in 0..MAX_ATTEMPTS {
        // SAFETY: `src_w` and `dst_w` are valid NUL-terminated UTF-16 path buffers.
        let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), flags) };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let retryable = matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        );
        if !retryable || attempt + 1 == MAX_ATTEMPTS {
            return Err(err);
        }
        thread::sleep(Duration::from_millis(10 + (attempt as u64) * 5));
    }
    Err(std::io::Error::other(
        "atomic file replacement exhausted retries",
    ))
}

#[cfg(not(windows))]
fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    fs::rename(src, dst)?;
    if let Some(parent) = dst.parent()
        && let Ok(dir_handle) = File::open(parent)
    {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

/// Write raw `bytes` atomically to `dest` via unique same-dir temp file + flush + `sync_all` + replace.
pub fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;

    let base_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.bin");
    let tmp_path = parent.join(format!(".{base_name}.{}.tmp", Uuid::new_v4()));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);

        atomic_replace_file(&tmp_path, dest)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StoreError::Io(err));
    }

    Ok(())
}

/// Write `value` as pretty JSON to a unique temp file in the same directory, flush + `sync_all`,
/// and atomically rename into place at `dest`.
pub fn atomic_write_json<T: Serialize>(dest: &Path, value: &T) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write_bytes(dest, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::default_phase1b_scene;

    #[test]
    fn atomic_scene_and_devices_persistence_roundtrips_without_leftover_tmp_files() {
        let dir =
            std::env::temp_dir().join(format!("openplaten-hub-store-test-{}", Uuid::new_v4()));
        let store = HubStore::new(dir.clone()).expect("init store");

        assert_eq!(store.load_scene().expect("empty scene"), None);
        assert_eq!(store.load_paired_devices().expect("empty devices"), None);

        let mut scene = default_phase1b_scene();
        scene.revision = 4;
        scene.name = "Persisted Custom Deck".to_owned();
        store.save_scene(&scene).expect("save scene v4");

        let loaded = store
            .load_scene()
            .expect("load scene")
            .expect("scene exists");
        assert_eq!(loaded, scene);

        // Overwrite atomically with rev 5
        scene.revision = 5;
        store.save_scene(&scene).expect("save scene v5");
        assert_eq!(
            store.load_scene().expect("reload").expect("some").revision,
            5
        );

        let devices = vec![PairedDeviceMeta {
            device_id: "deck-01".to_owned(),
            name: "Desk Deck".to_owned(),
            scene_profile: Some("7b-studio".to_owned()),
            display_power: DeviceDisplayPowerConfig {
                mode: DisplaySleepMode::DimOnly,
                brightness_pct: 80,
                idle_dim_pct: 15,
                dim_timeout_s: 45,
                blank_timeout_s: 120,
            },
        }];
        store.save_paired_devices(&devices).expect("save devices");
        assert_eq!(
            store.load_paired_devices().expect("load devices"),
            Some(devices)
        );

        // Ensure zero `.tmp` files remain in the directory
        let tmp_count = fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(tmp_count, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_scene_rejects_invalid_scene_without_clobbering_existing_file() {
        let dir = std::env::temp_dir().join(format!("openplaten-hub-store-bad-{}", Uuid::new_v4()));
        let store = HubStore::new(dir.clone()).expect("init store");

        let valid = default_phase1b_scene();
        store.save_scene(&valid).expect("save valid");

        let mut invalid = valid.clone();
        invalid.revision = 0;
        assert!(matches!(
            store.save_scene(&invalid),
            Err(StoreError::InvalidScene(_))
        ));

        // Previous valid scene remains intact
        assert_eq!(store.load_scene().expect("load").expect("present"), valid);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_store_files_and_unsupported_devices_schema_version() {
        let dir =
            std::env::temp_dir().join(format!("openplaten-hub-store-limits-{}", Uuid::new_v4()));
        let store = HubStore::new(dir.clone()).expect("init store");

        // Oversized scene.json (> 256 KiB) must be rejected cleanly
        let huge = vec![b' '; (MAX_STORE_FILE_BYTES as usize) + 128];
        fs::write(store.scene_path(), &huge).expect("write oversized scene");
        assert!(matches!(
            store.load_scene(),
            Err(StoreError::FileTooLarge { .. })
        ));

        // Unsupported schema_version in devices.json must be rejected cleanly
        fs::write(
            store.devices_path(),
            r#"{"schema_version":99,"devices":[]}"#,
        )
        .expect("write bad schema");
        assert!(matches!(
            store.load_paired_devices(),
            Err(StoreError::UnsupportedSchemaVersion(99))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persisted_lvgl_asset_blobs_roundtrip_and_skip_corrupt_files() {
        let dir =
            std::env::temp_dir().join(format!("openplaten-hub-store-assets-{}", Uuid::new_v4()));
        let store = HubStore::new(dir.clone()).expect("init store");

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#38BDF8"/></svg>"##;
        let opts = openplaten_assets::TranscodeOptions::new(
            32,
            32,
            AssetFormat::Rgb565a8,
            AssetTarget::Flash,
        );
        let encoded = openplaten_assets::transcode_svg(svg, opts).expect("transcode");
        store.save_asset_blob(&encoded).expect("save lvgl blob");

        // Plant a corrupt .lvgl file alongside the valid blob
        fs::write(
            store.assets_dir().join(format!("{}.lvgl", "ff".repeat(16))),
            b"not-a-valid-lvgl-asset",
        )
        .expect("write corrupt");

        let reloaded = store.load_asset_blobs().expect("load blobs");
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].hash16, encoded.hash16);
        assert_eq!(reloaded[0].sha256_full, encoded.sha256_full);
        assert_eq!(reloaded[0].data, encoded.data);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_meta_widgets_persistence_roundtrips_and_enforces_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "openplaten-hub-store-metawidgets-{}",
            Uuid::new_v4()
        ));
        let store = HubStore::new(dir.clone()).expect("init store");

        assert_eq!(store.load_meta_widgets().expect("empty"), None);

        let mut custom = crate::meta_widgets::builtin_sys_monitor_template();
        custom.id = "my_custom_dash".to_owned();
        custom.name = "My Custom Dash".to_owned();
        custom.source = MetaWidgetSource::User;
        custom.has_builtin_default = false;

        // Starter overrides (e.g. edited `media_player`) persist cleanly alongside custom templates!
        let mut starter_override = crate::meta_widgets::builtin_media_player_template();
        starter_override.name = "My Media Player".to_owned();
        starter_override.source = MetaWidgetSource::User;
        starter_override.has_builtin_default = true;
        starter_override.revision = 2;

        let pair = vec![custom, starter_override];
        store
            .save_meta_widgets(&pair)
            .expect("save meta_widgets.json");
        let loaded = store
            .load_meta_widgets()
            .expect("load meta_widgets.json")
            .expect("present");
        assert_eq!(loaded, pair);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_meta_widgets_skips_individual_invalid_entries_and_quarantines_corrupt_json() {
        let dir = std::env::temp_dir().join(format!(
            "openplaten-hub-store-metawidgets-quarantine-{}",
            Uuid::new_v4()
        ));
        let store = HubStore::new(dir.clone()).expect("init store");

        // 1. Valid envelope with 1 valid template + 2 corrupt/invalid entries -> keeps valid template!
        let mut valid_tpl = crate::meta_widgets::builtin_sys_monitor_template();
        valid_tpl.id = "good_one".to_owned();
        valid_tpl.name = "Good One".to_owned();
        valid_tpl.source = MetaWidgetSource::User;
        let mixed_json = serde_json::json!({
            "schema_version": 1,
            "templates": [
                valid_tpl,
                { "id": "corrupt_entry", "nodes": "not-an-array" },
                {
                    "id": "bad_font_tpl",
                    "name": "Bad Font",
                    "default_col_span": 1,
                    "default_row_span": 1,
                    "nodes": [{ "kind": "label", "font_size": 99 }]
                }
            ]
        });
        fs::write(
            store.meta_widgets_path(),
            serde_json::to_vec_pretty(&mixed_json).expect("json"),
        )
        .expect("write mixed");

        let loaded = store
            .load_meta_widgets()
            .expect("mixed file loads valid entries")
            .expect("present");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "good_one");

        // 2. Truncated/unparseable JSON file is quarantined to `meta_widgets.json.bad-<unix_secs>`
        fs::write(store.meta_widgets_path(), b"{ truncated corrupt json").expect("write corrupt");
        assert!(matches!(
            store.load_meta_widgets(),
            Err(StoreError::Json(_))
        ));
        assert!(
            !store.meta_widgets_path().exists(),
            "corrupt meta_widgets.json must be moved aside"
        );
        let quarantined_files: Vec<_> = fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("meta_widgets.json.bad-")
            })
            .collect();
        assert_eq!(
            quarantined_files.len(),
            1,
            "expected quarantined backup file meta_widgets.json.bad-<unix_secs>"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_paired_device_keys_persistence_roundtrips_and_validates() {
        let dir = std::env::temp_dir().join(format!(
            "openplaten-hub-store-paired-keys-{}",
            Uuid::new_v4()
        ));
        let store = HubStore::new(dir.clone()).expect("init store");

        // Missing file returns empty Vec cleanly.
        assert_eq!(
            store.load_paired_device_keys().expect("missing keys file"),
            Vec::new()
        );

        let psk1 = Psk::new(vec![0x11u8; 32]).expect("psk1");
        let psk2 = Psk::new(vec![0xABu8; 16]).expect("psk2");
        let devices = vec![
            PairedDevice::new("deck-alpha", psk1, "Alpha Deck").expect("dev1"),
            PairedDevice::new("deck-beta", psk2, "Beta Deck").expect("dev2"),
        ];

        store
            .save_paired_device_keys(&devices)
            .expect("save paired device keys");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(store.paired_device_keys_path())
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "paired_device_keys.json must be 0o600 on Unix");
        }

        let reloaded = store
            .load_paired_device_keys()
            .expect("reload paired device keys");
        assert_eq!(reloaded, devices);

        // Zero leftover `.tmp` files.
        let tmp_count = fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(tmp_count, 0);

        // Unsupported schema version is rejected cleanly.
        fs::write(
            store.paired_device_keys_path(),
            r#"{"schema_version":99,"devices":[]}"#,
        )
        .expect("write bad schema");
        assert!(matches!(
            store.load_paired_device_keys(),
            Err(StoreError::UnsupportedSchemaVersion(99))
        ));

        // Malformed hex PSK is rejected cleanly.
        fs::write(
            store.paired_device_keys_path(),
            r#"{"schema_version":1,"devices":[{"device_id":"bad","name":"Bad","psk_hex":"not-hex"}]}"#,
        )
        .expect("write bad hex");
        assert!(matches!(
            store.load_paired_device_keys(),
            Err(StoreError::InvalidPairedDeviceKey(_))
        ));

        // Out-of-bounds PSK length (< 16 bytes) is rejected cleanly.
        fs::write(
            store.paired_device_keys_path(),
            r#"{"schema_version":1,"devices":[{"device_id":"short","name":"Short","psk_hex":"00112233"}]}"#,
        )
        .expect("write short psk");
        assert!(matches!(
            store.load_paired_device_keys(),
            Err(StoreError::InvalidPairedDeviceKey(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_id_validation_and_persistence_roundtrip() {
        validate_profile_id("default").expect("default valid slug");
        validate_profile_id("7b-studio").expect("alnum + hyphen valid");
        validate_profile_id("desk_left_1").expect("underscore valid");
        assert!(validate_profile_id("").is_err());
        assert!(validate_profile_id("-bad").is_err());
        assert!(validate_profile_id("_bad").is_err());
        assert!(validate_profile_id("Upper").is_err());
        assert!(validate_profile_id("../escape").is_err());
        assert!(validate_profile_id(&"a".repeat(MAX_PROFILE_ID_LEN + 1)).is_err());
        validate_profile_id(&"a".repeat(MAX_PROFILE_ID_LEN)).expect("max len valid");

        let dir =
            std::env::temp_dir().join(format!("openplaten-hub-store-profiles-{}", Uuid::new_v4()));
        let store = HubStore::new(dir.clone()).expect("init store");

        let mut def_scene = default_phase1b_scene();
        def_scene.name = "Default Profile".to_owned();
        store
            .save_profile_scene(DEFAULT_PROFILE_ID, &def_scene)
            .expect("save default");
        assert!(store.scene_path().exists());

        let mut studio = default_phase1b_scene();
        studio.name = "7B Studio".to_owned();
        studio.revision = 2;
        store
            .save_profile_scene("7b-studio", &studio)
            .expect("save studio");
        assert!(store.scenes_dir().join("7b-studio.json").exists());

        // Plant invalid files that must be skipped cleanly
        fs::write(store.scenes_dir().join("BAD.json"), "{}").expect("write bad name");
        fs::write(store.scenes_dir().join("default.json"), "{}").expect("write shadow default");
        fs::write(store.scenes_dir().join("broken.json"), "{oops").expect("write broken");

        let loaded = store.load_all_profile_scenes().expect("load all profiles");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["7b-studio"].name, "7B Studio");
        assert_eq!(loaded["7b-studio"].revision, 2);

        // Cannot delete built-in default
        assert!(matches!(
            store.delete_profile_scene(DEFAULT_PROFILE_ID),
            Err(StoreError::InvalidProfile(_))
        ));
        assert!(
            store
                .delete_profile_scene("7b-studio")
                .expect("delete studio")
        );
        assert!(
            !store
                .delete_profile_scene("7b-studio")
                .expect("delete absent")
        );
        assert!(
            store
                .load_all_profile_scenes()
                .expect("empty after delete")
                .is_empty()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_devices_json_defaults_profile_and_display_power_and_validates_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "openplaten-hub-store-legacy-dev-{}",
            Uuid::new_v4()
        ));
        let store = HubStore::new(dir.clone()).expect("init store");

        // Legacy devices.json without scene_profile or display_power
        fs::write(
            store.devices_path(),
            r#"{"schema_version":1,"devices":[{"device_id":"deck-legacy","name":"Legacy Deck"}]}"#,
        )
        .expect("write legacy devices.json");

        let loaded = store
            .load_paired_devices()
            .expect("load legacy")
            .expect("present");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].scene_profile, None);
        assert_eq!(loaded[0].display_power, DeviceDisplayPowerConfig::default());

        // Bounds validation
        assert!(
            DeviceDisplayPowerConfig {
                brightness_pct: 9,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            DeviceDisplayPowerConfig {
                idle_dim_pct: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            DeviceDisplayPowerConfig {
                dim_timeout_s: 4,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            DeviceDisplayPowerConfig {
                blank_timeout_s: 7201,
                ..Default::default()
            }
            .validate()
            .is_err()
        );

        // Synthetic system deltas contract
        let cfg = DeviceDisplayPowerConfig {
            mode: DisplaySleepMode::AlwaysOn,
            brightness_pct: 75,
            idle_dim_pct: 12,
            dim_timeout_s: 20,
            blank_timeout_s: 90,
        };
        cfg.validate().expect("valid power config");
        let deltas = cfg.to_widget_deltas();
        assert_eq!(deltas.len(), 5);
        assert_eq!(deltas[0].widget_id, "__brightness");
        assert_eq!(deltas[0].value, Some(75));
        assert_eq!(deltas[1].widget_id, "__dim_timeout_s");
        assert_eq!(deltas[1].value, Some(20));
        assert_eq!(deltas[2].widget_id, "__blank_timeout_s");
        assert_eq!(deltas[2].value, Some(90));
        assert_eq!(deltas[3].widget_id, "__idle_dim_pct");
        assert_eq!(deltas[3].value, Some(12));
        assert_eq!(deltas[4].widget_id, "__display_sleep_mode");
        assert_eq!(deltas[4].value, Some(2));

        let _ = fs::remove_dir_all(&dir);
    }
}
