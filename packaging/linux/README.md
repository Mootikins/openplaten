# OpenPlaten Linux Scaffolding

Per-user `systemd --user` units and XDG autostart installer scaffolding for Linux.

```bash
chmod +x packaging/linux/install.sh
./packaging/linux/install.sh ./target/release
```

Manage XDG autostart directly via `platen-hub`:

```bash
platen-hub --install-autostart     # Writes ~/.config/autostart/openplaten-hub.desktop
platen-hub --autostart-status      # Checks XDG autostart entry
platen-hub --uninstall-autostart   # Removes ~/.config/autostart/openplaten-hub.desktop
```

See `crates/openplaten-agent/src/backend/unix.rs` for the `wpctl` / `pactl` / `hyprctl` / `swaymsg` / `xdotool` / `notify-send` backend hook scaffolding.
