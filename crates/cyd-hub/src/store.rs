//! Atomic JSON persistence for the active [`SceneDocument`] and paired devices metadata
//! (`docs/ARCHITECTURE.md` §5, §7).
//!
//! Every write uses a crash-safe temp-file -> flush -> `sync_all` -> atomic `rename` sequence
//! inside the same directory so a power loss or crash mid-write never corrupts `scene.json`
//! or `devices.json`. Secrets (PSKs, API tokens) are never written to plaintext logs or to
//! `devices.json`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use cyd_assets::{EncodedAsset, parse_lvgl_header};
use cyd_protocol::{AssetFormat, AssetTarget};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::assets::MAX_ENCODED_ASSET_BYTES;
use crate::config::PairedDevice;
use crate::scene::{SceneDocument, SceneError};

/// Filename for the persisted active scene document inside `--data-dir`.
pub const SCENE_FILE_NAME: &str = "scene.json";

/// Filename for the persisted non-secret paired device metadata inside `--data-dir`.
pub const DEVICES_FILE_NAME: &str = "devices.json";

/// Subdirectory under `--data-dir` storing persisted transcoded LVGL v9.3 `.lvgl` asset blobs.
pub const ASSETS_DIR_NAME: &str = "assets";

/// Current on-disk schema version for `devices.json`.
pub const DEVICES_SCHEMA_VERSION: u32 = 1;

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
}

impl From<&PairedDevice> for PairedDeviceMeta {
    fn from(dev: &PairedDevice) -> Self {
        Self {
            device_id: dev.device_id.clone(),
            name: dev.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDevicesFile {
    schema_version: u32,
    devices: Vec<PairedDeviceMeta>,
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

    /// Resolve a sensible per-user default application data directory for `cyd-hub`.
    ///
    /// - Windows: `%LOCALAPPDATA%\cyd-deck` (fallback `%APPDATA%\cyd-deck`, then `.cyd-deck`)
    /// - macOS: `$HOME/Library/Application Support/cyd-deck`
    /// - Linux/other: `$XDG_DATA_HOME/cyd-deck` or `$HOME/.local/share/cyd-deck`
    #[must_use]
    pub fn default_data_dir() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Some(dir) = std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .or_else(|| std::env::var_os("APPDATA").filter(|v| !v.is_empty()))
            {
                return PathBuf::from(dir).join("cyd-deck");
            }
            PathBuf::from(".cyd-deck")
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("cyd-deck");
            }
            PathBuf::from(".cyd-deck")
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(xdg).join("cyd-deck");
            }
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("cyd-deck");
            }
            PathBuf::from(".cyd-deck")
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

    /// Path to `devices.json`.
    #[must_use]
    pub fn devices_path(&self) -> PathBuf {
        self.data_dir.join(DEVICES_FILE_NAME)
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
        let dir = std::env::temp_dir().join(format!("cyd-hub-store-test-{}", Uuid::new_v4()));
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
        let dir = std::env::temp_dir().join(format!("cyd-hub-store-bad-{}", Uuid::new_v4()));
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
        let dir = std::env::temp_dir().join(format!("cyd-hub-store-limits-{}", Uuid::new_v4()));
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
        let dir = std::env::temp_dir().join(format!("cyd-hub-store-assets-{}", Uuid::new_v4()));
        let store = HubStore::new(dir.clone()).expect("init store");

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#38BDF8"/></svg>"##;
        let opts =
            cyd_assets::TranscodeOptions::new(32, 32, AssetFormat::Rgb565a8, AssetTarget::Flash);
        let encoded = cyd_assets::transcode_svg(svg, opts).expect("transcode");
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
}
