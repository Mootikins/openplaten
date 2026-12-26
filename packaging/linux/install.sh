#!/usr/bin/env bash
set -euo pipefail

# Scaffolding installer for OpenPlaten on Linux (per-user ~/.local/bin + systemd --user / XDG autostart).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
SOURCE_DIR="${1:-${REPO_ROOT}/target/release}"
BIN_DIR="${HOME}/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/openplaten"
SYSTEMD_USER_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
AUTOSTART_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/autostart"

if [[ ! -f "${SOURCE_DIR}/platen-hub" ]]; then
    echo "Error: platen-hub not found in ${SOURCE_DIR}. Build release binaries first or pass source dir as \$1." >&2
    exit 1
fi

mkdir -p "${BIN_DIR}" "${CONFIG_DIR}" "${SYSTEMD_USER_DIR}" "${AUTOSTART_DIR}"

install -m 0755 "${SOURCE_DIR}/platen-hub" "${BIN_DIR}/platen-hub"
for opt_bin in platen-agent platen-cli platen; do
    if [[ -f "${SOURCE_DIR}/${opt_bin}" ]]; then
        install -m 0755 "${SOURCE_DIR}/${opt_bin}" "${BIN_DIR}/${opt_bin}"
    fi
done

install -m 0644 "${SCRIPT_DIR}/openplaten-hub.service" "${SYSTEMD_USER_DIR}/openplaten-hub.service"
install -m 0644 "${SCRIPT_DIR}/openplaten-agent.service" "${SYSTEMD_USER_DIR}/openplaten-agent.service"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload || true
    echo "Installed systemd --user units. Enable with:"
    echo "  systemctl --user enable --now openplaten-hub.service"
fi

echo "To register XDG desktop autostart instead, run:"
echo "  ${BIN_DIR}/platen-hub --install-autostart"
