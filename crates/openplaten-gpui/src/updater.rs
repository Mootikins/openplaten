//! GitHub Releases updater engine for `OpenPlaten` desktop (`platen`) and ESP32-S3 firmware.
//!
//! Strictly separates outbound HTTPS GitHub release checks/downloads from loopback [`HubClient`]:
//! - Enforces `https://` and an explicit GitHub host allowlist on initial requests and EVERY redirect hop.
//! - Parses `release-manifest.json` (primary) with fallback to asset-name matching + `SHA256SUMS.txt`.
//! - Streams downloads to `<filename>.part` with hard byte caps, verifies cryptographic SHA-256 on
//!   every artifact, removes `.part` on any failure/mismatch, and atomically renames on success.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::flasher::parse_flash_offset;
use crate::hub_client::DeviceSnapshot;

/// Default GitHub repository slug queried for releases.
pub const DEFAULT_UPDATE_REPO: &str = "Mootikins/openplaten";

/// Environment variable overriding [`DEFAULT_UPDATE_REPO`].
pub const ENV_UPDATE_REPO: &str = "PLATEN_UPDATE_REPO";

/// Environment variable opting out of automatic startup and periodic update checks (`1` or `true`).
pub const ENV_UPDATE_DISABLED: &str = "PLATEN_UPDATE_DISABLED";

/// Compiled desktop application version (`CARGO_PKG_VERSION`).
pub const CURRENT_APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Initial delay before the automatic non-blocking startup check.
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(3);

/// Interval between automatic background update checks while the console stays open.
pub const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_hours(6);

/// Maximum permitted size of `release-manifest.json` or GitHub API response metadata (2 MiB).
pub const MAX_METADATA_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum permitted size of `SHA256SUMS.txt` (1 MiB).
pub const MAX_CHECKSUMS_BYTES: u64 = 1024 * 1024;

/// Maximum permitted size of a desktop release archive (128 MiB).
pub const MAX_DESKTOP_ASSET_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum permitted size of a firmware binary or archive (16 MiB).
pub const MAX_FIRMWARE_ASSET_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum number of validated HTTPS redirect hops followed per request.
const MAX_REDIRECT_HOPS: usize = 5;

/// Strict allowlist of HTTPS hosts accepted for GitHub API, release pages, and binary downloads.
pub const ALLOWED_GITHUB_HOSTS: [&str; 4] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "api.github.com",
];

/// Canonical manifest board profile key for the Waveshare ESP32-S3-Touch-LCD-5B (`1024x600`).
pub const BOARD_LCD5B_1024X600: &str = "waveshare-lcd5b-1024x600";

/// Canonical manifest board profile key for the Waveshare ESP32-S3-Touch-LCD-5 (`800x480`).
pub const BOARD_LCD5_800X480: &str = "waveshare-lcd5-800x480";

/// Canonical manifest board profile key for the Waveshare ESP32-S3-Touch-LCD-7B (`1024x600`).
pub const BOARD_LCD7B_1024X600: &str = "waveshare-lcd7b-1024x600";

/// Default app partition flash offset matching `firmware/partitions.csv`.
pub const DEFAULT_FIRMWARE_APP_OFFSET: u32 = 0x20000;

/// Expected manifest asset filename published alongside GitHub Releases.
pub const RELEASE_MANIFEST_FILENAME: &str = "release-manifest.json";

/// Expected fallback checksums filename published alongside GitHub Releases.
pub const SHA256SUMS_FILENAME: &str = "SHA256SUMS.txt";

/// Errors produced by update checks, manifest verification, downloads, or OS handoff helpers.
#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("Invalid GitHub repository slug '{0}': expected owner/repo.")]
    InvalidRepo(String),

    #[error("No GitHub releases published yet — check back after your first v* tag!")]
    NoReleasesYet,

    #[error("{}", format_rate_limit_message(*retry_after_secs))]
    RateLimited { retry_after_secs: Option<u64> },

    #[error("GitHub returned HTTP {status}: {detail}")]
    HttpStatus { status: u16, detail: String },

    #[error("Network request failed: {0}")]
    Network(String),

    #[error("Invalid HTTPS download URL '{0}'.")]
    InvalidUrl(String),

    #[error("Disallowed host '{0}': only official GitHub HTTPS hosts are permitted.")]
    DisallowedHost(String),

    #[error("Too many HTTP redirects while fetching release asset.")]
    TooManyRedirects,

    #[error("Invalid asset filename '{0}'.")]
    InvalidFilename(String),

    #[error("Asset size {actual} bytes exceeds maximum limit of {max} bytes.")]
    SizeLimitExceeded { actual: u64, max: u64 },

    #[error(
        "SHA-256 verification failed (expected {expected}, got {actual}). Partial file removed."
    )]
    HashMismatch { expected: String, actual: String },

    #[error("Invalid SHA-256 digest '{0}': expected 64 hexadecimal characters.")]
    InvalidDigest(String),

    #[error("Missing SHA-256 checksum for release asset '{0}'. Download refused.")]
    MissingChecksum(String),

    #[error("Failed to parse release metadata: {0}")]
    Parse(String),

    #[error("Filesystem error: {0}")]
    Io(String),

    #[error("Unsupported operation on this platform: {0}")]
    UnsupportedPlatform(String),
}

fn format_rate_limit_message(retry_after_secs: Option<u64>) -> String {
    match retry_after_secs {
        Some(secs) if secs >= 60 => {
            let mins = secs.div_ceil(60);
            format!("GitHub API rate limit reached — try again in about {mins} min.")
        }
        Some(secs) if secs > 0 => {
            format!("GitHub API rate limit reached — try again in {secs}s.")
        }
        _ => "GitHub API rate limit reached — try again later.".to_owned(),
    }
}

/// `SemVer` 2.0.0 version representation supporting optional `v` prefix and pre-release precedence.
#[derive(Debug, Clone, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<PreReleaseId>,
}

/// Single dot-separated identifier inside a `SemVer` 2.0.0 pre-release tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreReleaseId {
    Numeric(u128),
    Alphanumeric(String),
}

impl SemVer {
    /// Parse a `SemVer` 2.0.0 string with optional leading `v`/`V` and optional `+build` metadata.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let without_build = without_v
            .split_once('+')
            .map_or(without_v, |(core, _)| core);

        let (core, pre_opt) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };

        let mut core_parts = core.split('.');
        let major = parse_core_number(core_parts.next()?)?;
        let minor = parse_core_number(core_parts.next()?)?;
        let patch = parse_core_number(core_parts.next()?)?;
        if core_parts.next().is_some() {
            return None;
        }

        let mut prerelease = Vec::new();
        if let Some(pre) = pre_opt {
            if pre.is_empty() {
                return None;
            }
            for ident in pre.split('.') {
                if ident.is_empty()
                    || !ident
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if ident.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(num) = ident.parse::<u128>() {
                        prerelease.push(PreReleaseId::Numeric(num));
                    } else {
                        prerelease.push(PreReleaseId::Alphanumeric(ident.to_owned()));
                    }
                } else {
                    prerelease.push(PreReleaseId::Alphanumeric(ident.to_owned()));
                }
            }
        }

        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }
}

fn parse_core_number(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => {
                        compare_prerelease_slices(&self.prerelease, &other.prerelease)
                    }
                },
            )
    }
}

fn compare_prerelease_slices(a: &[PreReleaseId], b: &[PreReleaseId]) -> Ordering {
    for (left, right) in a.iter().zip(b.iter()) {
        let ord = match (left, right) {
            (PreReleaseId::Numeric(x), PreReleaseId::Numeric(y)) => x.cmp(y),
            (PreReleaseId::Numeric(_), PreReleaseId::Alphanumeric(_)) => Ordering::Less,
            (PreReleaseId::Alphanumeric(_), PreReleaseId::Numeric(_)) => Ordering::Greater,
            (PreReleaseId::Alphanumeric(x), PreReleaseId::Alphanumeric(y)) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.prerelease.is_empty() {
            f.write_str("-")?;
            for (i, part) in self.prerelease.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                match part {
                    PreReleaseId::Numeric(n) => write!(f, "{n}")?,
                    PreReleaseId::Alphanumeric(s) => f.write_str(s)?,
                }
            }
        }
        Ok(())
    }
}

/// Primary `release-manifest.json` contract published by CI on GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub tag: String,
    pub version: String,
    pub published_at: Option<String>,
    #[serde(default)]
    pub desktop: BTreeMap<String, DesktopAssetManifest>,
    #[serde(default)]
    pub firmware: BTreeMap<String, FirmwareAssetManifest>,
}

/// Desktop release archive entry inside `release-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopAssetManifest {
    pub asset: String,
    pub sha256: String,
    pub size_bytes: Option<u64>,
}

/// Board firmware release entry inside `release-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareAssetManifest {
    pub version: String,
    pub board: String,
    pub app_asset: String,
    pub app_offset: String,
    pub app_sha256: String,
    pub full_asset: Option<String>,
    pub full_sha256: Option<String>,
}

/// Origin of release checksums used to verify downloadable assets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestSource {
    ManifestJson,
    ChecksumsFallback,
    None,
}

impl ManifestSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ManifestJson => "release-manifest.json",
            Self::ChecksumsFallback => "SHA256SUMS.txt",
            Self::None => "No checksums published",
        }
    }
}

/// Downloadable release asset paired with its verified HTTPS URL and expected SHA-256 hex digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAsset {
    pub name: String,
    pub url: String,
    pub sha256: Option<String>,
    pub size_bytes: Option<u64>,
}

/// Downloadable firmware profile entry resolved from a GitHub Release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFirmwareAsset {
    pub profile_key: String,
    pub version: String,
    pub version_parsed: Option<SemVer>,
    pub board: String,
    pub app: ResolvedAsset,
    pub app_offset: u32,
    pub full: Option<ResolvedAsset>,
}

/// Normalized view of the latest GitHub Release returned by [`fetch_latest_release`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseUpdateInfo {
    pub repo: String,
    pub tag: String,
    pub version: SemVer,
    pub version_raw: String,
    pub published_at: Option<String>,
    pub html_url: String,
    pub body_markdown: String,
    pub manifest_source: ManifestSource,
    pub desktop_assets: BTreeMap<String, ResolvedAsset>,
    pub firmware_assets: BTreeMap<String, ResolvedFirmwareAsset>,
}

/// Per-device firmware update comparison entry for a connected deck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceUpdateEntry {
    pub device_id: String,
    pub name: String,
    pub port_name: Option<String>,
    pub screen_w: Option<u16>,
    pub screen_h: Option<u16>,
    pub board_profile: Option<&'static str>,
    pub board_label: String,
    pub current_fw_version: Option<String>,
    pub latest_fw_version: Option<String>,
    pub update_available: bool,
    pub app_offset: u32,
    pub has_verified_app_asset: bool,
}

/// Combined update evaluation across the desktop app and connected decks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateStatus {
    pub current_app_version: String,
    pub latest_app_version: String,
    pub app_update_available: bool,
    pub firmware_update_available: bool,
    pub outdated_device_ids: Vec<String>,
    pub device_entries: Vec<DeviceUpdateEntry>,
}

impl UpdateStatus {
    /// Returns `true` if either the desktop app or at least one connected deck has an update.
    #[must_use]
    pub const fn any_update_available(&self) -> bool {
        self.app_update_available || self.firmware_update_available
    }
}

#[derive(Debug, Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    published_at: Option<String>,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

/// Returns `true` when automatic update checks are disabled via `PLATEN_UPDATE_DISABLED`.
#[must_use]
pub fn update_disabled() -> bool {
    std::env::var(ENV_UPDATE_DISABLED).is_ok_and(|raw| {
        let v = raw.trim();
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

/// Returns the configured update repository slug (`PLATEN_UPDATE_REPO` or [`DEFAULT_UPDATE_REPO`]).
#[must_use]
pub fn configured_update_repo() -> String {
    std::env::var(ENV_UPDATE_REPO)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_owned())
}

/// Validate a GitHub repository slug strictly as `owner/repo`.
pub fn validate_repo_slug(repo: &str) -> Result<String, UpdateError> {
    let trimmed = repo.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(UpdateError::InvalidRepo(trimmed.to_owned()));
    };
    if name.contains('/') || !is_valid_slug_segment(owner) || !is_valid_slug_segment(name) {
        return Err(UpdateError::InvalidRepo(trimmed.to_owned()));
    }
    Ok(format!("{owner}/{name}"))
}

fn is_valid_slug_segment(seg: &str) -> bool {
    !seg.is_empty()
        && !seg.contains("..")
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Platform key matching `release-manifest.json`'s `desktop` map for the current build target.
#[must_use]
pub const fn current_platform_key() -> &'static str {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "windows-x86_64"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "windows-aarch64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux-x86_64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "macos-x86_64"
    } else {
        "unknown"
    }
}

/// Map reported deck display dimensions to a canonical manifest firmware board profile key.
#[must_use]
pub const fn detect_board_profile(
    screen_w: Option<u16>,
    screen_h: Option<u16>,
) -> Option<&'static str> {
    match (screen_w, screen_h) {
        (Some(1024), Some(600)) | (Some(600), Some(1024)) => Some(BOARD_LCD5B_1024X600),
        (Some(800), Some(480)) | (Some(480), Some(800)) => Some(BOARD_LCD5_800X480),
        _ => None,
    }
}

/// Human-friendly display label for a firmware board profile key.
#[must_use]
pub fn board_profile_label(
    profile: Option<&str>,
    screen_w: Option<u16>,
    screen_h: Option<u16>,
) -> String {
    match profile {
        Some(BOARD_LCD5B_1024X600) => "LCD-5B 1024×600".to_owned(),
        Some(BOARD_LCD5_800X480) => "LCD-5 800×480".to_owned(),
        Some(BOARD_LCD7B_1024X600) => "LCD-7B 1024×600".to_owned(),
        Some(other) => other.to_owned(),
        None => match (screen_w, screen_h) {
            (Some(w), Some(h)) => format!("Unknown ({w}×{h})"),
            _ => "Unknown board".to_owned(),
        },
    }
}

/// Strictly validate that `raw_url` uses `https://`, default HTTPS port, no userinfo, and an
/// allowed GitHub host from [`ALLOWED_GITHUB_HOSTS`].
pub fn validate_github_download_url(raw_url: &str) -> Result<(), UpdateError> {
    let url = raw_url.trim();
    if url.is_empty()
        || url
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
    {
        return Err(UpdateError::InvalidUrl(url.to_owned()));
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(UpdateError::InvalidUrl(url.to_owned()));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(UpdateError::InvalidUrl(url.to_owned()));
    }

    let host = if let Some((h, port)) = authority.split_once(':') {
        if port != "443" {
            return Err(UpdateError::InvalidUrl(url.to_owned()));
        }
        h
    } else {
        authority
    };

    let host_lower = host.to_ascii_lowercase();
    if host_lower.is_empty()
        || !ALLOWED_GITHUB_HOSTS
            .iter()
            .any(|allowed| *allowed == host_lower)
    {
        return Err(UpdateError::DisallowedHost(host_lower));
    }

    Ok(())
}

/// Validate that a download destination filename contains no path separators or traversal.
pub fn validate_asset_filename(name: &str) -> Result<(), UpdateError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(UpdateError::InvalidFilename(name.to_owned()));
    }
    Ok(())
}

/// Normalize and validate a 64-character hexadecimal SHA-256 digest string.
pub fn normalize_sha256_hex(raw: &str) -> Result<String, UpdateError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidDigest(trimmed.to_owned()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Parse a `SHA256SUMS.txt` file into a map of `filename -> lowercase sha256 hex`.
#[must_use]
pub fn parse_sha256sums(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hash_raw) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let Ok(hash) = normalize_sha256_hex(hash_raw) else {
            continue;
        };
        let name = name_raw
            .trim()
            .strip_prefix('*')
            .unwrap_or_else(|| name_raw.trim())
            .strip_prefix("./")
            .unwrap_or_else(|| {
                let t = name_raw.trim();
                t.strip_prefix('*').unwrap_or(t)
            })
            .trim();
        if validate_asset_filename(name).is_ok() {
            map.insert(name.to_owned(), hash);
        }
    }
    map
}

/// Parse a `release-manifest.json` payload strictly into [`ReleaseManifest`].
pub fn parse_release_manifest(json_bytes: &[u8]) -> Result<ReleaseManifest, UpdateError> {
    let manifest: ReleaseManifest =
        serde_json::from_slice(json_bytes).map_err(|err| UpdateError::Parse(err.to_string()))?;
    if manifest.schema_version != 1 {
        return Err(UpdateError::Parse(format!(
            "Unsupported release manifest schema_version {}",
            manifest.schema_version
        )));
    }
    Ok(manifest)
}

fn build_https_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_recv_body(Some(Duration::from_secs(120)))
        .build();
    config.new_agent()
}

fn get_validated_https(
    agent: &ureq::Agent,
    initial_url: &str,
    accept: &str,
) -> Result<ureq::http::Response<ureq::Body>, UpdateError> {
    let user_agent = format!("openplaten-gui/{CURRENT_APP_VERSION}");
    let mut current_url = initial_url.to_owned();

    for _ in 0..=MAX_REDIRECT_HOPS {
        validate_github_download_url(&current_url)?;
        let response = agent
            .get(&current_url)
            .header("User-Agent", &user_agent)
            .header("Accept", accept)
            .call()
            .map_err(|err| UpdateError::Network(err.to_string()))?;

        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| UpdateError::HttpStatus {
                    status,
                    detail: "Redirect response missing Location header.".to_owned(),
                })?;
            validate_github_download_url(location)?;
            location.clone_into(&mut current_url);
            continue;
        }
        return Ok(response);
    }

    Err(UpdateError::TooManyRedirects)
}

fn read_bounded_bytes(
    response: &mut ureq::http::Response<ureq::Body>,
    max_bytes: u64,
) -> Result<Vec<u8>, UpdateError> {
    if let Some(len) = response.body_mut().content_length()
        && len > max_bytes
    {
        return Err(UpdateError::SizeLimitExceeded {
            actual: len,
            max: max_bytes,
        });
    }
    response
        .body_mut()
        .with_config()
        .limit(max_bytes)
        .read_to_vec()
        .map_err(|err| UpdateError::Network(err.to_string()))
}

fn parse_retry_after_header(response: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Fetch and normalize the latest GitHub Release for `repo`, parsing `release-manifest.json`
/// if present and falling back to asset-name matching + `SHA256SUMS.txt`.
pub fn fetch_latest_release(repo: &str) -> Result<ReleaseUpdateInfo, UpdateError> {
    let valid_repo = validate_repo_slug(repo)?;
    let api_url = format!("https://api.github.com/repos/{valid_repo}/releases/latest");
    let agent = build_https_agent();

    let mut response = get_validated_https(&agent, &api_url, "application/vnd.github+json")?;
    let status = response.status().as_u16();
    match status {
        200 => {}
        404 => return Err(UpdateError::NoReleasesYet),
        403 | 429 => {
            return Err(UpdateError::RateLimited {
                retry_after_secs: parse_retry_after_header(&response),
            });
        }
        other => {
            let body = read_bounded_bytes(&mut response, 8192).unwrap_or_default();
            let detail = String::from_utf8_lossy(&body)
                .chars()
                .take(200)
                .collect::<String>();
            return Err(UpdateError::HttpStatus {
                status: other,
                detail: if detail.trim().is_empty() {
                    "Unexpected response".to_owned()
                } else {
                    detail
                },
            });
        }
    }

    let raw_bytes = read_bounded_bytes(&mut response, MAX_METADATA_BYTES)?;
    let gh: GithubReleaseResponse =
        serde_json::from_slice(&raw_bytes).map_err(|err| UpdateError::Parse(err.to_string()))?;

    let assets_by_name: BTreeMap<String, &GithubReleaseAsset> =
        gh.assets.iter().map(|a| (a.name.clone(), a)).collect();

    // Primary: release-manifest.json
    let manifest = if let Some(asset) = assets_by_name.get(RELEASE_MANIFEST_FILENAME) {
        let mut m_resp =
            get_validated_https(&agent, &asset.browser_download_url, "application/json")?;
        if m_resp.status().as_u16() == 200 {
            let m_bytes = read_bounded_bytes(&mut m_resp, MAX_METADATA_BYTES)?;
            parse_release_manifest(&m_bytes).ok()
        } else {
            None
        }
    } else {
        None
    };

    // Fallback: SHA256SUMS.txt
    let checksums = if manifest.is_none()
        && let Some(asset) = assets_by_name.get(SHA256SUMS_FILENAME)
    {
        let mut c_resp = get_validated_https(&agent, &asset.browser_download_url, "text/plain")?;
        if c_resp.status().as_u16() == 200 {
            let c_bytes = read_bounded_bytes(&mut c_resp, MAX_CHECKSUMS_BYTES)?;
            String::from_utf8(c_bytes)
                .ok()
                .map(|s| parse_sha256sums(&s))
        } else {
            None
        }
    } else {
        None
    };

    build_release_info(
        &valid_repo,
        &gh,
        &assets_by_name,
        manifest.as_ref(),
        checksums.as_ref(),
    )
}

fn resolve_assets_from_manifest(
    manifest: &ReleaseManifest,
    assets_by_name: &BTreeMap<String, &GithubReleaseAsset>,
) -> (
    BTreeMap<String, ResolvedAsset>,
    BTreeMap<String, ResolvedFirmwareAsset>,
) {
    let mut desktop_assets = BTreeMap::new();
    let mut firmware_assets = BTreeMap::new();

    for (platform_key, entry) in &manifest.desktop {
        if let Some(gh_asset) = assets_by_name.get(&entry.asset) {
            let sha = normalize_sha256_hex(&entry.sha256).ok();
            desktop_assets.insert(
                platform_key.clone(),
                ResolvedAsset {
                    name: gh_asset.name.clone(),
                    url: gh_asset.browser_download_url.clone(),
                    sha256: sha,
                    size_bytes: entry.size_bytes.or(gh_asset.size),
                },
            );
        }
    }
    for (profile_key, entry) in &manifest.firmware {
        if let Some(app_gh) = assets_by_name.get(&entry.app_asset) {
            let app_offset =
                parse_flash_offset(&entry.app_offset).unwrap_or(DEFAULT_FIRMWARE_APP_OFFSET);
            let full = entry.full_asset.as_deref().and_then(|full_name| {
                let full_gh = assets_by_name.get(full_name)?;
                let full_sha = entry
                    .full_sha256
                    .as_deref()
                    .and_then(|s| normalize_sha256_hex(s).ok());
                Some(ResolvedAsset {
                    name: full_gh.name.clone(),
                    url: full_gh.browser_download_url.clone(),
                    sha256: full_sha,
                    size_bytes: full_gh.size,
                })
            });
            firmware_assets.insert(
                profile_key.clone(),
                ResolvedFirmwareAsset {
                    profile_key: profile_key.clone(),
                    version: entry.version.clone(),
                    version_parsed: SemVer::parse(&entry.version),
                    board: entry.board.clone(),
                    app: ResolvedAsset {
                        name: app_gh.name.clone(),
                        url: app_gh.browser_download_url.clone(),
                        sha256: normalize_sha256_hex(&entry.app_sha256).ok(),
                        size_bytes: app_gh.size,
                    },
                    app_offset,
                    full,
                },
            );
        }
    }

    (desktop_assets, firmware_assets)
}

fn resolve_assets_from_fallback(
    version_raw: &str,
    version: &SemVer,
    assets_by_name: &BTreeMap<String, &GithubReleaseAsset>,
    checksums: Option<&BTreeMap<String, String>>,
) -> (
    BTreeMap<String, ResolvedAsset>,
    BTreeMap<String, ResolvedFirmwareAsset>,
) {
    let mut desktop_assets = BTreeMap::new();
    let mut firmware_assets = BTreeMap::new();
    let lookup_sha = |name: &str| checksums.and_then(|m| m.get(name).cloned());

    let desktop_patterns = [
        ("windows-x86_64", "openplaten-windows-x86_64.zip"),
        ("linux-x86_64", "openplaten-linux-x86_64.tar.gz"),
        ("macos-aarch64", "openplaten-macos-aarch64.tar.gz"),
    ];
    for (platform_key, asset_name) in desktop_patterns {
        if let Some(gh_asset) = assets_by_name.get(asset_name) {
            desktop_assets.insert(
                platform_key.to_owned(),
                ResolvedAsset {
                    name: gh_asset.name.clone(),
                    url: gh_asset.browser_download_url.clone(),
                    sha256: lookup_sha(&gh_asset.name),
                    size_bytes: gh_asset.size,
                },
            );
        }
    }

    let fw_patterns = [
        (
            BOARD_LCD5B_1024X600,
            "waveshare_lcd5b_1024x600",
            "openplaten-fw-lcd5b-1024x600-app.bin",
            "openplaten-fw-lcd5b-1024x600-full.zip",
        ),
        (
            BOARD_LCD5_800X480,
            "waveshare_lcd5_r12",
            "openplaten-fw-lcd5-800x480-app.bin",
            "openplaten-fw-lcd5-800x480-full.zip",
        ),
        (
            BOARD_LCD7B_1024X600,
            "waveshare_lcd7b_1024x600",
            "openplaten-fw-lcd7b-1024x600-app.bin",
            "openplaten-fw-lcd7b-1024x600-full.zip",
        ),
    ];
    for (profile_key, board, app_name, full_name) in fw_patterns {
        if let Some(app_gh) = assets_by_name.get(app_name) {
            let full = assets_by_name.get(full_name).map(|full_gh| ResolvedAsset {
                name: full_gh.name.clone(),
                url: full_gh.browser_download_url.clone(),
                sha256: lookup_sha(&full_gh.name),
                size_bytes: full_gh.size,
            });
            firmware_assets.insert(
                profile_key.to_owned(),
                ResolvedFirmwareAsset {
                    profile_key: profile_key.to_owned(),
                    version: version_raw.to_owned(),
                    version_parsed: Some(version.clone()),
                    board: board.to_owned(),
                    app: ResolvedAsset {
                        name: app_gh.name.clone(),
                        url: app_gh.browser_download_url.clone(),
                        sha256: lookup_sha(&app_gh.name),
                        size_bytes: app_gh.size,
                    },
                    app_offset: DEFAULT_FIRMWARE_APP_OFFSET,
                    full,
                },
            );
        }
    }

    (desktop_assets, firmware_assets)
}

fn build_release_info(
    repo: &str,
    gh: &GithubReleaseResponse,
    assets_by_name: &BTreeMap<String, &GithubReleaseAsset>,
    manifest: Option<&ReleaseManifest>,
    checksums: Option<&BTreeMap<String, String>>,
) -> Result<ReleaseUpdateInfo, UpdateError> {
    let version_raw = manifest.map_or_else(
        || gh.tag_name.trim_start_matches(['v', 'V']).to_owned(),
        |m| m.version.clone(),
    );
    let version = SemVer::parse(&version_raw)
        .or_else(|| SemVer::parse(&gh.tag_name))
        .ok_or_else(|| UpdateError::Parse(format!("Invalid release version '{version_raw}'.")))?;

    let (manifest_source, desktop_assets, firmware_assets) = if let Some(m) = manifest {
        let (desktop, firmware) = resolve_assets_from_manifest(m, assets_by_name);
        (ManifestSource::ManifestJson, desktop, firmware)
    } else {
        let source = if checksums.is_some() {
            ManifestSource::ChecksumsFallback
        } else {
            ManifestSource::None
        };
        let (desktop, firmware) =
            resolve_assets_from_fallback(&version_raw, &version, assets_by_name, checksums);
        (source, desktop, firmware)
    };

    Ok(ReleaseUpdateInfo {
        repo: repo.to_owned(),
        tag: manifest.map_or_else(|| gh.tag_name.clone(), |m| m.tag.clone()),
        version,
        version_raw,
        published_at: manifest
            .and_then(|m| m.published_at.clone())
            .or_else(|| gh.published_at.clone()),
        html_url: gh.html_url.clone(),
        body_markdown: gh.body.clone().unwrap_or_default(),
        manifest_source,
        desktop_assets,
        firmware_assets,
    })
}

/// Compare the running desktop version and connected decks against `release`.
#[must_use]
pub fn evaluate_update_status(
    current_app_version: &str,
    connected_devices: &[DeviceSnapshot],
    release: &ReleaseUpdateInfo,
) -> UpdateStatus {
    let app_update_available =
        SemVer::parse(current_app_version).is_some_and(|current| release.version > current);

    let mut outdated_device_ids = Vec::new();
    let mut device_entries = Vec::new();

    for dev in connected_devices.iter().filter(|d| d.connected) {
        let profile = detect_board_profile(dev.screen_w, dev.screen_h);
        let board_label = board_profile_label(profile, dev.screen_w, dev.screen_h);
        let fw_entry = profile.and_then(|key| release.firmware_assets.get(key));

        let update_available = match (dev.fw_version.as_deref(), fw_entry) {
            (Some(cur_raw), Some(fw)) => {
                if let (Some(cur), Some(latest)) =
                    (SemVer::parse(cur_raw), fw.version_parsed.as_ref())
                {
                    *latest > cur
                } else {
                    false
                }
            }
            _ => false,
        };

        if update_available {
            outdated_device_ids.push(dev.device_id.clone());
        }

        device_entries.push(DeviceUpdateEntry {
            device_id: dev.device_id.clone(),
            name: dev.name.clone(),
            port_name: dev.port_name.clone(),
            screen_w: dev.screen_w,
            screen_h: dev.screen_h,
            board_profile: profile,
            board_label,
            current_fw_version: dev.fw_version.clone(),
            latest_fw_version: fw_entry.map(|f| f.version.clone()),
            update_available,
            app_offset: fw_entry.map_or(DEFAULT_FIRMWARE_APP_OFFSET, |f| f.app_offset),
            has_verified_app_asset: fw_entry.is_some_and(|f| f.app.sha256.is_some()),
        });
    }

    UpdateStatus {
        current_app_version: current_app_version.to_owned(),
        latest_app_version: release.version_raw.clone(),
        app_update_available,
        firmware_update_available: !outdated_device_ids.is_empty(),
        outdated_device_ids,
        device_entries,
    }
}

/// Sanitize a release tag into a safe single directory component.
pub fn sanitize_tag_dir_name(tag: &str) -> Result<String, UpdateError> {
    let trimmed = tag.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(UpdateError::InvalidFilename(tag.to_owned()));
    }
    Ok(trimmed.to_owned())
}

/// Return the per-OS download cache directory for `tag`.
///
/// - Windows: `%LOCALAPPDATA%\openplaten\downloads\<tag>\`
/// - macOS: `~/Library/Application Support/openplaten/downloads/<tag>/`
/// - Linux: `$XDG_DATA_HOME/openplaten/downloads/<tag>/` (or `~/.local/share/openplaten/downloads/<tag>/`)
pub fn default_download_dir(tag: &str) -> Result<PathBuf, UpdateError> {
    let safe_tag = sanitize_tag_dir_name(tag)?;
    let base = if cfg!(target_os = "windows") {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join("AppData").join("Local"))
            })
            .ok_or_else(|| UpdateError::Io("LOCALAPPDATA is not set.".to_owned()))?
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(|p| PathBuf::from(p).join("Library").join("Application Support"))
            .ok_or_else(|| UpdateError::Io("HOME is not set.".to_owned()))?
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local").join("share"))
            })
            .ok_or_else(|| UpdateError::Io("Neither XDG_DATA_HOME nor HOME is set.".to_owned()))?
    };

    Ok(base.join("openplaten").join("downloads").join(safe_tag))
}

/// Download `url` into `<dest_dir>/<filename>`, streaming through `<filename>.part`, enforcing
/// `max_bytes`, validating SHA-256 against `expected_sha256`, and atomically renaming on success.
pub fn download_verified_asset<F>(
    url: &str,
    expected_sha256: &str,
    dest_dir: &Path,
    filename: &str,
    max_bytes: u64,
    on_progress: F,
) -> Result<PathBuf, UpdateError>
where
    F: FnMut(u64, Option<u64>),
{
    validate_github_download_url(url)?;
    validate_asset_filename(filename)?;
    let expected = normalize_sha256_hex(expected_sha256)?;

    let agent = build_https_agent();
    let mut response = get_validated_https(&agent, url, "application/octet-stream")?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(UpdateError::HttpStatus {
            status,
            detail: format!("Failed to download '{filename}'."),
        });
    }

    let content_len = response.body_mut().content_length();
    if let Some(len) = content_len
        && len > max_bytes
    {
        return Err(UpdateError::SizeLimitExceeded {
            actual: len,
            max: max_bytes,
        });
    }

    let mut reader = response.into_body().into_reader();
    stream_and_verify_reader(
        &mut reader,
        &expected,
        dest_dir,
        filename,
        max_bytes,
        content_len,
        on_progress,
    )
}

/// Stream bytes from `reader` into `<dest_dir>/<filename>.part`, verify SHA-256 and `max_bytes`,
/// delete `.part` on any error or mismatch, and atomically rename to `<dest_dir>/<filename>`.
pub fn stream_and_verify_reader<R, F>(
    reader: &mut R,
    expected_sha256: &str,
    dest_dir: &Path,
    filename: &str,
    max_bytes: u64,
    total_hint: Option<u64>,
    mut on_progress: F,
) -> Result<PathBuf, UpdateError>
where
    R: Read,
    F: FnMut(u64, Option<u64>),
{
    validate_asset_filename(filename)?;
    let expected = normalize_sha256_hex(expected_sha256)?;

    fs::create_dir_all(dest_dir).map_err(|err| UpdateError::Io(err.to_string()))?;
    let final_path = dest_dir.join(filename);
    let part_path = dest_dir.join(format!("{filename}.part"));

    let write_res: Result<(u64, String), UpdateError> = (|| {
        let mut file = File::create(&part_path).map_err(|err| UpdateError::Io(err.to_string()))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 32 * 1024];
        let mut total_written: u64 = 0;

        loop {
            let n = reader.read(&mut buf).map_err(|err| {
                if err.kind() == io::ErrorKind::Interrupted {
                    UpdateError::Network("Download interrupted.".to_owned())
                } else {
                    UpdateError::Network(err.to_string())
                }
            })?;
            if n == 0 {
                break;
            }
            total_written = total_written.saturating_add(n as u64);
            if total_written > max_bytes {
                return Err(UpdateError::SizeLimitExceeded {
                    actual: total_written,
                    max: max_bytes,
                });
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])
                .map_err(|err| UpdateError::Io(err.to_string()))?;
            on_progress(total_written, total_hint);
        }

        file.flush()
            .map_err(|err| UpdateError::Io(err.to_string()))?;
        drop(file);

        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            return Err(UpdateError::HashMismatch { expected, actual });
        }

        Ok((total_written, actual))
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    if let Err(err) = fs::rename(&part_path, &final_path) {
        let _ = fs::remove_file(&part_path);
        return Err(UpdateError::Io(format!(
            "Failed to finalize '{}': {err}",
            final_path.display()
        )));
    }

    Ok(final_path)
}

/// Format a byte count compactly (`1.4 MB`, `642 KB`, `512 B`).
#[must_use]
pub fn format_size_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Open a downloaded file or directory in the native OS file manager.
pub fn open_path_in_os_explorer(path: &Path) -> Result<(), UpdateError> {
    if !path.exists() {
        return Err(UpdateError::Io(format!(
            "Path does not exist: '{}'",
            path.display()
        )));
    }

    if cfg!(target_os = "windows") {
        let mut cmd = Command::new("explorer.exe");
        if path.is_file() {
            cmd.arg(format!("/select,{}", path.display()));
        } else {
            cmd.arg(path);
        }
        cmd.spawn()
            .map_err(|err| UpdateError::Io(format!("Failed to launch explorer.exe: {err}")))?;
        Ok(())
    } else if cfg!(target_os = "macos") {
        let mut cmd = Command::new("open");
        if path.is_file() {
            cmd.arg("-R");
        }
        cmd.arg(path);
        cmd.spawn()
            .map_err(|err| UpdateError::Io(format!("Failed to launch open: {err}")))?;
        Ok(())
    } else {
        let dir = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|err| UpdateError::Io(format!("Failed to launch xdg-open: {err}")))?;
        Ok(())
    }
}

/// Open a validated GitHub HTTPS URL in the user's default web browser.
pub fn open_url_in_os_browser(url: &str) -> Result<(), UpdateError> {
    validate_github_download_url(url)?;

    if cfg!(target_os = "windows") {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url.trim()])
            .spawn()
            .map_err(|err| UpdateError::Io(format!("Failed to open browser: {err}")))?;
        Ok(())
    } else if cfg!(target_os = "macos") {
        Command::new("open")
            .arg(url.trim())
            .spawn()
            .map_err(|err| UpdateError::Io(format!("Failed to open browser: {err}")))?;
        Ok(())
    } else {
        Command::new("xdg-open")
            .arg(url.trim())
            .spawn()
            .map_err(|err| UpdateError::Io(format!("Failed to open browser: {err}")))?;
        Ok(())
    }
}

fn escape_ps_single_quoted(raw: &str) -> String {
    raw.replace('\'', "''")
}

/// Write a safe staged PowerShell swap helper script next to a verified Windows desktop `.zip`.
///
/// The generated script waits for the running `platen.exe` process to exit, extracts the archive
/// to a temporary sibling folder, backs up the existing executable to `<exe>.bak`, copies the
/// updated files into place, and relaunches `platen.exe`.
pub fn stage_windows_desktop_update(
    zip_path: &Path,
    target_exe: &Path,
) -> Result<PathBuf, UpdateError> {
    if !cfg!(target_os = "windows") {
        return Err(UpdateError::UnsupportedPlatform(
            "Staged desktop swap helper is Windows-only.".to_owned(),
        ));
    }
    if !zip_path.is_file() {
        return Err(UpdateError::Io(format!(
            "Downloaded archive not found: '{}'",
            zip_path.display()
        )));
    }
    let is_zip = zip_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip {
        return Err(UpdateError::Io(format!(
            "Expected a .zip desktop archive, got '{}'",
            zip_path.display()
        )));
    }
    let install_dir = target_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| UpdateError::Io("Could not resolve executable directory.".to_owned()))?;
    let zip_dir = zip_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| UpdateError::Io("Could not resolve archive directory.".to_owned()))?;

    let script_path = zip_dir.join("apply-openplaten-update.ps1");
    let zip_esc = escape_ps_single_quoted(&zip_path.display().to_string());
    let exe_esc = escape_ps_single_quoted(&target_exe.display().to_string());
    let install_esc = escape_ps_single_quoted(&install_dir.display().to_string());
    let stage_esc = escape_ps_single_quoted(&zip_dir.join("_stage_extract").display().to_string());

    let script = format!(
        r#"param([int]$WaitPid = 0)
$ErrorActionPreference = 'Stop'
$zipPath = '{zip_esc}'
$targetExe = '{exe_esc}'
$installDir = '{install_esc}'
$stageDir = '{stage_esc}'

if ($WaitPid -gt 0) {{
    for ($i = 0; $i -lt 60; $i++) {{
        if (-not (Get-Process -Id $WaitPid -ErrorAction SilentlyContinue)) {{
            break
        }}
        Start-Sleep -Milliseconds 500
    }}
}}

if (Test-Path -LiteralPath $stageDir) {{
    Remove-Item -LiteralPath $stageDir -Recurse -Force
}}
Expand-Archive -LiteralPath $zipPath -DestinationPath $stageDir -Force

$newExe = Get-ChildItem -LiteralPath $stageDir -Filter 'platen.exe' -Recurse -File | Select-Object -First 1
if (-not $newExe) {{
    throw "Archive did not contain platen.exe"
}}

$backupExe = "$targetExe.bak"
if (Test-Path -LiteralPath $targetExe) {{
    Copy-Item -LiteralPath $targetExe -Destination $backupExe -Force
}}

$sourceDir = $newExe.Directory.FullName
Copy-Item -Path (Join-Path $sourceDir '*') -Destination $installDir -Recurse -Force
Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
Start-Process -FilePath $targetExe
"#
    );

    fs::write(&script_path, script).map_err(|err| UpdateError::Io(err.to_string()))?;
    Ok(script_path)
}

/// Launch a previously staged Windows update helper script detached, passing the current PID.
pub fn launch_staged_windows_update(script_path: &Path) -> Result<(), UpdateError> {
    if !cfg!(target_os = "windows") {
        return Err(UpdateError::UnsupportedPlatform(
            "Staged desktop swap helper is Windows-only.".to_owned(),
        ));
    }
    if !script_path.is_file() {
        return Err(UpdateError::Io(format!(
            "Update helper script not found: '{}'",
            script_path.display()
        )));
    }
    let pid = std::process::id().to_string();
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script_path.to_string_lossy(),
            "-WaitPid",
            &pid,
        ])
        .spawn()
        .map_err(|err| UpdateError::Io(format!("Failed to launch update helper: {err}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_client::LatencyStats;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "openplaten_updater_test_{}_{}_{}",
                std::process::id(),
                label,
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_device(
        id: &str,
        connected: bool,
        fw: Option<&str>,
        w: u16,
        h: u16,
    ) -> DeviceSnapshot {
        DeviceSnapshot {
            device_id: id.to_owned(),
            name: id.to_owned(),
            connected,
            session_id: connected.then_some(1),
            transport: None,
            port_name: Some("COM9".to_owned()),
            fw_version: fw.map(str::to_owned),
            screen_w: Some(w),
            screen_h: Some(h),
            applied_scene_rev: None,
            scene_profile: "default".to_owned(),
            display_power: crate::hub_client::DeviceDisplayPowerConfig::default(),
            serial_released: false,
            latest_telemetry: None,
            latency: LatencyStats::default(),
            framing_errors: 0,
            protocol_errors: 0,
            events_processed: 0,
            events_deduplicated: 0,
        }
    }

    #[test]
    fn semver_parsing_and_comparison_follow_semver_2_0() {
        let stable = SemVer::parse("0.2.0").expect("parse 0.2.0");
        let v_stable = SemVer::parse("v0.2.0").expect("parse v0.2.0");
        let pre = SemVer::parse("0.2.0-phase23").expect("parse 0.2.0-phase23");
        let v_higher = SemVer::parse("v0.3.0").expect("parse v0.3.0");
        let lower = SemVer::parse("0.2.9").expect("parse 0.2.9");
        let alpha2 = SemVer::parse("0.2.0-alpha.2").expect("parse alpha.2");
        let alpha10 = SemVer::parse("0.2.0-alpha.10").expect("parse alpha.10");

        assert_eq!(stable, v_stable);
        assert!(stable > pre);
        assert!(v_higher > lower);
        assert!(alpha10 > alpha2);
        assert_eq!(
            SemVer::parse("1.2.3+build.42"),
            SemVer::parse("v1.2.3+other")
        );
        assert!(SemVer::parse("not-a-version").is_none());
        assert!(SemVer::parse("1.2").is_none());
        assert!(SemVer::parse("1.2.3-").is_none());
    }

    #[test]
    fn manifest_deserialization_and_sha256sums_fallback() {
        let json = r#"{
            "schema_version": 1,
            "tag": "v0.2.0",
            "version": "0.2.0",
            "published_at": "2026-12-26T00:00:00Z",
            "desktop": {
                "windows-x86_64": {
                    "asset": "openplaten-windows-x86_64.zip",
                    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "size_bytes": 12345
                }
            },
            "firmware": {
                "waveshare-lcd5b-1024x600": {
                    "version": "0.2.0",
                    "board": "waveshare_lcd5b_1024x600",
                    "app_asset": "openplaten-fw-lcd5b-1024x600-app.bin",
                    "app_offset": "0x20000",
                    "app_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "full_asset": "openplaten-fw-lcd5b-1024x600-full.zip",
                    "full_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                },
                "waveshare-lcd5-800x480": {
                    "version": "0.2.0",
                    "board": "waveshare_lcd5_r12",
                    "app_asset": "openplaten-fw-lcd5-800x480-app.bin",
                    "app_offset": "0x20000",
                    "app_sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                    "full_asset": "openplaten-fw-lcd5-800x480-full.zip",
                    "full_sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
                }
            }
        }"#;

        let manifest = parse_release_manifest(json.as_bytes()).expect("parse manifest");
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.tag, "v0.2.0");
        assert!(manifest.desktop.contains_key("windows-x86_64"));
        assert_eq!(manifest.firmware.len(), 2);

        let sums = "\
# comment line
0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef  openplaten-windows-x86_64.zip
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa *./openplaten-fw-lcd5b-1024x600-app.bin
badline here
deadbeef ../evil.bin
";
        let parsed = parse_sha256sums(sums);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed
                .get("openplaten-windows-x86_64.zip")
                .map(String::as_str),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            parsed
                .get("openplaten-fw-lcd5b-1024x600-app.bin")
                .map(String::as_str),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn allowed_https_host_validation_blocks_insecure_and_foreign_hosts() {
        assert!(
            validate_github_download_url(
                "https://github.com/Mootikins/openplaten/releases/download/v0.2.0/a.zip"
            )
            .is_ok()
        );
        assert!(
            validate_github_download_url(
                "https://api.github.com/repos/Mootikins/openplaten/releases/latest"
            )
            .is_ok()
        );
        assert!(
            validate_github_download_url("https://objects.githubusercontent.com/bucket/asset")
                .is_ok()
        );
        assert!(
            validate_github_download_url(
                "https://release-assets.githubusercontent.com/bucket/asset"
            )
            .is_ok()
        );
        assert!(validate_github_download_url("http://github.com/Mootikins/openplaten").is_err());
        assert!(validate_github_download_url("https://evil.com/asset.zip").is_err());
        assert!(validate_github_download_url("https://github.com.evil.com/asset.zip").is_err());
        assert!(validate_github_download_url("https://user@github.com/asset.zip").is_err());
        assert!(validate_github_download_url("https://github.com:8443/asset.zip").is_err());
        assert!(validate_github_download_url("file:///C:/evil.bin").is_err());
    }

    #[test]
    fn stream_and_verify_reader_succeeds_and_cleans_part_on_mismatch() {
        let tmp = TempDirGuard::new("sha256");
        let payload = b"openplaten-verified-firmware-payload";
        let expected = hex::encode(Sha256::digest(payload));

        let mut progress_calls = 0usize;
        let ok_path = stream_and_verify_reader(
            &mut Cursor::new(payload),
            &expected,
            &tmp.0,
            "fw-app.bin",
            1024,
            Some(payload.len() as u64),
            |_done, _total| {
                progress_calls += 1;
            },
        )
        .expect("verified download should succeed");

        assert!(progress_calls >= 1);
        assert_eq!(ok_path, tmp.0.join("fw-app.bin"));
        assert_eq!(fs::read(&ok_path).expect("read verified file"), payload);
        assert!(!tmp.0.join("fw-app.bin.part").exists());

        // Hash mismatch must error AND remove the .part file.
        let wrong = "0".repeat(64);
        let err = stream_and_verify_reader(
            &mut Cursor::new(payload),
            &wrong,
            &tmp.0,
            "bad-app.bin",
            1024,
            Some(payload.len() as u64),
            |_, _| {},
        )
        .expect_err("mismatched hash must fail");
        assert!(matches!(err, UpdateError::HashMismatch { .. }));
        assert!(!tmp.0.join("bad-app.bin").exists());
        assert!(!tmp.0.join("bad-app.bin.part").exists());

        // Exceeding max_bytes must error AND remove the .part file.
        let size_err = stream_and_verify_reader(
            &mut Cursor::new(payload),
            &expected,
            &tmp.0,
            "too-big.bin",
            8,
            Some(payload.len() as u64),
            |_, _| {},
        )
        .expect_err("oversized payload must fail");
        assert!(matches!(size_err, UpdateError::SizeLimitExceeded { .. }));
        assert!(!tmp.0.join("too-big.bin.part").exists());
    }

    #[test]
    fn evaluate_update_status_detects_outdated_app_and_both_deck_profiles() {
        let mut firmware_assets = BTreeMap::new();
        firmware_assets.insert(
            BOARD_LCD5B_1024X600.to_owned(),
            ResolvedFirmwareAsset {
                profile_key: BOARD_LCD5B_1024X600.to_owned(),
                version: "0.2.0".to_owned(),
                version_parsed: SemVer::parse("0.2.0"),
                board: "waveshare_lcd5b_1024x600".to_owned(),
                app: ResolvedAsset {
                    name: "openplaten-fw-lcd5b-1024x600-app.bin".to_owned(),
                    url: "https://github.com/Mootikins/openplaten/releases/download/v0.2.0/openplaten-fw-lcd5b-1024x600-app.bin".to_owned(),
                    sha256: Some("a".repeat(64)),
                    size_bytes: Some(1000),
                },
                app_offset: 0x20000,
                full: None,
            },
        );
        firmware_assets.insert(
            BOARD_LCD5_800X480.to_owned(),
            ResolvedFirmwareAsset {
                profile_key: BOARD_LCD5_800X480.to_owned(),
                version: "0.2.0".to_owned(),
                version_parsed: SemVer::parse("0.2.0"),
                board: "waveshare_lcd5_r12".to_owned(),
                app: ResolvedAsset {
                    name: "openplaten-fw-lcd5-800x480-app.bin".to_owned(),
                    url: "https://github.com/Mootikins/openplaten/releases/download/v0.2.0/openplaten-fw-lcd5-800x480-app.bin".to_owned(),
                    sha256: Some("b".repeat(64)),
                    size_bytes: Some(1000),
                },
                app_offset: 0x20000,
                full: None,
            },
        );

        let release = ReleaseUpdateInfo {
            repo: DEFAULT_UPDATE_REPO.to_owned(),
            tag: "v0.2.0".to_owned(),
            version: SemVer::parse("0.2.0").expect("parse"),
            version_raw: "0.2.0".to_owned(),
            published_at: Some("2026-12-26T00:00:00Z".to_owned()),
            html_url: "https://github.com/Mootikins/openplaten/releases/tag/v0.2.0".to_owned(),
            body_markdown: String::new(),
            manifest_source: ManifestSource::ManifestJson,
            desktop_assets: BTreeMap::new(),
            firmware_assets,
        };

        let devices = vec![
            sample_device("deck-5b-old", true, Some("0.2.0-phase23"), 1024, 600),
            sample_device("deck-5-old", true, Some("0.1.9"), 800, 480),
            sample_device("deck-5b-current", true, Some("0.2.0"), 1024, 600),
            sample_device("deck-offline", false, Some("0.1.0"), 1024, 600),
        ];

        let status = evaluate_update_status("0.1.0", &devices, &release);
        assert!(status.app_update_available);
        assert!(status.firmware_update_available);
        assert!(status.any_update_available());
        assert_eq!(
            status.outdated_device_ids,
            vec!["deck-5b-old", "deck-5-old"]
        );
        assert_eq!(status.device_entries.len(), 3);
        assert_eq!(
            status.device_entries[0].board_profile,
            Some(BOARD_LCD5B_1024X600)
        );
        assert_eq!(
            status.device_entries[1].board_profile,
            Some(BOARD_LCD5_800X480)
        );
        assert!(!status.device_entries[2].update_available);

        let up_to_date = evaluate_update_status(
            "0.2.0",
            &[sample_device(
                "deck-5b-current",
                true,
                Some("0.2.0"),
                1024,
                600,
            )],
            &release,
        );
        assert!(!up_to_date.any_update_available());
    }
}
