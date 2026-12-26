#!/usr/bin/env bash
set -euo pipefail

# Build Platen.app (+ Platen.icns, optional UDZO .dmg) for macOS.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

BINARY_PATH="${REPO_ROOT}/crates/openplaten-gpui/target/release/platen"
VERSION=""
OUT_APP="${REPO_ROOT}/dist/Platen.app"
ICON_SRC="${REPO_ROOT}/assets/branding/openplaten-dock-1024.png"
PLIST_TEMPLATE="${SCRIPT_DIR}/Info.plist.template"
DMG_OUT=""
NO_SIGN=0

usage() {
    cat <<'EOF'
Usage: build_app_bundle.sh [options]

Options:
  --binary <path>     Path to compiled `platen` binary
                      (default: crates/openplaten-gpui/target/release/platen)
  --version <semver>  Bundle version for Info.plist (e.g. 0.2.0)
  --out <Platen.app>  Output .app bundle path (default: dist/Platen.app)
  --icon <1024.png>   Source 1024x1024 PNG icon (default: assets/branding/openplaten-dock-1024.png)
  --dmg <out.dmg>     Optional path to build a compressed UDZO disk image with /Applications link
  --no-sign           Skip ad-hoc codesign step
  -h, --help          Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)
            BINARY_PATH="${2:-}"
            shift 2
            ;;
        --version)
            VERSION="${2:-}"
            shift 2
            ;;
        --out)
            OUT_APP="${2:-}"
            shift 2
            ;;
        --icon)
            ICON_SRC="${2:-}"
            shift 2
            ;;
        --dmg)
            DMG_OUT="${2:-}"
            shift 2
            ;;
        --no-sign)
            NO_SIGN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown argument '$1'" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [[ -z "${VERSION}" ]]; then
    if [[ -f "${REPO_ROOT}/crates/openplaten-gpui/Cargo.toml" ]]; then
        VERSION="$(sed -nE 's/^version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' "${REPO_ROOT}/crates/openplaten-gpui/Cargo.toml" | head -n 1)"
    fi
    VERSION="${VERSION:-0.1.0}"
fi

if [[ ! "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.+-]+)?$ ]]; then
    echo "Error: invalid version '${VERSION}' (expected SemVer such as 0.2.0)." >&2
    exit 1
fi

if [[ ! -f "${BINARY_PATH}" ]]; then
    echo "Error: platen binary not found at '${BINARY_PATH}'." >&2
    exit 1
fi
if [[ ! -f "${ICON_SRC}" ]]; then
    echo "Error: source dock icon PNG not found at '${ICON_SRC}'." >&2
    exit 1
fi
if [[ ! -f "${PLIST_TEMPLATE}" ]]; then
    echo "Error: Info.plist template not found at '${PLIST_TEMPLATE}'." >&2
    exit 1
fi

if ! command -v sips >/dev/null 2>&1 || ! command -v iconutil >/dev/null 2>&1; then
    echo "Error: macOS tools 'sips' and 'iconutil' are required to build Platen.icns." >&2
    exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

ICONSET_DIR="${TMP_DIR}/Platen.iconset"
ICNS_PATH="${TMP_DIR}/Platen.icns"
mkdir -p "${ICONSET_DIR}"

generate_icon() {
    local px="$1"
    local name="$2"
    sips -z "${px}" "${px}" "${ICON_SRC}" --out "${ICONSET_DIR}/${name}" >/dev/null
}

generate_icon 16   "icon_16x16.png"
generate_icon 32   "icon_16x16@2x.png"
generate_icon 32   "icon_32x32.png"
generate_icon 64   "icon_32x32@2x.png"
generate_icon 128  "icon_128x128.png"
generate_icon 256  "icon_128x128@2x.png"
generate_icon 256  "icon_256x256.png"
generate_icon 512  "icon_256x256@2x.png"
generate_icon 512  "icon_512x512.png"
generate_icon 1024 "icon_512x512@2x.png"

iconutil -c icns "${ICONSET_DIR}" -o "${ICNS_PATH}"

CONTENTS_DIR="${OUT_APP}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

rm -rf "${OUT_APP}"
mkdir -p "${MACOS_DIR}" "${RESOURCES_DIR}"

install -m 0755 "${BINARY_PATH}" "${MACOS_DIR}/platen"
install -m 0644 "${ICNS_PATH}" "${RESOURCES_DIR}/Platen.icns"

for res_dir in scripts docs assets; do
    if [[ -d "${REPO_ROOT}/${res_dir}" ]]; then
        cp -R "${REPO_ROOT}/${res_dir}" "${RESOURCES_DIR}/${res_dir}"
    fi
done

PLIST_CONTENT="$(<"${PLIST_TEMPLATE}")"
PLIST_CONTENT="${PLIST_CONTENT//__VERSION__/${VERSION}}"
printf '%s\n' "${PLIST_CONTENT}" > "${CONTENTS_DIR}/Info.plist"
chmod 0644 "${CONTENTS_DIR}/Info.plist"

if [[ "${NO_SIGN}" -eq 0 ]]; then
    if ! command -v codesign >/dev/null 2>&1; then
        echo "Error: 'codesign' not found (pass --no-sign to skip ad-hoc signing)." >&2
        exit 1
    fi
    codesign --force --deep --sign - --identifier io.openplaten.platen "${OUT_APP}"
    codesign --verify --deep --strict "${OUT_APP}"
fi

echo "Built app bundle: ${OUT_APP} (version ${VERSION})"

if [[ -n "${DMG_OUT}" ]]; then
    if ! command -v hdiutil >/dev/null 2>&1; then
        echo "Error: macOS tool 'hdiutil' is required to create '${DMG_OUT}'." >&2
        exit 1
    fi
    DMG_STAGE="${TMP_DIR}/dmg-stage"
    mkdir -p "${DMG_STAGE}" "$(dirname "${DMG_OUT}")"
    cp -R "${OUT_APP}" "${DMG_STAGE}/Platen.app"
    ln -s /Applications "${DMG_STAGE}/Applications"
    rm -f "${DMG_OUT}"
    hdiutil create \
        -volname "Platen" \
        -srcfolder "${DMG_STAGE}" \
        -ov \
        -format UDZO \
        "${DMG_OUT}" >/dev/null
    echo "Built disk image: ${DMG_OUT}"
fi
