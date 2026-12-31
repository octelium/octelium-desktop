#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOURCE_DIR="${LIBOCTELIUM_SOURCE_DIR:-${ROOT}/../liboctelium}"
OUT_DIR="${OCTELIUM_LIB_DIR:-${ROOT}/src-tauri/binaries}"
ABI="${ROOT}/src-tauri/crates/client/src/liboctelium/abi.rs"

if [ "$#" -eq 0 ]; then
  echo "Usage: $0 TARGET..." >&2
  exit 1
fi

if [ ! -f "${SOURCE_DIR}/src/abi.rs" ]; then
  echo "Could not find liboctelium at ${SOURCE_DIR}" >&2
  echo "Set LIBOCTELIUM_SOURCE_DIR to the root of the liboctelium repository" >&2
  exit 1
fi

SOURCE_DIR="$(cd "${SOURCE_DIR}" && pwd)"

if ! cmp -s "${SOURCE_DIR}/src/abi.rs" "${ABI}"; then
  echo "src-tauri/crates/client/src/liboctelium/abi.rs differs from ${SOURCE_DIR}/src/abi.rs" >&2
  echo "Copy the C ABI of the liboctelium revision that is built" >&2
  exit 1
fi

COMMIT="$(git -C "${SOURCE_DIR}" rev-parse HEAD)"
PINNED="$(tr -d '[:space:]' < "${ROOT}/liboctelium.version")"

if [[ "${PINNED}" =~ ^[0-9a-f]{40}$ ]] && [ "${COMMIT}" != "${PINNED}" ]; then
  echo "Building liboctelium ${COMMIT} instead of the pinned ${PINNED}" >&2
fi

MACOSX_DEPLOYMENT_TARGET="$(sed -n 's/.*"minimumSystemVersion"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
  "${ROOT}/src-tauri/tauri.conf.json" | head -n 1)"
export MACOSX_DEPLOYMENT_TARGET

LIBS=()
NAME=""

for target in "$@"; do
  case "${target}" in
    *-apple-darwin)
      NAME="liboctelium.dylib"
      ;;
    *-unknown-linux-gnu)
      NAME="liboctelium.so"
      ;;
    *-pc-windows-msvc)
      NAME="octelium.dll"
      ;;
    *)
      echo "Unsupported target: ${target}" >&2
      exit 1
      ;;
  esac

  echo "Building liboctelium for ${target}"
  (
    cd "${SOURCE_DIR}"
    cargo build --locked --release --lib --target "${target}" --target-dir "${SOURCE_DIR}/target"
  )
  LIBS+=("${SOURCE_DIR}/target/${target}/release/${NAME}")
done

mkdir -p "${OUT_DIR}"

if [ "${#LIBS[@]}" -gt 1 ]; then
  lipo -create "${LIBS[@]}" -output "${OUT_DIR}/${NAME}"
else
  cp "${LIBS[0]}" "${OUT_DIR}/${NAME}"
fi

printf '%s\n' "${COMMIT}" > "${OUT_DIR}/LIBOCTELIUM_COMMIT"

echo "Built liboctelium into ${OUT_DIR}/${NAME}"
