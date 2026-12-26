# OpenPlaten Linux Packaging

Per-user `systemd --user` units and XDG autostart installer for Linux.
Prefers the single unified `platen` binary (`platen hub ...`), with automatic fallback to
standalone `platen-hub` for headless server bundles (`openplaten-headless-linux-x86_64.tar.gz`).

```bash
chmod +x packaging/linux/install.sh
./packaging/linux/install.sh ./openplaten-linux-x86_64
# Or for headless servers:
./packaging/linux/install.sh ./openplaten-headless-linux-x86_64
```

Manage XDG autostart directly via `platen hub` (or `platen-hub` on headless servers):

```bash
platen hub --install-autostart     # Writes ~/.config/autostart/openplaten-hub.desktop
platen hub --autostart-status      # Checks XDG autostart entry
platen hub --uninstall-autostart   # Removes ~/.config/autostart/openplaten-hub.desktop
```

See `crates/openplaten-agent/src/backend/unix.rs` for the `wpctl` / `pactl` / `hyprctl` / `swaymsg` / `xdotool` / `notify-send` backend hook scaffolding.
