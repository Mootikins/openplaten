#!/usr/bin/env bash
set -euo pipefail

# Installer for OpenPlaten on macOS (per-user LaunchAgent).
# Prefers the unified single-binary `platen` and falls back to standalone `platen-hub`.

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

INSTALL_DIR="${HOME}/.local/bin"
LAUNCH_AGENTS_DIR="${HOME}/Library/LaunchAgents"
PLIST_DEST="${LAUNCH_AGENTS_DIR}/io.openplaten.hub.plist"

HAS_PLATEN=0
HAS_HUB=0
[[ -f "${SOURCE_DIR}/platen" ]] && HAS_PLATEN=1
[[ -f "${SOURCE_DIR}/platen-hub" ]] && HAS_HUB=1

if [[ "${HAS_PLATEN}" -eq 0 && "${HAS_HUB}" -eq 0 ]]; then
    echo "Error: neither platen nor platen-hub found in ${SOURCE_DIR}. Build release binaries first or pass source dir as \$1." >&2
    exit 1
fi

mkdir -p "${INSTALL_DIR}" "${LAUNCH_AGENTS_DIR}"

for bin_name in platen platen-hub platen-agent platen-cli; do
    if [[ -f "${SOURCE_DIR}/${bin_name}" ]]; then
        install -m 0755 "${SOURCE_DIR}/${bin_name}" "${INSTALL_DIR}/${bin_name}"
        echo "Installed ${INSTALL_DIR}/${bin_name}"
    fi
done

if [[ "${HAS_PLATEN}" -eq 1 ]]; then
    "${INSTALL_DIR}/platen" hub --install-autostart
else
    "${INSTALL_DIR}/platen-hub" --install-autostart
fi

echo "Installed LaunchAgent plist at ${PLIST_DEST}."
echo "Load with: launchctl load -w \"${PLIST_DEST}\""
