# OpenPlaten macOS Packaging

Per-user `launchd` LaunchAgent plist and installer for macOS.
Prefers the single unified `platen` binary (`platen hub ...`), with automatic fallback to
standalone `platen-hub`.

```bash
chmod +x packaging/macos/install.sh
./packaging/macos/install.sh ./openplaten-macos-aarch64
```

Manage the LaunchAgent plist directly via `platen hub` (or `platen-hub`):

```bash
platen hub --install-autostart     # Writes ~/Library/LaunchAgents/io.openplaten.hub.plist
platen hub --autostart-status      # Checks plist presence
platen hub --uninstall-autostart   # Removes ~/Library/LaunchAgents/io.openplaten.hub.plist
```

See `crates/openplaten-agent/src/backend/unix.rs` for the CoreAudio / `osascript` / `NSWorkspace` / `AXUIElement` / `UNUserNotificationCenter` backend hook scaffolding.
