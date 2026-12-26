#!/usr/bin/env bash
set -euo pipefail

# Uninstaller for OpenPlaten on macOS.
# Stops and removes the LaunchAgent plist, CLI symlink, and Platen.app.
# Preserves ~/Library/Application Support/openplaten unless --purge-data is passed.

PURGE_DATA=0
USER_ONLY=0

usage() {
    cat <<'EOF'
Usage: uninstall.sh [options]

Options:
  --user        Only remove ~/Applications/Platen.app (skip /Applications/Platen.app)
  --purge-data  Also delete ~/Library/Application Support/openplaten
  -h, --help    Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --user)
            USER_ONLY=1
            shift
            ;;
        --purge-data)
            PURGE_DATA=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown option '$1'" >&2
            usage >&2
            exit 1
            ;;
    esac
done

PLIST_PATH="${HOME}/Library/LaunchAgents/io.openplaten.hub.plist"
CLI_LINK="${HOME}/.local/bin/platen"
DATA_DIR="${HOME}/Library/Application Support/openplaten"
GUI_DOMAIN="gui/$(id -u)"

if [[ -f "${PLIST_PATH}" ]]; then
    if command -v launchctl >/dev/null 2>&1; then
        launchctl bootout "${GUI_DOMAIN}" "${PLIST_PATH}" 2>/dev/null \
            || launchctl unload -w "${PLIST_PATH}" 2>/dev/null \
            || true
    fi
    rm -f "${PLIST_PATH}"
    echo "Removed LaunchAgent ${PLIST_PATH}"
fi

if [[ -L "${CLI_LINK}" ]]; then
    rm -f "${CLI_LINK}"
    echo "Removed CLI symlink ${CLI_LINK}"
fi

if [[ "${USER_ONLY}" -eq 0 && -d "/Applications/Platen.app" ]]; then
    rm -rf "/Applications/Platen.app"
    echo "Removed /Applications/Platen.app"
fi

if [[ -d "${HOME}/Applications/Platen.app" ]]; then
    rm -rf "${HOME}/Applications/Platen.app"
    echo "Removed ${HOME}/Applications/Platen.app"
fi

if [[ "${PURGE_DATA}" -eq 1 ]]; then
    if [[ -d "${DATA_DIR}" ]]; then
        rm -rf "${DATA_DIR}"
        echo "Purged data directory ${DATA_DIR}"
    fi
else
    echo "Preserved user data directory ${DATA_DIR} (pass --purge-data to remove)."
fi
