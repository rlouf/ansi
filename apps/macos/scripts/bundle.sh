#!/usr/bin/env bash
set -euo pipefail

# Builds a signed macOS Ansi.app bundle, and optionally installs it to /Applications
# or packages a drag-to-install Ansi.dmg.
#
# Usage:
#   ./scripts/bundle.sh               # builds dist/Ansi.app
#   ./scripts/bundle.sh --install     # builds and installs /Applications/Ansi.app
#   ./scripts/bundle.sh --dmg         # builds dist/Ansi.app and dist/Ansi.dmg
#
# Environment overrides:
#   ANSI_APP_VERSION          CFBundleShortVersionString (default: 0.1.0)
#   ANSI_APP_BUILD            CFBundleVersion (default: 1)
#   ANSI_CODESIGN_IDENTITY    Signing identity (default: "-" for ad-hoc)
#   ANSI_APP_INSTALL_DIR      Destination dir for --install (default: /Applications)
#   SWIFT_SCRATCH_PATH        Optional SwiftPM --scratch-path override

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
DIST_DIR="${APP_ROOT}/dist"
APP_BUNDLE="${DIST_DIR}/Ansi.app"
DMG_PATH="${DIST_DIR}/Ansi.dmg"

VERSION="${ANSI_APP_VERSION:-0.1.0}"
BUILD_NUM="${ANSI_APP_BUILD:-1}"
CODESIGN_ID="${ANSI_CODESIGN_IDENTITY:--}"
INSTALL_DIR="${ANSI_APP_INSTALL_DIR:-/Applications}"

DO_INSTALL=0
DO_DMG=0
for arg in "$@"; do
  case "$arg" in
    --install) DO_INSTALL=1 ;;
    --dmg) DO_DMG=1 ;;
    -h|--help)
      sed -n '4,17p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

echo "==> Building AnsiApp (release)..."
BUILD_ARGS=(build -c release --product AnsiApp)
if [[ -n "${SWIFT_SCRATCH_PATH:-}" ]]; then
  BUILD_ARGS+=(--scratch-path "$SWIFT_SCRATCH_PATH")
  BIN_DIR="${SWIFT_SCRATCH_PATH}/release"
else
  BIN_DIR="${APP_ROOT}/.build/release"
fi
if [[ "${ANSI_DISABLE_SWIFTPM_SANDBOX:-0}" == "1" ]]; then
  BUILD_ARGS+=(--disable-sandbox)
fi

(cd "$APP_ROOT" && swift "${BUILD_ARGS[@]}")

BIN_PATH="${BIN_DIR}/AnsiApp"
if [[ ! -x "$BIN_PATH" ]]; then
  # SwiftPM on arm64 macOS may place release binaries under <triple>/release
  BIN_PATH="$(find "${BIN_DIR%/release}" -maxdepth 3 -type f -name AnsiApp -path '*/release/AnsiApp' | head -n 1)"
fi
if [[ -z "${BIN_PATH:-}" || ! -x "$BIN_PATH" ]]; then
  echo "error: built AnsiApp binary not found" >&2
  exit 1
fi

echo "==> Assembling ${APP_BUNDLE}..."
rm -rf "$APP_BUNDLE"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources"

cp "$BIN_PATH" "${APP_BUNDLE}/Contents/MacOS/AnsiApp"
chmod +x "${APP_BUNDLE}/Contents/MacOS/AnsiApp"

sed \
  -e "s/__VERSION__/${VERSION}/g" \
  -e "s/__BUILD__/${BUILD_NUM}/g" \
  "${APP_ROOT}/Resources/Info.plist" > "${APP_BUNDLE}/Contents/Info.plist"

echo "==> Generating AppIcon.icns..."
ICON_TMP="$(mktemp -d /tmp/ansi-bundle.XXXXXX)"
trap 'rm -rf "$ICON_TMP"' EXIT
swift "${SCRIPT_DIR}/make_icon.swift" "${APP_BUNDLE}/Contents/Resources/AppIcon.icns"

echo "==> Signing Ansi.app (${CODESIGN_ID})..."
SIGN_ARGS=(--force --deep --sign "$CODESIGN_ID")
if [[ "$CODESIGN_ID" != "-" ]]; then
  SIGN_ARGS+=(--options runtime --timestamp)
fi
codesign "${SIGN_ARGS[@]}" "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"

echo "==> Built: ${APP_BUNDLE}"

if [[ "$DO_DMG" -eq 1 ]]; then
  echo "==> Packaging ${DMG_PATH}..."
  DMG_STAGE="${ICON_TMP}/dmg-stage"
  mkdir -p "$DMG_STAGE"
  cp -R "$APP_BUNDLE" "${DMG_STAGE}/Ansi.app"
  ln -s /Applications "${DMG_STAGE}/Applications"
  rm -f "$DMG_PATH"
  hdiutil create \
    -volname "Ansi" \
    -srcfolder "$DMG_STAGE" \
    -ov \
    -format UDZO \
    "$DMG_PATH" >/dev/null
  echo "==> Built: ${DMG_PATH}"
fi

if [[ "$DO_INSTALL" -eq 1 ]]; then
  TARGET="${INSTALL_DIR}/Ansi.app"
  echo "==> Installing to ${TARGET}..."
  rm -rf "$TARGET"
  cp -R "$APP_BUNDLE" "$TARGET"
  echo "==> Installed: ${TARGET}"
  echo "    Launch with: open -a Ansi"
fi
