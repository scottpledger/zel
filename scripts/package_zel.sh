#!/usr/bin/env bash
# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Builds `zel` and packages single-file release binaries and SHA-256 checksums
# for both native `zel` consumers and `bazelisk` (`BAZELISK_BASE_URL`):
#   <output_dir>/zel-<version>-<os>-<arch>[.exe][.sha256]
#   <output_dir>/bazel-<version>-<os>-<arch>[.exe][.sha256]
#   <output_dir>/bazel_nojdk-<version>-<os>-<arch>[.exe][.sha256]
#   <output_dir>/zel-workspace-log-parser-<version>-<os>-<arch>[.exe][.sha256]
#   <output_dir>/zel-execlog-parser-<version>-<os>-<arch>[.exe][.sha256]
#   <output_dir>/zel-execlog-converter-<version>-<os>-<arch>[.exe][.sha256]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

VERSION=""
OUTPUT_DIR="${WORKSPACE_ROOT}/dist/release"
TARGET_TRIPLE=""
PROFILE="release"
OS_OVERRIDE=""
ARCH_OVERRIDE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version=*)
      VERSION="${1#*=}"
      shift
      ;;
    --version)
      VERSION="$2"
      shift 2
      ;;
    --output-dir=*|--output_dir=*)
      OUTPUT_DIR="${1#*=}"
      shift
      ;;
    --output-dir|--output_dir)
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --target=*)
      TARGET_TRIPLE="${1#*=}"
      shift
      ;;
    --target)
      TARGET_TRIPLE="$2"
      shift 2
      ;;
    --os=*)
      OS_OVERRIDE="${1#*=}"
      shift
      ;;
    --os)
      OS_OVERRIDE="$2"
      shift 2
      ;;
    --arch=*)
      ARCH_OVERRIDE="${1#*=}"
      shift
      ;;
    --arch)
      ARCH_OVERRIDE="$2"
      shift 2
      ;;
    --debug|--dev)
      PROFILE="dev"
      shift
      ;;
    --profile=*)
      PROFILE="${1#*=}"
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [[ -z "${VERSION}" ]]; then
  if [[ -n "${ZEL_EMBED_LABEL:-}" ]]; then
    VERSION="${ZEL_EMBED_LABEL}"
  elif [[ -n "${BAZEL_EMBED_LABEL:-}" ]]; then
    VERSION="${BAZEL_EMBED_LABEL}"
  elif [[ -f "${WORKSPACE_ROOT}/.bazelversion" ]]; then
    VERSION="$(head -n 1 "${WORKSPACE_ROOT}/.bazelversion" | tr -d '[:space:]')"
  else
    VERSION="0.0.1"
  fi
fi

if [[ -n "${OS_OVERRIDE}" ]]; then
  RAW_OS="$(printf '%s' "${OS_OVERRIDE}" | tr '[:upper:]' '[:lower:]')"
else
  RAW_OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
fi
case "${RAW_OS}" in
  linux*) BAZELISK_OS="linux" ;;
  darwin*|macos*) BAZELISK_OS="darwin" ;;
  msys*|mingw*|cygwin*|windows*) BAZELISK_OS="windows" ;;
  *) BAZELISK_OS="${RAW_OS}" ;;
esac

if [[ -n "${ARCH_OVERRIDE}" ]]; then
  RAW_ARCH="$(printf '%s' "${ARCH_OVERRIDE}" | tr '[:upper:]' '[:lower:]')"
else
  RAW_ARCH="$(uname -m | tr '[:upper:]' '[:lower:]')"
fi
case "${RAW_ARCH}" in
  x86_64|amd64) BAZELISK_ARCH="x86_64" ;;
  aarch64|arm64) BAZELISK_ARCH="arm64" ;;
  *) BAZELISK_ARCH="${RAW_ARCH}" ;;
esac

EXE_EXT=""
if [[ "${BAZELISK_OS}" == "windows" ]]; then
  EXE_EXT=".exe"
fi

CARGO_ARGS=(--bin zel --bin zel-workspace-log-parser --bin zel-execlog-parser --bin zel-execlog-converter)
if [[ "${PROFILE}" == "release" ]]; then
  CARGO_ARGS+=(--release)
fi
if [[ -n "${TARGET_TRIPLE}" ]]; then
  CARGO_ARGS+=(--target "${TARGET_TRIPLE}")
fi

TARGET_ROOT="${CARGO_TARGET_DIR:-${WORKSPACE_ROOT}/target}"
if [[ "${TARGET_ROOT}" =~ ^[A-Za-z]:[\\/] ]]; then
  TARGET_ROOT="${TARGET_ROOT//\\//}" # Windows absolute path (D:/x or D:\x)
elif [[ "${TARGET_ROOT}" != /* ]]; then
  TARGET_ROOT="${WORKSPACE_ROOT}/${TARGET_ROOT}"
fi

echo "+++ Building zel (version=${VERSION}, os=${BAZELISK_OS}, arch=${BAZELISK_ARCH}, profile=${PROFILE})"
(
  cd "${WORKSPACE_ROOT}"
  ZEL_EMBED_LABEL="${VERSION}" cargo build "${CARGO_ARGS[@]}"
)

TARGET_DIR_NAME="${PROFILE}"
if [[ "${PROFILE}" == "dev" ]]; then
  TARGET_DIR_NAME="debug"
fi

if [[ -n "${TARGET_TRIPLE}" ]]; then
  BUILT_BIN="${TARGET_ROOT}/${TARGET_TRIPLE}/${TARGET_DIR_NAME}/zel${EXE_EXT}"
else
  BUILT_BIN="${TARGET_ROOT}/${TARGET_DIR_NAME}/zel${EXE_EXT}"
fi

if [[ ! -f "${BUILT_BIN}" ]]; then
  echo "ERROR: expected built binary not found at ${BUILT_BIN}" >&2
  exit 1
fi

mkdir -p "${OUTPUT_DIR}"

ZEL_ARTIFACT="zel-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"
BAZEL_ARTIFACT="bazel-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"
NOJDK_ARTIFACT="bazel_nojdk-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"
WORKSPACE_LOG_ARTIFACT="zel-workspace-log-parser-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"

for artifact in "${ZEL_ARTIFACT}" "${BAZEL_ARTIFACT}" "${NOJDK_ARTIFACT}"; do
  cp -f "${BUILT_BIN}" "${OUTPUT_DIR}/${artifact}"
  chmod 0755 "${OUTPUT_DIR}/${artifact}"
done
PARSER_BIN="$(dirname "${BUILT_BIN}")/zel-workspace-log-parser${EXE_EXT}"
if [[ ! -f "${PARSER_BIN}" ]]; then
  echo "ERROR: expected workspace log parser not found at ${PARSER_BIN}" >&2
  exit 1
fi
cp -f "${PARSER_BIN}" "${OUTPUT_DIR}/${WORKSPACE_LOG_ARTIFACT}"
chmod 0755 "${OUTPUT_DIR}/${WORKSPACE_LOG_ARTIFACT}"

for tool in zel-execlog-parser zel-execlog-converter; do
  artifact="${tool}-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"
  cp -f "$(dirname "${BUILT_BIN}")/${tool}${EXE_EXT}" "${OUTPUT_DIR}/${artifact}"
  chmod 0755 "${OUTPUT_DIR}/${artifact}"
done

compute_sha256() {
  local file="$1"
  local dir
  dir="$(dirname "${file}")"
  local base
  base="$(basename "${file}")"
  local digest=""
  if command -v sha256sum &>/dev/null; then
    digest="$(cd "${dir}" && sha256sum "${base}" | awk '{print $1}')"
  elif command -v shasum &>/dev/null; then
    digest="$(cd "${dir}" && shasum -a 256 "${base}" | awk '{print $1}')"
  elif command -v openssl &>/dev/null; then
    digest="$(cd "${dir}" && openssl dgst -sha256 -r "${base}" | awk '{print $1}')"
  else
    echo "ERROR: unable to compute SHA-256 checksum (no sha256sum, shasum, or openssl found)" >&2
    exit 1
  fi
  digest="$(printf '%s' "${digest}" | tr '[:upper:]' '[:lower:]')"
  if [[ ! "${digest}" =~ ^[0-9a-f]{64}$ ]]; then
    echo "ERROR: invalid SHA-256 digest '${digest}' for ${file}" >&2
    exit 1
  fi
  # Emit canonical `<hex>  <filename>\n` (two spaces, LF) across Linux, macOS, and Windows.
  printf '%s  %s\n' "${digest}" "${base}" > "${dir}/${base}.sha256"
}

compute_sha256 "${OUTPUT_DIR}/${ZEL_ARTIFACT}"
compute_sha256 "${OUTPUT_DIR}/${BAZEL_ARTIFACT}"
compute_sha256 "${OUTPUT_DIR}/${NOJDK_ARTIFACT}"
compute_sha256 "${OUTPUT_DIR}/${WORKSPACE_LOG_ARTIFACT}"

for tool in zel-execlog-parser zel-execlog-converter; do
  compute_sha256 "${OUTPUT_DIR}/${tool}-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"
done

echo "+++ Packaged Zel & Bazelisk release artifacts in ${OUTPUT_DIR}:"
echo "  - ${OUTPUT_DIR}/${ZEL_ARTIFACT}"
echo "  - ${OUTPUT_DIR}/${BAZEL_ARTIFACT}"
echo "  - ${OUTPUT_DIR}/${NOJDK_ARTIFACT}"
echo "  - ${OUTPUT_DIR}/${WORKSPACE_LOG_ARTIFACT}"
for tool in zel-execlog-parser zel-execlog-converter; do
  echo "  - ${OUTPUT_DIR}/${tool}-${VERSION}-${BAZELISK_OS}-${BAZELISK_ARCH}${EXE_EXT}"
done
