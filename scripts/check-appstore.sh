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

for bundle in "${APP}" "${APPEX}"; do
  entitlements="$(codesign -d --entitlements - --xml "${bundle}" 2>/dev/null)"
  for value in com.apple.security.app-sandbox packet-tunnel-provider \
    "$(get_info "${APP}" OcteliumAppGroup)" "$(get_info "${APP}" OcteliumKeychainGroup)"; do
    grep -Fq "${value}" <<< "${entitlements}" || fail "${bundle} is not entitled to ${value}"
  done
done

echo "${APP} is valid"
