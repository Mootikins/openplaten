# Cutting & Verifying OpenPlaten Releases

This document describes how OpenPlaten releases are built, published, verified, and consumed by Platen's in-app updater.

---

## 1. Pre-Release Checklist

Before tagging a release:

1. **Sync versions** across the repository so reported versions match the tag:
   - Root workspace version in `Cargo.toml` (`[workspace.package].version`)
   - Desktop app version in `crates/openplaten-gpui/Cargo.toml` (`[package].version`)
   - Firmware protocol hello version in `firmware/main/main.cpp` (`kFwVersion`)
   - *(Note: the release workflow automatically passes `-DPROJECT_VER=<version>` to `idf.py`, which embeds the release semver into the ESP-IDF `esp_app_desc_t` binary header without modifying tracked files.)*
2. **Confirm CI is green** on `main` (`.github/workflows/ci.yml`):
   - Workspace Rust (`fmt`, `clippy -D warnings`, `test`) on Linux, Windows, and macOS
   - GPUI desktop app (`fmt`, `clippy -D warnings`, `test`) on Windows, macOS, and Linux
   - ESP32-S3 firmware builds for both `waveshare_lcd5b_1024x600` (1024×600) and `waveshare_lcd5_r12` (800×480)
   - CI script unit tests (`scripts/ci/test_generate_release_manifest.py`)

---

## 2. Cutting a Release

Tag the target commit with a semantic version prefixed with `v` and push the tag:

```bash
git checkout main
git pull --ff-only origin main
git tag -a v0.2.0 -m "OpenPlaten v0.2.0"
git push origin v0.2.0
```

Pushing any `v*` tag triggers `.github/workflows/release.yml`, which:

1. Builds release archives:
   - Desktop bundles (single unified `platen` / `platen.exe` binary with GUI + embedded Hub + CLI, plus `scripts/`, `docs/`, `assets/`, `packaging/`):
     - `windows-x86_64` → `openplaten-windows-x86_64.zip`
     - `linux-x86_64` → `openplaten-linux-x86_64.tar.gz`
     - `macos-aarch64` → `openplaten-macos-aarch64.tar.gz` (contains `Platen.app` bundle + `scripts/`, `docs/`, `assets/`, `packaging/`, keeping `release-manifest.json` keyed on `macos-aarch64`) and `openplaten-macos-aarch64.dmg` (compressed `UDZO` drag-to-Applications disk image with `Platen.icns`, hashed in `SHA256SUMS.txt`).
     - *(Note: macOS bundles are built with `packaging/macos/build_app_bundle.sh` and ad-hoc signed via `codesign --force --deep --sign - --identifier io.openplaten.platen`; first-run Gatekeeper clearance for unsigned downloads uses `xattr -dr com.apple.quarantine /Applications/Platen.app`.)*
   - Headless Linux server bundle (zero-GPU `platen-hub`, `platen-agent`, `platen-cli`):
     - `openplaten-headless-linux-x86_64.tar.gz`
2. Builds production ESP32-S3 firmware (`espressif/idf:v5.5` with `sdkconfig.defaults`, keeping dev bench PSK disabled) for both supported boards:
   - **Waveshare ESP32-S3-Touch-LCD-5B (1024×600):**
     - `openplaten-fw-lcd5b-1024x600-app.bin` (standalone app image, flashed at `0x20000`)
     - `openplaten-fw-lcd5b-1024x600-full.zip` (`bootloader.bin`, `partition-table.bin`, `ota_data_initial.bin`, `openplaten.bin`, `flash_args`, `flasher_args.json`)
   - **Waveshare ESP32-S3-Touch-LCD-5 Rev 1.2 (800×480):**
     - `openplaten-fw-lcd5-800x480-app.bin` (standalone app image, flashed at `0x20000`)
     - `openplaten-fw-lcd5-800x480-full.zip` (`bootloader.bin`, `partition-table.bin`, `ota_data_initial.bin`, `openplaten.bin`, `flash_args`, `flasher_args.json`)
3. Runs `scripts/ci/generate_release_manifest.py` to generate `release-manifest.json` and `SHA256SUMS.txt`.
4. Publishes the GitHub Release via `softprops/action-gh-release@v2`. Tags containing a prerelease suffix (e.g. `v0.2.0-rc.1`) are automatically marked as prereleases.

### Manual Dispatch

You can also trigger `.github/workflows/release.yml` manually from the GitHub Actions UI (`workflow_dispatch`) by supplying the `tag` input (e.g. `v0.2.0-rc.1`) and optionally checking `prerelease`.

---

## 3. Verifying Release Checksums

Every release ships `SHA256SUMS.txt` in standard GNU `sha256sum` format covering every published asset (including `release-manifest.json`).

**Linux / macOS:**

```bash
# Verify every downloaded asset (ignoring files you did not download)
sha256sum -c --ignore-missing SHA256SUMS.txt
# On macOS (using shasum):
shasum -a 256 -c --ignore-missing SHA256SUMS.txt
```

**Windows (PowerShell):**

```powershell
Get-FileHash .\openplaten-windows-x86_64.zip -Algorithm SHA256
# Compare the lowercase hash against the matching line in SHA256SUMS.txt
Select-String -Path .\SHA256SUMS.txt -Pattern "openplaten-windows-x86_64.zip"
```

---

## 4. Flashing Full vs. App-Only Firmware Bundles

- **First-time flash / partition recovery (`*-full.zip`):** Unzip the archive and either point **Platen → Flash Firmware** at the extracted directory (or `flasher_args.json`), or run `esptool.py --chip esp32s3 write_flash @flash_args` from inside the extracted folder.
- **In-place app update (`*-app.bin`):** Flashed directly to `0x20000` (`ota_0`), preserving NVS pairing keys, Wi-Fi credentials, and LittleFS assets.

---

## 5. How Platen's In-App Updater Consumes `release-manifest.json`

Platen checks the latest GitHub Release for `Mootikins/openplaten` and fetches the `release-manifest.json` asset (`schema_version: 1`):

```json
{
  "schema_version": 1,
  "tag": "v0.2.0",
  "version": "0.2.0",
  "published_at": "2026-12-26T00:00:00Z",
  "desktop": {
    "windows-x86_64": {
      "asset": "openplaten-windows-x86_64.zip",
      "sha256": "<64-hex-sha256>",
      "size_bytes": 12345678
    },
    "linux-x86_64": {
      "asset": "openplaten-linux-x86_64.tar.gz",
      "sha256": "<64-hex-sha256>",
      "size_bytes": 12345678
    },
    "macos-aarch64": {
      "asset": "openplaten-macos-aarch64.tar.gz",
      "sha256": "<64-hex-sha256>",
      "size_bytes": 12345678
    }
  },
  "firmware": {
    "waveshare-lcd5b-1024x600": {
      "version": "0.2.0",
      "board": "waveshare_lcd5b_1024x600",
      "app_asset": "openplaten-fw-lcd5b-1024x600-app.bin",
      "app_offset": "0x20000",
      "app_sha256": "<64-hex-sha256>",
      "full_asset": "openplaten-fw-lcd5b-1024x600-full.zip",
      "full_sha256": "<64-hex-sha256>"
    },
    "waveshare-lcd5-800x480": {
      "version": "0.2.0",
      "board": "waveshare_lcd5_r12",
      "app_asset": "openplaten-fw-lcd5-800x480-app.bin",
      "app_offset": "0x20000",
      "app_sha256": "<64-hex-sha256>",
      "full_asset": "openplaten-fw-lcd5-800x480-full.zip",
      "full_sha256": "<64-hex-sha256>"
    }
  }
}
```

### Updater Verification Flow

1. **Schema check:** Reject any manifest where `schema_version != 1`.
2. **Version comparison:** Compare `version` (for desktop) and `firmware.<profile>.version` (for connected ESP32-S3 decks) against the running binary/device version.
3. **Target resolution:**
   - Desktop updater looks up the host triple key under `desktop` (`windows-x86_64`, `linux-x86_64`, or `macos-aarch64`), downloads `asset` from the same GitHub Release, and verifies both `size_bytes` and `sha256` before unpacking or prompting to restart.
   - Firmware updater matches the connected deck's `board` (`waveshare_lcd5b_1024x600` or `waveshare_lcd5_r12`), downloads `app_asset` (or `full_asset` for a full reflash), verifies `app_sha256` / `full_sha256` in memory, and flashes `app_asset` at `app_offset` (`0x20000`) via Platen's built-in `espflash` engine.
4. **Fail-closed integrity:** If any SHA-256 digest or expected byte size does not match, the downloaded payload is discarded and never executed or written to flash.
