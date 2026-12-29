#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOURCE_DIR="${LIBOCTELIUM_SOURCE_DIR:-${ROOT}/../liboctelium}"

if [ ! -f "${SOURCE_DIR}/src/abi.rs" ]; then
  echo "Could not find liboctelium at ${SOURCE_DIR}" >&2
  echo "Set LIBOCTELIUM_SOURCE_DIR to the root of the liboctelium repository" >&2
  exit 1
fi

if [ -n "$(git -C "${SOURCE_DIR}" status --porcelain)" ]; then
  echo "${SOURCE_DIR} has uncommitted changes" >&2
  exit 1
fi

COMMIT="$(git -C "${SOURCE_DIR}" rev-parse HEAD)"

if [ -z "$(git -C "${SOURCE_DIR}" branch --remotes --contains "${COMMIT}")" ]; then
  echo "The commit ${COMMIT} of ${SOURCE_DIR} is not pushed yet" >&2
  exit 1
fi

cp "${SOURCE_DIR}/src/abi.rs" "${ROOT}/src-tauri/crates/client/src/liboctelium/abi.rs"
printf '%s\n' "${COMMIT}" > "${ROOT}/liboctelium.version"

echo "Pinned liboctelium to ${COMMIT}"
