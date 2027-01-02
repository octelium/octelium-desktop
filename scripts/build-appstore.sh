#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"

SIGNING_IDENTITY="${OCTELIUM_SIGNING_IDENTITY:--}"
INSTALLER_IDENTITY="${OCTELIUM_INSTALLER_IDENTITY:-}"
APP_PROFILE="${OCTELIUM_APP_PROFILE:-}"
TUNNEL_PROFILE="${OCTELIUM_TUNNEL_PROFILE:-}"
TEAM_ID="${OCTELIUM_TEAM_ID:-}"
BUNDLE_ID="${OCTELIUM_BUNDLE_ID:-com.octelium.desktop}"
BUILD_NUMBER="${OCTELIUM_BUILD_NUMBER:-1}"
OUT_DIR="${OCTELIUM_OUT_DIR:-${ROOT}/src-tauri/target/appstore}"
VERSION="$(node -p 'require("./package.json").version')"
MIN_OS="$(node -p 'require("./src-tauri/tauri.conf.json").bundle.macOS.minimumSystemVersion')"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "The App Store application can only be built on macOS" >&2
  exit 1
fi

if [ "${SIGNING_IDENTITY}" = "-" ]; then
  echo "OCTELIUM_SIGNING_IDENTITY is not set. macOS refuses to run the network extension of this build" >&2
  TEAM_ID="${TEAM_ID:-UNSIGNED00}"
else
  for name in TEAM_ID APP_PROFILE TUNNEL_PROFILE; do
    if [ -z "${!name}" ]; then
      echo "OCTELIUM_${name} is required in order to sign the application" >&2
      exit 1
    fi
  done
fi

if ! [[ "${TEAM_ID}" =~ ^[A-Z0-9]{10}$ ]]; then
  echo "Invalid Apple team ID: ${TEAM_ID}" >&2
  exit 1
fi

if ! [[ "${BUILD_NUMBER}" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
  echo "Invalid build number: ${BUILD_NUMBER}" >&2
  exit 1
fi

if [ -n "${INSTALLER_IDENTITY}" ] && ! git -C "${LIBOCTELIUM_SOURCE_DIR:-${ROOT}/../liboctelium}" \
  describe --tags --exact-match --match 'v*.*.*' >/dev/null 2>&1; then
  echo "The App Store package requires a release of liboctelium. Check out its latest release tag" >&2
  exit 1
fi

TUNNEL_BUNDLE_ID="${BUNDLE_ID}.tunnel"
APP_GROUP="${TEAM_ID}.${BUNDLE_ID}"
KEYCHAIN_GROUP="${TEAM_ID}.${BUNDLE_ID}.shared"

export MACOSX_DEPLOYMENT_TARGET="${MIN_OS}"
export OCTELIUM_DESKTOP_VERSION="${VERSION}"
export VITE_APP_VERSION="${VITE_APP_VERSION:-v${VERSION}}"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

render() {
  sed \
    -e "s|@TEAM_ID@|${TEAM_ID}|g" \
    -e "s|@TUNNEL_BUNDLE_ID@|${TUNNEL_BUNDLE_ID}|g" \
    -e "s|@BUNDLE_ID@|${BUNDLE_ID}|g" \
    -e "s|@APP_GROUP@|${APP_GROUP}|g" \
    -e "s|@KEYCHAIN_GROUP@|${KEYCHAIN_GROUP}|g" \
    -e "s|@VERSION@|${VERSION}|g" \
    -e "s|@BUILD_NUMBER@|${BUILD_NUMBER}|g" \
    -e "s|@MIN_OS@|${MIN_OS}|g" \
    "$1" > "$2"
  plutil -lint "$2" >/dev/null
}

set_info() {
  /usr/libexec/PlistBuddy -c "Delete :$1" "${APP}/Contents/Info.plist" >/dev/null 2>&1 || true
  /usr/libexec/PlistBuddy -c "Add :$1 string $2" "${APP}/Contents/Info.plist"
}

TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
TUNNELS=()

OCTELIUM_LIB_DIR="${WORK_DIR}" "${ROOT}/scripts/build-liboctelium.sh" "${TARGETS[@]}"

for target in "${TARGETS[@]}"; do
  cargo build --locked --release --manifest-path src-tauri/Cargo.toml \
    --package octelium-macos --bin octelium-tunnel --target "${target}"
  TUNNELS+=("src-tauri/target/${target}/release/octelium-tunnel")
done

npm run tauri build -- --target universal-apple-darwin --bundles app --no-sign --features liboctelium \
  --config "{\"identifier\":\"${BUNDLE_ID}\"}"

APP="${OUT_DIR}/Octelium Desktop.app"
APPEX="${APP}/Contents/PlugIns/OcteliumTunnel.appex"
PKG="${OUT_DIR}/Octelium_${VERSION}_${BUILD_NUMBER}.pkg"

mkdir -p "${OUT_DIR}"
rm -rf "${APP}"
rm -f "${PKG}"
ditto "src-tauri/target/universal-apple-darwin/release/bundle/macos/Octelium Desktop.app" "${APP}"

mkdir -p "${APP}/Contents/Frameworks" "${APPEX}/Contents/MacOS" "${APPEX}/Contents/Resources"
cp "${WORK_DIR}/liboctelium.dylib" "${APP}/Contents/Frameworks/liboctelium.dylib"
lipo -create "${TUNNELS[@]}" -output "${APPEX}/Contents/MacOS/OcteliumTunnel"
render src-tauri/appstore/Tunnel-Info.plist "${APPEX}/Contents/Info.plist"
cp src-tauri/appstore/PrivacyInfo.xcprivacy "${APPEX}/Contents/Resources/"
cp src-tauri/appstore/PrivacyInfo.xcprivacy "${APP}/Contents/Resources/"

set_info CFBundleVersion "${BUILD_NUMBER}"
set_info OcteliumAppGroup "${APP_GROUP}"
set_info OcteliumKeychainGroup "${KEYCHAIN_GROUP}"
set_info OcteliumTunnelBundleID "${TUNNEL_BUNDLE_ID}"

if [ -n "${APP_PROFILE}" ]; then
  cp "${APP_PROFILE}" "${APP}/Contents/embedded.provisionprofile"
fi
if [ -n "${TUNNEL_PROFILE}" ]; then
  cp "${TUNNEL_PROFILE}" "${APPEX}/Contents/embedded.provisionprofile"
fi

render src-tauri/appstore/App.entitlements "${WORK_DIR}/App.entitlements"
render src-tauri/appstore/Tunnel.entitlements "${WORK_DIR}/Tunnel.entitlements"
xattr -cr "${APP}"

SIGN_ARGS=(--force --sign "${SIGNING_IDENTITY}" --options runtime)
if [ "${SIGNING_IDENTITY}" != "-" ]; then
  SIGN_ARGS+=(--timestamp)
fi

codesign "${SIGN_ARGS[@]}" "${APP}/Contents/Frameworks/liboctelium.dylib"
codesign "${SIGN_ARGS[@]}" --entitlements "${WORK_DIR}/Tunnel.entitlements" "${APPEX}"
codesign "${SIGN_ARGS[@]}" --entitlements "${WORK_DIR}/App.entitlements" "${APP}"

"${ROOT}/scripts/check-appstore.sh" "${APP}"

if [ -n "${INSTALLER_IDENTITY}" ]; then
  productbuild --component "${APP}" /Applications --sign "${INSTALLER_IDENTITY}" "${PKG}"
fi

cp "${WORK_DIR}/LIBOCTELIUM_COMMIT" "${OUT_DIR}/LIBOCTELIUM_COMMIT"

echo "Built the App Store application into ${OUT_DIR}"
