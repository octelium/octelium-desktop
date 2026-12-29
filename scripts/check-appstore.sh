#!/usr/bin/env bash

set -euo pipefail

APP="${1:-}"

if [ -z "${APP}" ] || [ ! -d "${APP}" ]; then
  echo "Usage: $0 path/to/application.app" >&2
  exit 1
fi

APPEX="${APP}/Contents/PlugIns/OcteliumTunnel.appex"
LIB="${APP}/Contents/Frameworks/liboctelium.dylib"

fail() {
  echo "$1" >&2
  exit 1
}

get_info() {
  /usr/libexec/PlistBuddy -c "Print :$2" "$1/Contents/Info.plist"
}

codesign --verify --deep --strict --verbose=2 "${APP}"

for binary in "${APP}/Contents/MacOS/octelium-desktop" "${APPEX}/Contents/MacOS/OcteliumTunnel" "${LIB}"; do
  lipo "${binary}" -verify_arch arm64 x86_64 || fail "${binary} is not universal"
done

if [ -e "${APP}/Contents/MacOS/octelium-desktop-daemon" ]; then
  fail "The application must not contain the daemon"
fi

[ "$(get_info "${APPEX}" NSExtension:NSExtensionPointIdentifier)" = "com.apple.networkextension.packet-tunnel" ] ||
  fail "The network extension is not a packet tunnel provider"
nm "${APPEX}/Contents/MacOS/OcteliumTunnel" | grep -q "_NSExtensionMain$" ||
  fail "The network extension does not run NSExtensionMain"
nm -gU "${LIB}" | grep -q " _octelium_tunnel_new$" ||
  fail "liboctelium does not export its C ABI"

[[ "$(get_info "${APPEX}" CFBundleIdentifier)" == "$(get_info "${APP}" CFBundleIdentifier)."* ]] ||
  fail "The bundle ID of the network extension is not prefixed by the one of the application"

for key in CFBundleShortVersionString CFBundleVersion LSMinimumSystemVersion \
  OcteliumAppGroup OcteliumKeychainGroup OcteliumTunnelBundleID; do
  [ "$(get_info "${APP}" "${key}")" = "$(get_info "${APPEX}" "${key}")" ] ||
    fail "${key} differs between the application and the network extension"
done

[ "$(get_info "${APP}" OcteliumTunnelBundleID)" = "$(get_info "${APPEX}" CFBundleIdentifier)" ] ||
  fail "OcteliumTunnelBundleID is not the bundle ID of the network extension"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT
ENTITLEMENTS="${WORK_DIR}/entitlements.plist"

check_entitlement() {
  [ "$(/usr/libexec/PlistBuddy -c "Print :$2" "${ENTITLEMENTS}" 2>/dev/null)" = "$3" ] ||
    fail "The entitlement $2 of $1 is not $3"
}

TEAM_ID=""

for bundle in "${APP}" "${APPEX}"; do
  codesign -d --entitlements - --xml "${bundle}" > "${ENTITLEMENTS}" 2>/dev/null
  plutil -lint "${ENTITLEMENTS}" >/dev/null

  team_id="$(/usr/libexec/PlistBuddy -c "Print :com.apple.developer.team-identifier" "${ENTITLEMENTS}")"
  [ "${team_id}" = "${TEAM_ID:-${team_id}}" ] ||
    fail "The application and the network extension have different teams"
  TEAM_ID="${team_id}"

  check_entitlement "${bundle}" com.apple.application-identifier \
    "${TEAM_ID}.$(get_info "${bundle}" CFBundleIdentifier)"
  check_entitlement "${bundle}" com.apple.security.app-sandbox true
  check_entitlement "${bundle}" com.apple.security.network.client true
  check_entitlement "${bundle}" com.apple.developer.networking.networkextension:0 packet-tunnel-provider
  check_entitlement "${bundle}" com.apple.security.application-groups:0 "$(get_info "${APP}" OcteliumAppGroup)"
  check_entitlement "${bundle}" keychain-access-groups:0 "$(get_info "${APP}" OcteliumKeychainGroup)"
done

echo "${APP} is valid"
