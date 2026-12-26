# OpenPlaten macOS Packaging

Native `Platen.app` bundle builder (`.icns` + optional compressed `.dmg`), native AppKit
`NSStatusItem` menu bar Hub mode, and per-user `launchd` `LaunchAgent` installer/uninstaller
for macOS (Apple Silicon `arm64`, macOS 13.0+).

## Build `Platen.app` and `.dmg`

```bash
chmod +x packaging/macos/build_app_bundle.sh packaging/macos/install.sh packaging/macos/uninstall.sh

cargo build --release --locked --manifest-path crates/openplaten-gpui/Cargo.toml --bin platen

./packaging/macos/build_app_bundle.sh \
  --binary crates/openplaten-gpui/target/release/platen \
  --version 0.1.0 \
  --out dist/Platen.app \
  --dmg dist/openplaten-macos-aarch64.dmg
```

`build_app_bundle.sh`:
- Generates `Platen.icns` across all 10 required macOS `.iconset` sizes (`16`–`512@2x`) from
  `assets/branding/openplaten-dock-1024.png` (Candidate 8B isometric Bento platen mark) using
  `sips` and `iconutil`.
- Assembles `Platen.app/Contents/{MacOS/platen, Resources/{Platen.icns, scripts/, docs/, assets/}, Info.plist}`.
- Ad-hoc signs the bundle with `codesign --force --deep --sign - --identifier io.openplaten.platen`
  (pass `--no-sign` to skip).
- Optionally creates a compressed `UDZO` `.dmg` with an `/Applications` drag-and-drop symlink.

> **Gatekeeper note:** GitHub release builds are currently ad-hoc signed rather than Apple
> notarized. If macOS blocks the first launch of a downloaded `.app`/`.dmg`, clear the quarantine
> attribute once after copying to `/Applications`:
>
> ```bash
> xattr -dr com.apple.quarantine /Applications/Platen.app
> ```

## Install / Uninstall

```bash
# Install Platen.app -> /Applications/Platen.app and link ~/.local/bin/platen
./packaging/macos/install.sh ./openplaten-macos-aarch64

# Install into ~/Applications and register/load the LaunchAgent menu bar Hub
./packaging/macos/install.sh --user --autostart ./openplaten-macos-aarch64

# Uninstall LaunchAgent, CLI symlink, and Platen.app (keeps user data)
./packaging/macos/uninstall.sh

# Full removal including ~/Library/Application Support/openplaten
./packaging/macos/uninstall.sh --purge-data
```

## Menu Bar Hub & `LaunchAgent`

Running `platen hub --tray` (or `platen-hub --tray`) launches the native macOS menu bar icon
(`NSApplicationActivationPolicyAccessory`, no Dock icon) using an `18×18 pt` (`36×36 px @2x`)
template image that adapts automatically to Light Mode, Dark Mode, and tinted menu bars.

Manage the `~/Library/LaunchAgents/io.openplaten.hub.plist` login item directly:

```bash
platen hub --install-autostart     # Writes plist (--tray) and runs launchctl bootstrap gui/$UID
platen hub --autostart-status      # Reports plist status
platen hub --uninstall-autostart   # Runs launchctl bootout gui/$UID and removes plist
```

See `crates/openplaten-agent/src/backend/macos.rs` for the native macOS backend
(`CoreAudio`, `CoreGraphics`, `ApplicationServices` Accessibility, `CGEvent`, `open`, and
`osascript` notifications).

> **Xcode 26+ Metal shaders note:** `openplaten-gpui` enables `macos-runtime-shaders` by default
> so `cargo build` compiles Metal shaders at runtime via macOS's built-in Metal framework without
> requiring Xcode's optional offline `MetalToolchain` component. Pass `--no-default-features` if
> you have `MetalToolchain` installed and prefer precompiled `.metallib` shaders.
