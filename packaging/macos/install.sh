#!/usr/bin/env bash
set -euo pipefail

# Scaffolding installer for OpenPlaten on macOS (per-user LaunchAgent).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
SOURCE_DIR="${1:-${REPO_ROOT}/target/release}"
INSTALL_DIR="${HOME}/.local/bin"
LAUNCH_AGENTS_DIR="${HOME}/Library/LaunchAgents"
PLIST_DEST="${LAUNCH_AGENTS_DIR}/io.openplaten.hub.plist"

if [[ ! -f "${SOURCE_DIR}/platen-hub" ]]; then
    echo "Error: platen-hub not found in ${SOURCE_DIR}. Build release binaries first or pass source dir as \$1." >&2
    exit 1
fi

mkdir -p "${INSTALL_DIR}" "${LAUNCH_AGENTS_DIR}"

install -m 0755 "${SOURCE_DIR}/platen-hub" "${INSTALL_DIR}/platen-hub"
for opt_bin in platen-agent platen-cli platen; do
    if [[ -f "${SOURCE_DIR}/${opt_bin}" ]]; then
        install -m 0755 "${SOURCE_DIR}/${opt_bin}" "${INSTALL_DIR}/${opt_bin}"
    fi
done

"${INSTALL_DIR}/platen-hub" --install-autostart
echo "Installed LaunchAgent plist at ${PLIST_DEST}."
echo "Load with: launchctl load -w \"${PLIST_DEST}\""
