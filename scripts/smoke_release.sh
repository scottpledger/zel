#!/usr/bin/env bash
# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Post-build smoke test for packaged release artifacts (see `package_zel.sh`).
# Runs the *packaged* binaries, not the cargo build output:
#   1. verifies every `<artifact>.sha256` against its file,
#   2. checks `zel version` / `zel info release` report the packaged label,
#   3. checks the Bazelisk drop-in name (`bazel-<version>-<os>-<arch>`) behaves identically,
#   4. runs a minimal `zel build` of a genrule in a scratch workspace.
#
# Usage: smoke_release.sh --dir <release dir> --version <v> --os <linux|darwin|windows> --arch <x86_64|arm64>

set -euo pipefail

unset USE_ZEL_VERSION USE_BAZEL_VERSION USE_ZEL_FALLBACK_VERSION USE_BAZEL_FALLBACK_VERSION
unset ZEL_SKIP_WRAPPER BAZELISK_SKIP_WRAPPER ZEL_BASE_URL BAZELISK_BASE_URL
unset ZEL_HOME BAZELISK_HOME ZEL_NO_DOWNLOAD BAZELISK_NO_DOWNLOAD

DIR="" VERSION="" OS="" ARCH=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir) DIR="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --os) OS="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done
if [[ -z "${DIR}" || -z "${VERSION}" || -z "${OS}" || -z "${ARCH}" ]]; then
  echo "usage: $0 --dir DIR --version V --os OS --arch ARCH" >&2
  exit 2
fi

EXT=""
[[ "${OS}" == "windows" ]] && EXT=".exe"
DIR="$(cd "${DIR}" && pwd)"
SUFFIX="${VERSION}-${OS}-${ARCH}${EXT}"

fail() { echo "SMOKE FAIL: $*" >&2; exit 1; }

sha256_of() {
  if command -v sha256sum &>/dev/null; then sha256sum "$1" | awk '{print $1}'
  elif command -v shasum &>/dev/null; then shasum -a 256 "$1" | awk '{print $1}'
  else openssl dgst -sha256 -r "$1" | awk '{print $1}'; fi
}

# 1. Checksums.
shopt -s nullglob
checked=0
for sum in "${DIR}"/*.sha256; do
  base="$(basename "${sum}" .sha256)"
  [[ -f "${DIR}/${base}" ]] || fail "checksum ${sum} has no matching artifact"
  want="$(awk '{print $1}' "${sum}" | tr -d '\r')"
  got="$(sha256_of "${DIR}/${base}" | tr -d '\r')"
  [[ "${want}" == "${got}" ]] || fail "SHA-256 mismatch for ${base}: want ${want}, got ${got}"
  checked=$((checked + 1))
done
[[ "${checked}" -ge 6 ]] || fail "expected at least 6 checksummed artifacts, found ${checked}"
echo "ok: ${checked} checksums verified"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/zel-smoke.XXXXXX")"
# Leave the scratch workspace before deleting it (Windows cannot remove the cwd), and never let
# cleanup trouble turn a passing smoke test into a failure.
trap 'cd "${DIR}" && rm -rf "${TMP}" || true' EXIT

for name in zel bazel; do
  BIN="${DIR}/${name}-${SUFFIX}"
  [[ -f "${BIN}" ]] || fail "missing artifact ${BIN}"
  chmod +x "${BIN}"
  OB="${TMP}/ob-${name}"
  WS="${TMP}/ws-${name}"
  mkdir -p "${WS}"
  cd "${WS}"
  touch MODULE.bazel
  cat > BUILD <<'BUILD'
genrule(
    name = "hello",
    outs = ["hello.txt"],
    cmd = "echo smoke > $@",
)
BUILD

  # 2/3. version and info report the packaged label.
  ver="$("${BIN}" --version | tr -d '\r')"
  [[ "${ver}" == *"${VERSION}"* ]] || fail "${name} --version printed '${ver}', expected it to contain ${VERSION}"
  "${BIN}" --output_base="${OB}" version >/dev/null || fail "${name} version failed"
  rel="$("${BIN}" --output_base="${OB}" info release | tr -d '\r')"
  [[ "${rel}" == *"${VERSION}"* ]] || fail "${name} info release printed '${rel}', expected it to contain ${VERSION}"

  # 4. Minimal build.
  "${BIN}" --output_base="${OB}" build //:hello || fail "${name} build //:hello failed"
  out="$("${BIN}" --output_base="${OB}" cquery --output=files //:hello | tr -d '\r')"
  [[ "${out}" == *"hello.txt" ]] || fail "${name} cquery printed '${out}'"
  "${BIN}" --output_base="${OB}" shutdown >/dev/null 2>&1 || true
  echo "ok: ${name} version, info and build"
done
echo "PASS: smoke tests for ${OS}-${ARCH} (${VERSION})"
