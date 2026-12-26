#!/usr/bin/env bash
set -euo pipefail

# Installer for OpenPlaten on Linux (per-user ~/.local/bin + systemd --user / XDG autostart).
# Prefers the unified single-binary `platen` and falls back to standalone `platen-hub` for
# headless server bundles.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
SOURCE_DIR="${1:-}"
if [[ -z "${SOURCE_DIR}" ]]; then
    if [[ -f "${REPO_ROOT}/crates/openplaten-gpui/target/release/platen" ]]; then
        SOURCE_DIR="${REPO_ROOT}/crates/openplaten-gpui/target/release"
    else
        SOURCE_DIR="${REPO_ROOT}/target/release"
    fi
fi

BIN_DIR="${HOME}/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/openplaten"
SYSTEMD_USER_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
AUTOSTART_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/autostart"

HAS_PLATEN=0
HAS_HUB=0
[[ -f "${SOURCE_DIR}/platen" ]] && HAS_PLATEN=1
[[ -f "${SOURCE_DIR}/platen-hub" ]] && HAS_HUB=1

if [[ "${HAS_PLATEN}" -eq 0 && "${HAS_HUB}" -eq 0 ]]; then
    echo "Error: neither platen nor platen-hub found in ${SOURCE_DIR}. Build release binaries first or pass source dir as \$1." >&2
    exit 1
fi

mkdir -p "${BIN_DIR}" "${CONFIG_DIR}" "${SYSTEMD_USER_DIR}" "${AUTOSTART_DIR}"

for bin_name in platen platen-hub platen-agent platen-cli; do
    if [[ -f "${SOURCE_DIR}/${bin_name}" ]]; then
        install -m 0755 "${SOURCE_DIR}/${bin_name}" "${BIN_DIR}/${bin_name}"
        echo "Installed ${BIN_DIR}/${bin_name}"
    fi
done

if [[ "${HAS_PLATEN}" -eq 1 ]]; then
    install -m 0644 "${SCRIPT_DIR}/openplaten-hub.service" "${SYSTEMD_USER_DIR}/openplaten-hub.service"
    AUTOSTART_CMD="${BIN_DIR}/platen hub --install-autostart"
else
    sed 's|ExecStart=%h/.local/bin/platen hub --standalone-preset --wss-bind 0.0.0.0:4171|ExecStart=%h/.local/bin/platen-hub --standalone-preset|' \
        "${SCRIPT_DIR}/openplaten-hub.service" > "${SYSTEMD_USER_DIR}/openplaten-hub.service"
    chmod 0644 "${SYSTEMD_USER_DIR}/openplaten-hub.service"
    AUTOSTART_CMD="${BIN_DIR}/platen-hub --install-autostart"
fi

if [[ -f "${SOURCE_DIR}/platen-agent" ]]; then
    install -m 0644 "${SCRIPT_DIR}/openplaten-agent.service" "${SYSTEMD_USER_DIR}/openplaten-agent.service"
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload || true
    echo "Installed systemd --user units. Enable with:"
    echo "  systemctl --user enable --now openplaten-hub.service"
fi

echo "To register XDG desktop autostart instead, run:"
echo "  ${AUTOSTART_CMD}"
