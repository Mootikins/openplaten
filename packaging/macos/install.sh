#!/usr/bin/env bash
set -euo pipefail

# Installer for OpenPlaten on macOS.
# Installs Platen.app to /Applications (or ~/Applications with --user), links ~/.local/bin/platen
# for terminal CLI access, initializes hub-config.json if absent, and optionally installs the
# per-user LaunchAgent (--autostart). Falls back to standalone binaries if Platen.app is absent.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

INSTALL_USER=0
INSTALL_AUTOSTART=0
SOURCE_DIR=""

usage() {
    cat <<'EOF'
Usage: install.sh [options] [source_dir]

Options:
  --user       Install Platen.app into ~/Applications instead of /Applications
  --autostart  Register and load ~/Library/LaunchAgents/io.openplaten.hub.plist
  -h, --help   Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --user)
            INSTALL_USER=1
            shift
            ;;
        --autostart)
            INSTALL_AUTOSTART=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Error: unknown option '$1'" >&2
            usage >&2
            exit 1
            ;;
        *)
            if [[ -n "${SOURCE_DIR}" ]]; then
                echo "Error: unexpected extra argument '$1'" >&2
                usage >&2
                exit 1
            fi
            SOURCE_DIR="$1"
            shift
            ;;
    esac
done

if [[ -z "${SOURCE_DIR}" ]]; then
    if [[ -d "${REPO_ROOT}/Platen.app" ]]; then
        SOURCE_DIR="${REPO_ROOT}"
    elif [[ -d "${REPO_ROOT}/dist/Platen.app" ]]; then
        SOURCE_DIR="${REPO_ROOT}/dist"
    elif [[ -f "${REPO_ROOT}/crates/openplaten-gpui/target/release/platen" ]]; then
        SOURCE_DIR="${REPO_ROOT}/crates/openplaten-gpui/target/release"
    else
        SOURCE_DIR="${REPO_ROOT}/target/release"
    fi
fi

CLI_BIN_DIR="${HOME}/.local/bin"
CONFIG_DIR="${HOME}/Library/Application Support/openplaten"
CONFIG_PATH="${CONFIG_DIR}/hub-config.json"
LAUNCH_AGENTS_DIR="${HOME}/Library/LaunchAgents"
PLIST_DEST="${LAUNCH_AGENTS_DIR}/io.openplaten.hub.plist"

if [[ "${INSTALL_USER}" -eq 1 ]]; then
    APPS_DIR="${HOME}/Applications"
else
    APPS_DIR="/Applications"
fi
APP_DEST="${APPS_DIR}/Platen.app"

mkdir -p "${CLI_BIN_DIR}" "${CONFIG_DIR}" "${LAUNCH_AGENTS_DIR}"

INSTALLED_PRIMARY=""
INSTALLED_MODE=""

if [[ -d "${SOURCE_DIR}/Platen.app" ]]; then
    mkdir -p "${APPS_DIR}"
    if [[ -e "${APP_DEST}" ]]; then
        rm -rf "${APP_DEST}"
    fi
    if command -v ditto >/dev/null 2>&1; then
        ditto "${SOURCE_DIR}/Platen.app" "${APP_DEST}"
    else
        cp -R "${SOURCE_DIR}/Platen.app" "${APP_DEST}"
    fi
    ln -sf "${APP_DEST}/Contents/MacOS/platen" "${CLI_BIN_DIR}/platen"
    INSTALLED_PRIMARY="${CLI_BIN_DIR}/platen"
    INSTALLED_MODE="platen"
    echo "Installed ${APP_DEST}"
    echo "Linked CLI binary ${CLI_BIN_DIR}/platen -> ${APP_DEST}/Contents/MacOS/platen"
else
    HAS_PLATEN=0
    HAS_HUB=0
    [[ -f "${SOURCE_DIR}/platen" ]] && HAS_PLATEN=1
    [[ -f "${SOURCE_DIR}/platen-hub" ]] && HAS_HUB=1
    if [[ "${HAS_PLATEN}" -eq 0 && "${HAS_HUB}" -eq 0 ]]; then
        echo "Error: neither Platen.app, platen, nor platen-hub found in '${SOURCE_DIR}'." >&2
        echo "Pass a release archive directory or build Platen.app first." >&2
        exit 1
    fi
    for bin_name in platen platen-hub platen-agent platen-cli; do
        if [[ -f "${SOURCE_DIR}/${bin_name}" ]]; then
            install -m 0755 "${SOURCE_DIR}/${bin_name}" "${CLI_BIN_DIR}/${bin_name}"
            echo "Installed ${CLI_BIN_DIR}/${bin_name}"
        fi
    done
    if [[ "${HAS_PLATEN}" -eq 1 ]]; then
        INSTALLED_PRIMARY="${CLI_BIN_DIR}/platen"
        INSTALLED_MODE="platen"
    else
        INSTALLED_PRIMARY="${CLI_BIN_DIR}/platen-hub"
        INSTALLED_MODE="hub"
    fi
fi

if [[ ! -f "${CONFIG_PATH}" ]]; then
    API_TOKEN=""
    if command -v openssl >/dev/null 2>&1; then
        API_TOKEN="$(openssl rand -hex 32)"
    elif command -v python3 >/dev/null 2>&1; then
        API_TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
    fi
    if [[ -n "${API_TOKEN}" ]]; then
        umask 077
        cat > "${CONFIG_PATH}" <<EOF
{
  "hub_id": "openplaten-hub",
  "api_token": "${API_TOKEN}",
  "bind_addr": "127.0.0.1:4170",
  "serial_scan_enabled": true
}
EOF
        chmod 0600 "${CONFIG_PATH}"
        echo "Initialized ${CONFIG_PATH}"
    else
        echo "Note: skipping hub-config.json pre-creation (no openssl/python3); Platen will generate it on first launch."
    fi
fi

if [[ "${INSTALL_AUTOSTART}" -eq 1 ]]; then
    if [[ "${INSTALLED_MODE}" == "platen" ]]; then
        "${INSTALLED_PRIMARY}" hub --install-autostart
    else
        "${INSTALLED_PRIMARY}" --install-autostart
    fi
    echo "LaunchAgent installed at ${PLIST_DEST}"
fi

echo "Done. Ensure ${CLI_BIN_DIR} is on your PATH to run 'platen cli' from Terminal."
